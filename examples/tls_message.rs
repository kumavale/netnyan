// SPDX-License-Identifier: MIT-0
use std::{io, thread, time::Duration};

use netnyan::{Client, Listener, tls};

fn main() -> io::Result<()> {
    // These public test credentials are for this loopback example only.
    let server = tls::ServerConfig::from_pem_files(
        "tests/fixtures/tls/localhost.pem",
        "tests/fixtures/tls/test-only.key",
    )?
    .alpn("message/1")?;
    let client = tls::ClientConfig::from_ca_file("tests/fixtures/tls/ca.pem")?.alpn("message/1")?;
    let timeout = Duration::from_secs(5);
    let listener = Listener::bind(("127.0.0.1", 0))?.timeout(timeout);
    let address = listener.local_addr()?;

    let worker = thread::spawn(move || -> io::Result<_> {
        let connection = listener.accept()?.into_tls_server(&server)?;
        let mut message = Vec::new();
        connection.receive(&mut message)?;
        Ok(message)
    });

    let connection = Client::new()
        .timeout(timeout)
        .shutdown_on_eof(true)
        .connect(address)?
        .into_tls_client(&client, "localhost")?;
    let info = connection.info();
    println!("{} using {}", info.version, info.cipher_suite);
    assert_eq!(info.alpn.as_deref(), Some(b"message/1".as_slice()));
    connection.transfer(b"Hello over TLS!".as_slice(), io::sink())?;
    let message = worker.join().unwrap()?;
    assert_eq!(message, b"Hello over TLS!");
    println!("{}", String::from_utf8_lossy(&message));
    Ok(())
}
