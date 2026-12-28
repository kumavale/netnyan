#![cfg(feature = "tls")]

mod common;

use std::io::{self, ErrorKind, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

use common::{LIMIT, LOOPBACK, Nn};
use netnyan::{Client, Listener, TransferEnd, tls};

// Public test credentials for loopback only. Never install this CA in a trust store.
const CA: &str = "tests/fixtures/tls/ca.pem";
const CERT: &str = "tests/fixtures/tls/localhost.pem";
const KEY: &str = "tests/fixtures/tls/test-only.key";

fn listen(options: &[&str]) -> (Nn, SocketAddr) {
    let mut args = vec!["-lvw5", "--tls", "--cert", CERT, "--key", KEY];
    args.extend(options);
    args.extend([LOOPBACK, "0"]);
    Nn::listen(&args)
}

fn connect(addr: SocketAddr, options: &[&str]) -> Nn {
    let port = addr.port().to_string();
    let mut args = vec!["--tls", "-w5", "--ca", CA];
    args.extend(options);
    args.extend([LOOPBACK, &port]);
    Nn::start(&args)
}

#[test]
fn verified_transfer_traces_only_when_requested_and_counts_plaintext() {
    let (server, addr) = listen(&["-d", "--stats", "--alpn", "test/1"]);
    let mut client = connect(
        addr,
        &[
            "-nvvCN",
            "--server-name=localhost",
            "--alpn=test/1",
            "--stats",
            "--trace",
        ],
    );
    client.send(b"confidential\n\x00\xff");
    client.eof();
    let (out, log) = client.finish();
    assert!(out.is_empty());
    assert!(log.contains("TLS handshake completed"), "{log}");
    assert!(log.contains("TLS version: TLSv1.3"));
    assert!(log.contains("Cipher suite: TLS_"));
    assert!(log.contains("Certificate verification: OK"));
    assert!(log.contains("ALPN: test/1"));
    assert!(log.contains("confidential\\r\\n"));
    assert!(log.ends_with("sent=16 received=0"));
    let (out, log) = server.finish();
    assert_eq!(out, b"confidential\r\n\x00\xff");
    assert!(log.ends_with("sent=0 received=16"));
    assert!(!log.contains("confidential"));
}

#[test]
fn zero_io_verifies_the_ip_without_consuming_stdin() {
    let (server, addr) = listen(&["--stats"]);
    let client = connect(addr, &["-vvz", "--stats"]);
    let (out, log) = client.finish();
    assert!(out.is_empty());
    assert!(log.contains("Certificate verification: OK"));
    assert!(log.contains("TLS connection check complete"));
    assert!(log.ends_with("sent=0 received=0"));
    let (out, log) = server.finish();
    assert!(out.is_empty());
    assert!(log.ends_with("sent=0 received=0"));
}

#[test]
fn keep_open_survives_bad_handshakes_and_clients_never_report_false_success() {
    let (mut server, addr) = listen(&["-k", "--alpn", "test/1"]);
    for args in [
        &["--alpn", "test/1"][..], // untrusted CA
        &[
            "--ca",
            CA,
            "--server-name",
            "wrong.test",
            "--alpn",
            "test/1",
        ],
        &["--ca", CA, "--alpn", "different"],
    ] {
        let result = Command::new(env!("CARGO_BIN_EXE_nn"))
            .args(["--tls", "-zvvw3"])
            .args(args)
            .args([LOOPBACK, &addr.port().to_string()])
            .output()
            .unwrap();
        assert_eq!(result.status.code(), Some(1), "{args:?}");
        assert!(result.stdout.is_empty());
        let log = String::from_utf8(result.stderr).unwrap();
        assert!(
            !log.contains("succeeded") && !log.contains("verification: OK"),
            "{log}"
        );
    }
    let mut client = connect(addr, &["-N", "--alpn", "test/1"]);
    client.send(b"after bad handshakes");
    client.eof();
    let (_, log) = client.finish();
    assert!(log.is_empty(), "{log}");
    server.child.kill().unwrap();
    assert_eq!(
        server.stdout.recv_timeout(LIMIT).unwrap(),
        b"after bad handshakes"
    );
}

#[test]
fn keep_open_counts_each_tls_session_separately() -> io::Result<()> {
    let (mut server, addr) = listen(&["-kd", "--stats"]);
    let trust = tls::ClientConfig::from_ca_file(CA)?;
    let client = Client::new().timeout(LIMIT).shutdown_on_eof(true);
    let mut expected = Vec::new();
    for (id, size) in [1, 16_383, 16_384, 16_385, 0, 65_537]
        .into_iter()
        .enumerate()
    {
        let data = vec![id as u8; size];
        let stats = client
            .connect(addr)?
            .into_tls_client(&trust, "localhost")?
            .transfer(data.as_slice(), io::sink())?;
        assert!(!stats.timed_out);
        assert_eq!((stats.sent, stats.received), (size as u64, 0));
        let line = loop {
            let line = server.stderr.recv_timeout(LIMIT).unwrap();
            if line.starts_with("sent=") {
                break line;
            }
        };
        assert_eq!(line, format!("sent=0 received={size}"));
        expected.extend(data);
    }
    server.child.kill()?;
    assert!(server.stdout.recv_timeout(LIMIT).unwrap() == expected);
    Ok(())
}

#[test]
fn keep_open_wakes_the_new_session_when_input_arrives_late() {
    let (mut server, addr) = listen(&["-k", "--stats"]);
    let first = connect(addr, &["-z"]);
    first.finish();
    fn wait_for(process: &Nn, text: &str) {
        while !process.stderr.recv_timeout(LIMIT).unwrap().contains(text) {}
    }
    wait_for(&server, "sent=0 received=0");
    let mut next = connect(addr, &["-N", "--trace"]);
    wait_for(&server, "Connection received");
    server.send(b"second");
    wait_for(&next, "← RX");
    next.eof();
    assert_eq!(next.finish().0, b"second");
    wait_for(&server, "sent=6 received=0");
}

#[test]
fn explicit_alpn_requires_negotiation_even_when_the_peer_ignores_it() {
    let (_server, addr) = listen(&[]);
    let result = Command::new(env!("CARGO_BIN_EXE_nn"))
        .args([
            "--tls",
            "--ca",
            CA,
            "--alpn",
            "required",
            "-zw3",
            LOOPBACK,
            &addr.port().to_string(),
        ])
        .output()
        .unwrap();
    assert_eq!(result.status.code(), Some(1));
    let log = String::from_utf8(result.stderr).unwrap();
    assert!(log.contains("ALPN") && !log.contains("succeeded"), "{log}");
}

#[test]
fn listener_rejects_a_client_that_omits_required_alpn() -> io::Result<()> {
    let (server, addr) = listen(&["--alpn", "required", "--stats"]);
    let mut stream = peer(addr, &rustls::version::TLS13)?;
    // The server can reject the connection before the write reaches it.
    let _ = stream
        .write_all(b"unnegotiated")
        .and_then(|_| stream.flush());
    let (out, log) = server.finish_with_code(1);
    assert!(out.is_empty());
    assert!(log.contains("ALPN"), "{log}");
    assert!(
        !log.contains("Connection received") && !log.contains("sent="),
        "{log}"
    );
    Ok(())
}

#[test]
fn quit_zero_flushes_the_final_record() {
    let (server, addr) = listen(&["-d"]);
    let mut client = connect(addr, &["-q0", "--stats"]);
    let data = vec![42; 256 * 1024 + 1];
    client.send(&data);
    client.eof();
    assert_eq!(client.finish().1, "sent=262145 received=0");
    assert_eq!(server.finish().0, data);
}

#[test]
fn handshake_deadline_is_separate_from_the_transfer() -> io::Result<()> {
    let listener = TcpListener::bind((LOOPBACK, 0))?;
    let config = tls::ClientConfig::from_ca_file(CA)?;
    let tcp = Client::new()
        .timeout(Duration::from_millis(200))
        .connect(listener.local_addr()?)?;
    let (_silent_peer, _) = listener.accept()?;
    let err = tcp.into_tls_client(&config, "localhost").err().unwrap();
    assert_eq!(err.kind(), ErrorKind::TimedOut);
    Ok(())
}

fn pair() -> io::Result<(tls::Connection, tls::Connection)> {
    let config = tls::ServerConfig::from_pem_files(CERT, KEY)?;
    let listener = Listener::bind((LOOPBACK, 0))?
        .timeout(LIMIT)
        .shutdown_on_eof(true);
    let client = Client::new()
        .timeout(LIMIT)
        .shutdown_on_eof(true)
        .connect(listener.local_addr()?)?;
    let server = listener.accept()?.finish_on_peer_eof(false);
    let worker = thread::spawn(move || server.into_tls_server(&config));
    let client = client.into_tls_client(&tls::ClientConfig::from_ca_file(CA)?, "localhost")?;
    let server = worker.join().unwrap()?;
    assert_eq!(client.peer_addr()?, server.local_addr()?);
    assert_eq!(client.local_addr()?, server.peer_addr()?);
    assert_eq!(client.info().cipher_suite, server.info().cipher_suite);
    Ok((client, server))
}

#[test]
fn simultaneous_large_transfers_make_progress_under_backpressure() -> io::Result<()> {
    let (client, server) = pair()?;
    let data = vec![0xab; 4 * 1024 * 1024 + 11];
    let reply = vec![0x12; 4 * 1024 * 1024 + 7];
    thread::scope(|scope| -> io::Result<()> {
        let worker = scope.spawn(|| {
            let mut output = Vec::new();
            let stats = server.transfer(reply.as_slice(), &mut output)?;
            io::Result::Ok((stats, output))
        });
        let mut output = Vec::new();
        let stats = client.transfer(data.as_slice(), &mut output)?;
        let (other, received) = worker.join().unwrap()?;
        assert!(!stats.timed_out && !other.timed_out);
        assert!(output == reply && received == data);
        assert_eq!(stats.sent, other.received);
        assert_eq!(stats.received, other.sent);
        Ok(())
    })
}

fn peer(
    addr: SocketAddr,
    version: &'static rustls::SupportedProtocolVersion,
) -> io::Result<rustls::StreamOwned<rustls::ClientConnection, TcpStream>> {
    use rustls::pki_types::{CertificateDer, pem::PemObject};
    let mut roots = rustls::RootCertStore::empty();
    roots
        .add(CertificateDer::from_pem_file(CA).unwrap())
        .unwrap();
    let config = rustls::ClientConfig::builder_with_provider(
        rustls::crypto::aws_lc_rs::default_provider().into(),
    )
    .with_protocol_versions(&[version])
    .unwrap()
    .with_root_certificates(roots)
    .with_no_client_auth();
    let conn =
        rustls::ClientConnection::new(config.into(), "localhost".try_into().unwrap()).unwrap();
    let socket = TcpStream::connect_timeout(&addr, LIMIT)?;
    socket.set_read_timeout(Some(LIMIT))?;
    socket.set_write_timeout(Some(LIMIT))?;
    let mut stream = rustls::StreamOwned::new(conn, socket);
    stream.conn.complete_io(&mut stream.sock)?;
    Ok(stream)
}

#[test]
fn tls12_client_can_finish_a_transfer_with_close_notify() -> io::Result<()> {
    let (server, addr) = listen(&["-d"]);
    let mut stream = peer(addr, &rustls::version::TLS12)?;
    stream.write_all(b"tls12")?;
    stream.conn.send_close_notify();
    stream.flush()?;
    assert_eq!(stream.read(&mut [0])?, 0);
    let (out, log) = server.finish();
    assert_eq!(out, b"tls12");
    assert!(log.contains("TLSv1.2"), "{log}");
    Ok(())
}

#[test]
fn partial_output_is_preserved_but_a_missing_close_notify_is_an_error() -> io::Result<()> {
    let (server, addr) = listen(&["-d", "--stats"]);
    let mut stream = peer(addr, &rustls::version::TLS13)?;
    let data = vec![0xab; 16 * 1024 + 1];
    stream.write_all(&data)?;
    stream.flush()?;
    // Keep the TCP read side open so an unrelated reset cannot satisfy the test.
    stream.sock.shutdown(Shutdown::Write)?;
    let (out, log) = server.finish_with_code(1);
    assert!(out == data);
    assert!(log.contains("TCP EOF without TLS close_notify"), "{log}");
    assert!(!log.contains("sent="), "{log}");
    Ok(())
}

#[test]
fn incoming_tls13_data_does_not_extend_the_eof_deadline() -> io::Result<()> {
    let (mut server, addr) = listen(&["-q1", "--stats"]);
    let mut stream = peer(addr, &rustls::version::TLS13)?;
    let start = Instant::now();
    server.eof();
    assert_eq!(stream.read(&mut [0])?, 0);
    // Keep the peer's write half open and active beyond the one-second deadline.
    while server.child.try_wait()?.is_none() {
        assert!(
            start.elapsed() < Duration::from_secs(4),
            "EOF timer kept restarting"
        );
        if stream.write_all(b"x").and_then(|_| stream.flush()).is_err() {
            break;
        }
        thread::sleep(Duration::from_millis(100));
    }
    let (out, log) = server.finish();
    assert!(start.elapsed() >= Duration::from_millis(900));
    assert!(!out.is_empty() && out.iter().all(|&b| b == b'x'));
    assert!(
        log.ends_with(&format!("sent=0 received={}", out.len())),
        "{log}"
    );
    Ok(())
}

#[test]
fn tls_over_ipv6_verifies_the_ip_when_available() {
    let Ok(probe) = TcpListener::bind("[::1]:0") else {
        return;
    };
    drop(probe);
    let server = Nn::start(&["-6lvdw5", "--tls", "--cert", CERT, "--key", KEY, "::1", "0"]);
    let ready = server.stderr.recv_timeout(LIMIT).unwrap();
    let port = ready.strip_prefix("Listening on ::1 ").unwrap();
    let mut client = Nn::start(&["--tls", "--ca", CA, "-6nNw5", "::1", port]);
    client.send(b"v6");
    client.eof();
    assert!(client.finish().0.is_empty());
    assert_eq!(server.finish().0, b"v6");
}

#[test]
fn tls_propagates_input_and_output_errors_without_success_callbacks() -> io::Result<()> {
    struct Broken;
    impl Read for Broken {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            Err(io::Error::other("input failed"))
        }
    }
    let (client, _peer) = pair()?;
    let err = client
        .on_finish(|_| panic!("input error reported as success"))
        .transfer(Broken, io::sink())
        .unwrap_err();
    assert_eq!(err.to_string(), "input failed");

    let (client, server) = pair()?;
    let worker = thread::spawn(move || client.transfer(b"payload".as_slice(), io::sink()));
    let err = server
        .on_finish(|_| panic!("output error reported as success"))
        .receive(&mut [][..])
        .unwrap_err();
    assert_eq!(err.kind(), ErrorKind::WriteZero);
    let _ = worker.join().unwrap();
    Ok(())
}

