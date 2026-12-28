//! Keep the bytes received before a TCP peer went idle.

use std::io::{self, Write};
use std::net::TcpStream;
use std::time::Duration;

use netnyan::Listener;

fn main() -> io::Result<()> {
    let listener = Listener::bind(("127.0.0.1", 0))?.timeout(Duration::from_millis(250));
    let mut peer = TcpStream::connect(listener.local_addr()?)?;
    peer.write_all(b"partial message")?;

    // Keep the peer open until the idle timer expires.
    let mut data = Vec::new();
    let stats = listener.accept()?.receive(&mut data)?;
    assert!(stats.timed_out);
    assert_eq!(data, b"partial message");
    println!("Idle timeout after {} bytes", stats.received);
    println!("Saved \"{}\"", data.escape_ascii());
    Ok(())
}
