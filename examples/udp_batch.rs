//! Receive three datagrams from two senders, counting an empty packet.

use std::{io, num::NonZeroUsize, time::Duration};

use netnyan::UdpEndpoint;

fn main() -> io::Result<()> {
    let mut server = UdpEndpoint::bind(("127.0.0.1", 0))?
        .timeout(Duration::from_secs(5))
        .recv_limit(NonZeroUsize::new(3))
        .trace(|event| {
            if let Some(sender) = event.udp_peer {
                println!("{sender} sent {} bytes", event.bytes.len());
            }
        });

    let first = UdpEndpoint::connect(server.local_addr()?)?;
    let second = UdpEndpoint::connect(server.local_addr()?)?;
    first.send(b"one")?;
    second.send(b"")?;
    second.send(b"two")?;

    // The trace preserves each sender. The output combines their payloads.
    let mut output = Vec::new();
    let stats = server.receive(&mut output)?;
    assert!(!stats.timed_out);
    assert_eq!(stats.received, 6);
    println!("Combined payload \"{}\"", output.escape_ascii());
    Ok(())
}
