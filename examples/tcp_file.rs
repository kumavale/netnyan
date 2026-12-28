//! Stream this project's Cargo.toml from disk and verify the copy in memory.

use std::{fs::File, io, path::Path, thread, time::Duration};

use netnyan::{Client, Listener, TransferOptions};

fn main() -> io::Result<()> {
    let source = File::open(Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml"))?;
    let options = TransferOptions::new().timeout(Duration::from_secs(5));
    let listener = Listener::bind(("127.0.0.1", 0))?.with_options(options);
    let sender = Client::new()
        .with_options(options)
        .shutdown_on_eof(true)
        .connect(listener.local_addr()?)?;
    let receiver = listener.accept()?;

    // Drain the socket while the file is being sent. The receiver sees EOF
    // when the sender closes its write half after the last byte.
    let upload = thread::spawn(move || sender.transfer(source, io::sink()));
    // For a disk copy, pass File::create_new("copy.toml")? to receive.
    let mut copy = Vec::new();
    let download = receiver.receive(&mut copy);
    let sent = upload.join().expect("sender panicked")?;
    let received = download?;

    assert!(!sent.timed_out && !received.timed_out);
    assert_eq!(sent.sent, received.received);
    assert_eq!(copy, include_bytes!("../Cargo.toml"));
    println!("Verified {} bytes of Cargo.toml", received.received);
    Ok(())
}
