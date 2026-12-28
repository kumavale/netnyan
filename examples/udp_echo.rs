//! Echo complete datagrams, including empty and non-UTF-8 payloads.

use std::{io, time::Duration};

use netnyan::{TransferOptions, UdpEndpoint};

fn main() -> io::Result<()> {
    let options = TransferOptions::new().timeout(Duration::from_secs(5));
    let mut server = UdpEndpoint::bind(("127.0.0.1", 0))?.with_options(options);
    let client = UdpEndpoint::connect(server.local_addr()?)?.with_options(options);

    // Selecting the first sender leaves its initial datagram in the queue.
    client.send(b"hello")?;
    let peer = server.select_peer()?;
    let (hello, from) = server.recv_from()?;
    assert_eq!(from, peer);
    assert_eq!(hello, b"hello");

    let mut packet = Vec::new();
    for payload in [b"ping".as_slice(), b"", b"\x00\xff"] {
        client.send(payload)?;
        server.recv_from_into(&mut packet)?;
        server.send(&packet)?;
        client.recv_from_into(&mut packet)?;
        assert_eq!(packet, payload);
        println!(
            "Echoed {} bytes \"{}\"",
            packet.len(),
            packet.escape_ascii()
        );
    }
    Ok(())
}
