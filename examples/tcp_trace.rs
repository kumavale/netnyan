//! Observe both directions of a TCP transfer after CRLF conversion.

use std::{io, thread, time::Duration};

use netnyan::{Client, Direction, Listener, TraceEvent, TransferOptions};

fn trace(event: TraceEvent<'_>) {
    let direction = match event.direction {
        Direction::Send => "TX",
        Direction::Receive => "RX",
    };
    // Escape control bytes. Only log payloads when the data is safe to show.
    eprintln!("{direction}  {}", event.bytes.escape_ascii());
}

fn main() -> io::Result<()> {
    let options = TransferOptions::new().timeout(Duration::from_secs(5));
    let listener = Listener::bind(("127.0.0.1", 0))?.with_options(options);
    let client = Client::new()
        .with_options(options)
        .crlf(true)
        .shutdown_on_eof(true)
        .connect(listener.local_addr()?)?
        .trace(trace);

    // Finish sending the greeting even if the client closes its write half first.
    let server = listener.accept()?.finish_on_peer_eof(false);
    let greeting = thread::spawn(move || server.transfer(b"ready\n".as_slice(), io::sink()));
    let mut reply = Vec::new();
    let transfer = client.transfer(b"hello\n".as_slice(), &mut reply);
    let peer = greeting.join().expect("server panicked")?;
    let stats = transfer?;

    assert!(!stats.timed_out && !peer.timed_out);
    assert_eq!(peer.received, b"hello\r\n".len() as u64);
    assert_eq!(reply, b"ready\n");
    println!("sent={} received={}", stats.sent, stats.received);
    Ok(())
}