#[test]
fn idle_timeout_works_while_stdin_is_blocked() {
    let (server, addr) = listen(&["-d"]);
    let client = Nn::start(&[
        "--tls",
        "--ca",
        CA,
        "-vvw1",
        LOOPBACK,
        &addr.port().to_string(),
    ]);
    let (out, log) = client.finish();
    assert!(out.is_empty());
    assert!(log.ends_with("Idle timeout"), "{log}");
    assert!(server.finish().0.is_empty());
}

#[test]
fn library_receives_after_sending_close_notify() -> io::Result<()> {
    let (client, server) = pair()?;
    let (end, reason) = std::sync::mpsc::channel();
    let worker = thread::spawn(move || {
        let mut output = Vec::new();
        let stats = server
            .on_finish(move |why| end.send(why).unwrap())
            .receive(&mut output)?;
        io::Result::Ok((stats, output))
    });
    let stats = client.transfer(b"after shutdown".as_slice(), io::sink())?;
    let (other, out) = worker.join().unwrap()?;
    assert_eq!(out, b"after shutdown");
    assert_eq!(stats.sent, other.received);
    assert_eq!(reason.try_recv().unwrap(), TransferEnd::PeerEof);
    Ok(())
}

#[test]
fn unclean_peer_close_is_not_a_successful_eof() -> io::Result<()> {
    let (client, server) = pair()?;
    drop(client);
    let err = server
        .on_finish(|_| panic!("unclean EOF"))
        .receive(io::sink())
        .unwrap_err();
    assert!(
        matches!(
            err.kind(),
            ErrorKind::UnexpectedEof
                | ErrorKind::ConnectionReset
                | ErrorKind::ConnectionAborted
                | ErrorKind::BrokenPipe
        ),
        "{err}"
    );
    Ok(())
}

#[test]
fn rejects_empty_or_invalid_credentials_and_protocols() {
    assert!(tls::ClientConfig::from_ca_file(KEY).is_err());
    assert!(tls::ServerConfig::from_pem_files(CERT, CA).is_err());
    assert!(tls::ServerConfig::from_pem_files(CA, KEY).is_err());
    assert!(
        tls::ClientConfig::from_ca_file(CA)
            .unwrap()
            .alpn("")
            .is_err()
    );
    assert!(
        tls::ServerConfig::from_pem_files(CERT, KEY)
            .unwrap()
            .alpn([0; 256])
            .is_err()
    );
}
