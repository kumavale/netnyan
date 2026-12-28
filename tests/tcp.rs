mod common;

use std::io::{self, ErrorKind, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

use common::{LIMIT, LOOPBACK, Nn};

fn bounded(socket: TcpStream) -> TcpStream {
    // A socket accepted on Windows inherits the listener's nonblocking mode.
    socket.set_nonblocking(false).unwrap();
    socket.set_read_timeout(Some(LIMIT)).unwrap();
    socket.set_write_timeout(Some(LIMIT)).unwrap();
    socket
}

fn client(args: &[&str]) -> (Nn, TcpStream) {
    let listener = TcpListener::bind((LOOPBACK, 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port().to_string();
    let mut args = args.to_vec();
    args.extend([LOOPBACK, &port]);
    let process = Nn::start(&args);
    let start = Instant::now();
    loop {
        match listener.accept() {
            Ok((peer, _)) => return (process, bounded(peer)),
            Err(err) if err.kind() == ErrorKind::WouldBlock => {
                assert!(start.elapsed() < LIMIT, "nn did not connect");
                thread::sleep(Duration::from_millis(5));
            }
            Err(err) => panic!("{err}"),
        }
    }
}

fn assert_waiting(peer: &mut TcpStream) {
    peer.set_read_timeout(Some(Duration::from_millis(150)))
        .unwrap();
    let error = peer.read(&mut [0]).unwrap_err();
    assert!(matches!(
        error.kind(),
        ErrorKind::TimedOut | ErrorKind::WouldBlock
    ));
    peer.set_read_timeout(Some(LIMIT)).unwrap();
}

#[test]
fn trace_reports_the_converted_request_and_keeps_stdout_binary() {
    let (mut client, mut peer) = client(&["--trace", "-CN", "--stats"]);
    let connected = client.stderr.recv_timeout(LIMIT).unwrap();
    assert!(connected.starts_with("[+") && connected.contains("Connected to"));
    client.send(b"hi\n");
    client.eof();
    let mut request = Vec::new();
    peer.read_to_end(&mut request).unwrap();
    assert_eq!(request, b"hi\r\n");
    let sent = client.stderr.recv_timeout(LIMIT).unwrap();
    assert!(sent.contains("→ TX") && sent.ends_with("4 B  \"hi\\r\\n\""));
    peer.write_all(b"\xff").unwrap();
    peer.shutdown(Shutdown::Write).unwrap();
    let (out, log) = client.finish();
    assert_eq!(out, b"\xff");
    assert!(log.contains("← RX") && log.contains("1 B  \"\\xff\""));
    assert!(log.contains("Disconnected"));
    assert!(log.ends_with("sent=4 received=1"));
}

#[test]
fn debug_reports_attempts_and_peer_eof_without_logging_payloads() {
    let (mut client, mut peer) = client(&["--ipv4", "-vvq5"]);
    client.send(b"private request");
    client.eof();
    let mut request = Vec::new();
    peer.read_to_end(&mut request).unwrap();
    assert_eq!(request, b"private request");
    peer.write_all(b"private response\0\xff").unwrap();
    peer.shutdown(Shutdown::Write).unwrap();

    let (out, log) = client.finish();
    assert_eq!(out, b"private response\0\xff");
    let addr = peer.local_addr().unwrap();
    assert!(
        log.contains(&format!("Resolved \"{LOOPBACK}\" to [{addr}]")),
        "{log}"
    );
    assert!(log.contains(&format!("Connecting to TCP {addr}")));
    assert!(log.contains(&format!("Connection to {addr} succeeded!")));
    assert!(log.ends_with("Disconnected (TCP peer EOF)"));
    assert!(!log.contains("deadline") && !log.contains("private"));
    assert!(!log.contains("sent=") && !log.contains("received="));
    assert!(!log.contains("TX") && !log.contains("RX"));
}

#[test]
fn verbose_once_only_reports_the_connection() {
    let (client, peer) = client(&["--verbose", "-d"]);
    peer.shutdown(Shutdown::Write).unwrap();
    let (out, log) = client.finish();
    assert!(out.is_empty());
    assert_eq!(
        log,
        format!("Connection to {} succeeded!", peer.local_addr().unwrap())
    );
}

#[test]
fn closed_stderr_does_not_interrupt_tcp_or_change_the_exit_code() {
    for args in [&["-v", "-q0"][..], &["--stats", "-q0"], &["-z"]] {
        let listener = TcpListener::bind((LOOPBACK, 0)).unwrap();
        let port = listener.local_addr().unwrap().port().to_string();
        let (stdin, mut input) = io::pipe().unwrap();
        input.write_all(b"hello").unwrap();
        drop(input);
        let (reader, writer) = io::pipe().unwrap();
        drop(reader);
        let status = Command::new(env!("CARGO_BIN_EXE_nn"))
            .args(args)
            .args(["-w2", LOOPBACK, &port])
            .stdin(stdin)
            .stderr(writer)
            .status()
            .unwrap();
        assert!(status.success(), "{args:?}: {status}");
        listener.set_nonblocking(true).unwrap();
        let mut payload = Vec::new();
        bounded(listener.accept().unwrap().0)
            .read_to_end(&mut payload)
            .unwrap();
        let expected: &[u8] = if args.contains(&"-z") { b"" } else { b"hello" };
        assert_eq!(payload, expected, "{args:?}");
    }
}

#[test]
fn zero_mode_exchanges_no_data_and_does_not_wait_for_stdin() {
    let (client, mut peer) = client(&["-4nz", "--stats"]);
    assert_eq!(peer.read(&mut [0]).unwrap(), 0);
    let (out, log) = client.finish();
    assert!(out.is_empty());
    assert!(log.contains("succeeded"));
    assert!(log.ends_with("sent=0 received=0"));
}

#[test]
fn short_binary_writes_are_immediate_and_peer_fin_allows_a_reply() {
    let (mut client, mut peer) = client(&[]);
    client.send(b"\0\xff");
    let mut buf = [0; 2];
    peer.read_exact(&mut buf).unwrap();
    assert_eq!(&buf, b"\0\xff");
    peer.write_all(b"\xfe\0hello").unwrap();
    peer.shutdown(Shutdown::Write).unwrap();
    client.send(b"ok");
    peer.read_exact(&mut buf).unwrap();
    assert_eq!(&buf, b"ok");
    client.eof();
    let (out, log) = client.finish();
    assert_eq!(out, b"\xfe\0hello");
    assert!(log.is_empty());
}

#[test]
fn default_stdin_eof_does_not_half_close_tcp() {
    let (mut client, mut peer) = client(&[]);
    client.send(b"x");
    client.eof();
    peer.read_exact(&mut [0]).unwrap();
    assert_waiting(&mut peer);
    peer.write_all(b"response").unwrap();
    peer.shutdown(Shutdown::Write).unwrap();
    assert_eq!(client.finish().0, b"response");
}

#[test]
fn shutdown_on_eof_keeps_receiving_and_stats_go_to_stderr() {
    let (mut client, mut peer) = client(&["-N", "--stats"]);
    client.send(b"request");
    client.eof();
    let mut request = Vec::new();
    peer.read_to_end(&mut request).unwrap();
    assert_eq!(request, b"request");
    peer.write_all(b"response").unwrap();
    peer.shutdown(Shutdown::Write).unwrap();
    let (out, log) = client.finish();
    assert_eq!(out, b"response");
    assert_eq!(log, "sent=7 received=8");
}

#[test]
fn crlf_handles_split_pairs_and_only_converts_outgoing_bytes() {
    let (mut client, mut peer) = client(&["-Cq5", "--stats"]);
    client.send(b"x\nraw\r\n\r");
    // Force separate reads on either side of the last CRLF.
    let mut first = [0; 9];
    peer.read_exact(&mut first).unwrap();
    assert_eq!(&first, b"x\r\nraw\r\n\r");
    client.send(b"\n\xff\n");
    client.eof();
    let mut rest = Vec::new();
    peer.read_to_end(&mut rest).unwrap();
    assert_eq!(rest, b"\n\xff\r\n");
    peer.write_all(b"reply\n").unwrap();
    peer.shutdown(Shutdown::Write).unwrap();
    let (out, log) = client.finish();
    assert_eq!(out, b"reply\n");
    assert_eq!(log, "sent=13 received=6");
}

#[test]
fn listener_quit_zero_sends_all_input_without_waiting_for_peer_eof() {
    let (mut server, addr) = Nn::listen(&["-lvCq0", LOOPBACK, "0"]);
    let mut peer = bounded(TcpStream::connect_timeout(&addr, LIMIT).unwrap());
    server.send(b"ready\n");
    server.eof();
    let mut bytes = Vec::new();
    peer.read_to_end(&mut bytes).unwrap();
    assert_eq!(bytes, b"ready\r\n");
    assert!(server.finish().0.is_empty());
}

#[test]
fn large_simultaneous_transfers_preserve_every_byte() {
    let (mut client, mut peer) = client(&["-N", "--stats"]);
    let mut stdin = client.child.stdin.take().unwrap();
    // Make reordered chunks visible and finish with a partial read.
    let mut payload: Vec<u8> = (0..1_048_576u32).flat_map(u32::to_le_bytes).collect();
    payload.extend_from_slice(b"last chunk");
    let reply = vec![0xa5; 4_194_315];
    let writer = thread::spawn(move || {
        stdin.write_all(&payload).unwrap();
        payload
    });
    peer.write_all(&reply).unwrap();
    let mut received = Vec::new();
    peer.read_to_end(&mut received).unwrap();
    peer.shutdown(Shutdown::Write).unwrap();
    assert!(received == writer.join().unwrap());
    let (out, log) = client.finish();
    assert!(out == reply);
    assert_eq!(
        log,
        format!("sent={} received={}", received.len(), reply.len())
    );
}

#[test]
fn debug_listener_logs_binding_and_the_actual_eof_deadline() {
    let mut server = Nn::start(&["-lvvq0", "--ipv4", LOOPBACK, "0"]);
    let resolved = server.stderr.recv_timeout(LIMIT).unwrap();
    assert!(resolved.contains("Resolved"));
    let binding = server.stderr.recv_timeout(LIMIT).unwrap();
    assert!(binding.ends_with("Binding TCP to 127.0.0.1:0"));
    let addr = server.listening_addr();
    let mut peer = bounded(TcpStream::connect_timeout(&addr, LIMIT).unwrap());
    server.eof();
    assert_eq!(peer.read(&mut [0]).unwrap(), 0);
    let (out, log) = server.finish();
    assert!(out.is_empty());
    assert!(log.contains("Connection received from"));
    assert!(log.ends_with("Input EOF deadline reached"));
}

#[test]
fn listener_exits_on_peer_eof_even_with_open_stdin() {
    let (server, addr) = Nn::listen(&["-lv", LOOPBACK, "0"]);
    let mut peer = bounded(TcpStream::connect_timeout(&addr, LIMIT).unwrap());
    peer.write_all(b"only one\0\xff").unwrap();
    peer.shutdown(Shutdown::Write).unwrap();
    let (out, log) = server.finish();
    assert_eq!(out, b"only one\0\xff");
    assert!(log.contains("Connection received"));
}

#[test]
fn keep_open_switches_to_the_next_peer_without_stdin_eof() {
    let (mut server, addr) = Nn::listen(&["-lkv", LOOPBACK, "0"]);
    let mut first = bounded(TcpStream::connect_timeout(&addr, LIMIT).unwrap());
    first.shutdown(Shutdown::Write).unwrap();
    assert_eq!(first.read(&mut [0]).unwrap(), 0);

    let mut second = bounded(TcpStream::connect_timeout(&addr, LIMIT).unwrap());
    server.send(b"next");
    let mut buf = [0; 4];
    second.read_exact(&mut buf).unwrap();
    assert_eq!(&buf, b"next");
}

#[test]
fn keep_open_serves_connections_in_order_not_concurrently() {
    let (mut server, addr) = Nn::listen(&["-kvN", "-s", LOOPBACK, "-lp", "0"]);
    server.eof();
    let mut first = bounded(TcpStream::connect_timeout(&addr, LIMIT).unwrap());
    assert_eq!(first.read(&mut [0]).unwrap(), 0);
    let mut second = bounded(TcpStream::connect_timeout(&addr, LIMIT).unwrap());
    assert_waiting(&mut second);
    first.write_all(b"first").unwrap();
    first.shutdown(Shutdown::Write).unwrap();
    assert_eq!(second.read(&mut [0]).unwrap(), 0);
    second.write_all(b"second").unwrap();
    second.shutdown(Shutdown::Write).unwrap();
    let mut third = bounded(TcpStream::connect_timeout(&addr, LIMIT).unwrap());
    assert_eq!(third.read(&mut [0]).unwrap(), 0);
    server.child.kill().unwrap();
    assert_eq!(server.stdout.recv_timeout(LIMIT).unwrap(), b"firstsecond");
}

#[test]
fn idle_timeout_works_with_open_stdin() {
    let (client, mut peer) = client(&["-vvw1"]);
    let start = Instant::now();
    assert_eq!(peer.read(&mut [0]).unwrap(), 0);
    assert!(start.elapsed() >= Duration::from_millis(700));
    let (out, log) = client.finish();
    assert!(out.is_empty());
    assert!(log.contains("Timeout set to 1s"));
    assert!(log.ends_with("Idle timeout"));
}

#[test]
fn incoming_data_resets_the_idle_timeout() {
    let (client, mut peer) = client(&["-dw1"]);
    for byte in b"hello" {
        thread::sleep(Duration::from_millis(300));
        peer.write_all(&[*byte]).unwrap();
    }
    peer.shutdown(Shutdown::Write).unwrap();
    assert_eq!(client.finish().0, b"hello");
}

#[test]
fn keep_open_reuses_stdin_after_an_idle_connection() {
    let (mut server, addr) = Nn::listen(&["-lkvw1", LOOPBACK, "0"]);
    let mut first = bounded(TcpStream::connect_timeout(&addr, LIMIT).unwrap());
    assert_eq!(first.read(&mut [0]).unwrap(), 0);
    let mut next = bounded(TcpStream::connect_timeout(&addr, LIMIT).unwrap());
    server.send(b"next");
    let mut buf = [0; 4];
    next.read_exact(&mut buf).unwrap();
    assert_eq!(&buf, b"next");
}

#[test]
fn keep_open_accepts_the_next_client_after_a_tcp_write_timeout() {
    let (mut server, addr) = Nn::listen(&["-lkvNw1", LOOPBACK, "0"]);
    let mut stalled = bounded(TcpStream::connect_timeout(&addr, LIMIT).unwrap());
    server.send(b"first");
    let mut first = [0; 5];
    stalled.read_exact(&mut first).unwrap();
    assert_eq!(&first, b"first");

    // Stop reading but keep the first connection open. Supply more than
    // the socket buffers can hold without blocking the test on the pipe.
    let mut stdin = server.child.stdin.take().unwrap();
    let writer =
        thread::spawn(move || io::copy(&mut io::repeat(42).take(16 * 1024 * 1024), &mut stdin));
    let mut next = bounded(TcpStream::connect_timeout(&addr, LIMIT).unwrap());
    let mut byte = [0];
    next.read_exact(&mut byte).unwrap();
    assert_eq!(byte, [42]);
    io::copy(&mut next, &mut io::sink()).unwrap();
    writer.join().unwrap().unwrap();
    assert!(server.child.try_wait().unwrap().is_none());
}

#[cfg(unix)]
#[test]
fn keep_open_does_not_treat_nonblocking_stdin_as_a_peer_timeout() {
    use std::os::{fd::OwnedFd, unix::net::UnixStream};

    let (stdin, _writer) = UnixStream::pair().unwrap();
    stdin.set_nonblocking(true).unwrap();
    let server = Nn::start_with_stdin(&["-lkvw1", LOOPBACK, "0"], OwnedFd::from(stdin).into());
    let _peer = TcpStream::connect_timeout(&server.listening_addr(), LIMIT).unwrap();
    let (_, log) = server.finish_with_code(1);
    assert!(log.contains("nn: "), "{log}");
    assert!(!log.contains("TCP write timed out"), "{log}");
}

#[test]
fn ipv6_loopback_when_available() {
    let Ok(listener) = TcpListener::bind("[::1]:0") else {
        return;
    };
    let port = listener.local_addr().unwrap().port().to_string();
    let client = Nn::start(&["--ipv6", "-vvnz", "::1", &port]);
    let (out, log) = client.finish();
    assert!(out.is_empty());
    assert!(log.contains(&format!("Connecting to TCP [::1]:{port}")));
    assert!(log.ends_with("TCP connection check complete (-z)"));
}
