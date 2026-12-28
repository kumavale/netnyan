//! Send one short message without waiting for a reply.

use std::{io, time::Duration};

use netnyan::{Client, Listener, TransferOptions};

fn main() -> io::Result<()> {
    let options = TransferOptions::new().timeout(Duration::from_secs(5));
    let listener = Listener::bind(("127.0.0.1", 0))?.with_options(options);
    let sender = Client::new()
        .with_options(options)
        .quit_after_eof(Duration::ZERO)
        .connect(listener.local_addr()?)?;
    let receiver = listener.accept()?;

    // This small message fits in the socket buffer. For files, see tcp_file.
    let message = b"Hello, netnyan!";
    sender.transfer(message.as_slice(), io::sink())?;
    let mut data = Vec::new();
    let stats = receiver.receive(&mut data)?;
    assert!(!stats.timed_out);
    assert_eq!(data, message);
    println!("{}", String::from_utf8_lossy(&data));
    Ok(())
}
