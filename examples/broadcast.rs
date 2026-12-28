//! Send the same bytes to two TCP clients. Both use ordinary unicast connections.
// SPDX-License-Identifier: MIT-0

use netnyan::{Client, Listener};
use std::io::{self, Write};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

fn main() -> io::Result<()> {
    let timeout = Duration::from_secs(5);
    let (joined, ready) = mpsc::channel();
    let (input, mut send) = io::pipe()?;
    let server = Listener::bind("127.0.0.1:0")?
        .timeout(timeout)
        .shutdown_on_eof(true)
        .into_broadcast()
        .max_clients(2)
        .on_connect(move |_, count| joined.send(count).unwrap());
    let addr = server.local_addr()?;
    let worker = thread::spawn(move || server.serve(input, io::sink()));

    // A TCP connect alone does not mean the server has admitted both clients.
    let client = Client::new().timeout(timeout);
    let a = client.connect(addr)?;
    let b = client.connect(addr)?;
    assert_eq!(ready.recv_timeout(timeout).unwrap(), 1);
    assert_eq!(ready.recv_timeout(timeout).unwrap(), 2);
    send.write_all(b"hello everyone\n")?;
    drop(send);

    for connection in [a, b] {
        let mut message = Vec::new();
        let stats = connection.receive(&mut message)?;
        assert!(!stats.timed_out);
        assert_eq!(message, b"hello everyone\n");
    }
    let stats = worker.join().unwrap()?;
    assert_eq!(stats.connections, 2);
    assert_eq!(stats.sent, 30);
    println!("Sent {} bytes to {} clients", stats.sent, stats.connections);
    Ok(())
}
