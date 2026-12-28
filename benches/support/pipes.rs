use std::io::{self, Read, Write};
use std::process::Child;
use std::sync::{Barrier, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

// Socket timeouts alone cannot release a blocked read or write on a child pipe.
pub fn wait(mut child: Child, timeout: Duration) -> io::Result<()> {
    let start = Instant::now();
    loop {
        if let Some(status) = child.try_wait()? {
            return if status.success() {
                Ok(())
            } else {
                Err(io::Error::other(format!("client exited with {status}")))
            };
        }
        if start.elapsed() >= timeout {
            let _ = child.kill();
            child.wait()?;
            return Err(io::ErrorKind::TimedOut.into());
        }
        thread::sleep(Duration::from_millis(1));
    }
}

pub fn exchange(
    mut input: impl Write + Send,
    mut at_server: impl Read,
    mut from_server: impl Write + Send,
    mut output: impl Read + Send,
    upload: &[u8],
    reply: &[u8],
) -> io::Result<Duration> {
    // Exercise both directions before timing, including for an upload-only run.
    let mut byte = [0];
    input.write_all(b"A")?;
    at_server.read_exact(&mut byte)?;
    assert_eq!(&byte, b"A");
    from_server.write_all(b"B")?;
    output.read_exact(&mut byte)?;
    assert_eq!(&byte, b"B");

    let mut at_peer = vec![0; upload.len()];
    let mut at_client = vec![0; reply.len()];
    // Start the clock on the first worker released, after all pipes have a reader.
    let ready = Barrier::new(if reply.is_empty() { 2 } else { 4 });
    let start = OnceLock::new();
    let begin = || {
        ready.wait();
        *start.get_or_init(Instant::now)
    };
    let elapsed = thread::scope(|scope| -> io::Result<Duration> {
        let sender = scope.spawn(|| {
            begin();
            input.write_all(upload)
        });
        let duplex = (!reply.is_empty()).then(|| {
            let writer = scope.spawn(|| {
                begin();
                from_server.write_all(reply)
            });
            let reader = scope.spawn(|| {
                begin();
                output.read_exact(&mut at_client)
            });
            (writer, reader)
        });
        let now = begin();
        at_server.read_exact(&mut at_peer)?;
        sender.join().unwrap()?;
        if let Some((writer, reader)) = duplex {
            writer.join().unwrap()?;
            reader.join().unwrap()?;
        }
        Ok(now.elapsed())
    })?;
    assert!(at_peer == upload && at_client == reply, "payload mismatch");
    Ok(elapsed)
}
