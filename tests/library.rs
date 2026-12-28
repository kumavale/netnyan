use std::io::{self, ErrorKind, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

use netnyan::{
    AddressFamily, Client, Connection, Direction, Input, Listener, TransferEnd, TransferOptions,
    TransferStats,
};

const LIMIT: Duration = Duration::from_secs(5);
const LOCAL: (&str, u16) = ("127.0.0.1", 0);

fn pair(client: Client) -> io::Result<(Connection, TcpStream)> {
    let listener = TcpListener::bind(LOCAL)?;
    let address = listener.local_addr()?;
    let connection = client.connect(address)?;
    let (peer, _) = listener.accept()?;
    peer.set_read_timeout(Some(LIMIT))?;
    peer.set_write_timeout(Some(LIMIT))?;
    assert_eq!(connection.peer_addr()?, address);
    Ok((connection, peer))
}

// Leave the socket timeout unset so only the transfer's own cancellation
// can release a waiting worker. Bound the test even if that cancellation fails.
fn run_with_watchdog(
    transfer: impl FnOnce() -> io::Result<TransferStats> + Send + 'static,
) -> thread::Result<io::Result<TransferStats>> {
    let (done, wait) = mpsc::channel();
    let worker = thread::spawn(move || {
        let result = transfer();
        let _ = done.send(());
        result
    });
    // A panic disconnects the channel and is returned by join.
    assert_ne!(wait.recv_timeout(LIMIT), Err(RecvTimeoutError::Timeout));
    worker.join()
}

#[test]
fn a_panicking_trace_releases_the_other_worker_in_either_direction() -> io::Result<()> {
    for direction in [Direction::Send, Direction::Receive] {
        let (connection, mut peer) = pair(Client::new())?;
        let connection = connection.trace(move |event| {
            if event.direction == direction {
                panic!("trace failed");
            }
        });
        peer.write_all(b"response")?;
        let result = run_with_watchdog(move || connection.transfer(&b"request"[..], io::sink()));
        assert!(result.is_err());
    }
    Ok(())
}

#[test]
fn a_panicking_background_reader_reports_an_error() -> io::Result<()> {
    struct Broken;
    impl Read for Broken {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            panic!("input failed");
        }
    }
    let (connection, _peer) = pair(Client::new())?;
    let mut input = Input::background(Broken)?;
    let result = run_with_watchdog(move || connection.transfer_from(&mut input, io::sink()));
    assert_eq!(result.unwrap().unwrap_err().kind(), ErrorKind::Other);
    Ok(())
}

#[test]
fn a_failed_output_ends_an_unlimited_upload_and_keeps_its_error() -> io::Result<()> {
    let (connection, mut peer) = pair(Client::new())?;
    // Let the sender fill the socket buffers before the output fails. The
    // peer never reads and keeps the socket open until the transfer returns.
    peer.write_all(b"does not fit")?;
    let connection = connection.trace(|event| {
        if event.direction == Direction::Receive {
            thread::sleep(Duration::from_millis(150));
        }
    });
    let result = run_with_watchdog(move || connection.transfer(io::repeat(0), &mut [][..]));
    assert_eq!(result.unwrap().unwrap_err().kind(), ErrorKind::WriteZero);
    Ok(())
}

#[test]
fn shared_options_preserve_tcp_eof_policy_and_allow_receive_only() -> io::Result<()> {
    let options = TransferOptions::new().timeout(LIMIT).crlf(true);
    let listener = Listener::bind(LOCAL)?.with_options(options);
    let client = Client::new()
        .shutdown_on_eof(true)
        .with_options(options)
        .connect(listener.local_addr()?)?;
    let server = listener.accept()?;
    assert_eq!(server.local_addr()?, client.peer_addr()?);
    assert_eq!(client.local_addr()?, server.peer_addr()?);
    let worker = thread::spawn(move || client.transfer(&b"hello\n"[..], io::sink()));
    let mut request = Vec::new();
    let received = server.receive(&mut request)?;
    let sent = worker.join().unwrap()?;
    assert_eq!(request, b"hello\r\n");
    assert_eq!(sent.sent, 7);
    assert_eq!(received.received, sent.sent);
    assert_eq!(received.sent, 0);
    assert!(!received.timed_out && !sent.timed_out);
    Ok(())
}

#[test]
fn accepted_connection_can_finish_a_reply_after_peer_eof() -> io::Result<()> {
    let listener = Listener::bind(LOCAL)?.timeout(LIMIT);
    let mut peer = TcpStream::connect_timeout(&listener.local_addr()?, LIMIT)?;
    peer.set_read_timeout(Some(LIMIT))?;
    peer.write_all(b"request")?;
    peer.shutdown(Shutdown::Write)?;
    let connection = listener.accept()?.finish_on_peer_eof(false);
    let mut request = Vec::new();
    let stats = connection.transfer(&b"reply"[..], &mut request)?;
    let mut response = Vec::new();
    peer.read_to_end(&mut response)?;
    assert_eq!(request, b"request");
    assert_eq!(response, b"reply");
    assert_eq!(stats.sent, 5);
    assert!(!stats.timed_out);
    Ok(())
}

#[test]
fn zero_timeout_is_rejected_before_connect_accept_or_input() -> io::Result<()> {
    let invalid = TransferOptions::new().timeout(Duration::ZERO);
    assert_eq!(
        invalid.validate().unwrap_err().kind(),
        ErrorKind::InvalidInput
    );
    invalid
        .timeout(None)
        .quit_after_eof(Duration::ZERO)
        .validate()?;
    let no_addresses: &[SocketAddr] = &[];
    let err = Client::new()
        .with_options(invalid)
        .connect(no_addresses)
        .unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidInput);

    let listener = Listener::bind(LOCAL)?.with_options(invalid);
    let _peer = TcpStream::connect_timeout(&listener.local_addr()?, LIMIT)?;
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        ErrorKind::InvalidInput
    );
    let connection = listener.timeout(LIMIT).accept()?;
    let mut input = io::Cursor::new(b"unread");
    let err = connection
        .with_options(invalid)
        .transfer(&mut input, io::sink())
        .unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidInput);
    assert_eq!(input.position(), 0);
    Ok(())
}

#[test]
fn transfer_borrows_buffers_and_reads_the_reply_after_sending_fin() -> io::Result<()> {
    let (connection, mut peer) = pair(Client::new().timeout(LIMIT).shutdown_on_eof(true))?;
    let server = thread::spawn(move || -> io::Result<Vec<u8>> {
        let mut bytes = Vec::new();
        peer.read_to_end(&mut bytes)?;
        peer.write_all(b"ok\0")?;
        Ok(bytes)
    });

    let request: Vec<_> = (0..=255).cycle().take(131_073).collect();
    let mut response = Vec::new();
    let stats = connection.transfer(request.as_slice(), &mut response)?;
    assert_eq!(stats.sent, request.len() as u64);
    assert_eq!(stats.received, 3);
    assert!(!stats.timed_out);
    assert_eq!(response, b"ok\0");
    assert!(server.join().unwrap()? == request);
    Ok(())
}

#[test]
fn accepted_connections_can_outlive_the_listener() -> io::Result<()> {
    let listener = Listener::bind(LOCAL)?.timeout(LIMIT).shutdown_on_eof(true);
    let mut peer = TcpStream::connect_timeout(&listener.local_addr()?, LIMIT)?;
    peer.set_read_timeout(Some(LIMIT))?;
    let connection = listener.accept()?;
    drop(listener);
    assert_eq!(connection.peer_addr()?, peer.local_addr()?);

    let writer = thread::spawn(move || -> io::Result<()> {
        assert_eq!(peer.read(&mut [0])?, 0);
        peer.write_all(b"reply")
    });
    let mut bytes = Vec::new();
    let stats = connection.transfer_from(&mut Input::empty(), &mut bytes)?;
    writer.join().unwrap()?;
    assert_eq!(bytes, b"reply");
    assert_eq!(stats.received, 5);
    assert_eq!(stats.sent, 0);
    assert!(!stats.timed_out);
    Ok(())
}

#[test]
fn replies_do_not_extend_the_eof_deadline() -> io::Result<()> {
    let delay = Duration::from_millis(400);
    let (connection, mut peer) = pair(Client::new().timeout(LIMIT).quit_after_eof(delay))?;
    let server = thread::spawn(move || -> io::Result<()> {
        assert_eq!(peer.read(&mut [0])?, 0);
        for _ in 0..20 {
            if peer.write_all(b".").is_err() {
                break;
            }
            thread::sleep(Duration::from_millis(100));
        }
        Ok(())
    });
    let start = Instant::now();
    let mut reply = Vec::new();
    let stats = connection.transfer_from(&mut Input::empty(), &mut reply)?;
    assert!(start.elapsed() >= delay);
    server.join().unwrap()?;
    assert!((1..20).contains(&reply.len()));
    assert_eq!(stats.received, reply.len() as u64);
    assert!(!stats.timed_out);
    Ok(())
}

#[test]
fn idle_timeout_preserves_partial_output() -> io::Result<()> {
    let (connection, mut peer) = pair(
        Client::new()
            .timeout(Duration::from_millis(200))
            .quit_after_eof(LIMIT),
    )?;
    peer.write_all(b"abc")?;
    let mut bytes = Vec::new();
    let (finish, reasons) = mpsc::channel();
    let stats = connection
        .on_finish(move |reason| finish.send(reason).unwrap())
        .transfer(io::empty(), &mut bytes)?;
    assert_eq!(
        reasons.try_iter().collect::<Vec<_>>(),
        [TransferEnd::IdleTimeout]
    );
    assert_eq!(bytes, b"abc");
    assert_eq!(
        stats,
        TransferStats {
            sent: 0,
            received: 3,
            timed_out: true
        }
    );
    Ok(())
}

#[test]
fn reports_input_errors_without_waiting_for_peer_eof() -> io::Result<()> {
    struct Broken;
    impl Read for Broken {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            Err(io::Error::new(ErrorKind::InvalidData, "bad input"))
        }
    }

    let (connection, _peer) = pair(Client::new().timeout(LIMIT))?;
    let err = connection.transfer(Broken, io::sink()).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidData);
    Ok(())
}

#[test]
fn reports_output_errors_even_when_input_has_ended() -> io::Result<()> {
    let (connection, mut peer) = pair(Client::new().timeout(LIMIT))?;
    peer.write_all(b"does not fit")?;
    peer.shutdown(Shutdown::Write)?;
    let mut output = [0; 2];
    let err = connection
        .on_finish(|_| panic!("failed transfer reported success"))
        .transfer(io::empty(), &mut output[..])
        .unwrap_err();
    assert_eq!(err.kind(), ErrorKind::WriteZero);
    Ok(())
}

#[test]
fn address_family_filters_before_connecting() -> io::Result<()> {
    let v4 = SocketAddr::from(([127, 0, 0, 1], 42));
    let v6 = SocketAddr::from(([0, 0, 0, 0, 0, 0, 0, 1], 42));
    let addresses = &[v6, v4][..];
    assert_eq!(AddressFamily::Any.resolve(addresses)?, addresses);
    assert_eq!(AddressFamily::V4.resolve(addresses)?, [v4]);
    assert_eq!(AddressFamily::V6.resolve(addresses)?, [v6]);
    assert_eq!(
        AddressFamily::V6.resolve(v4).unwrap_err().kind(),
        ErrorKind::AddrNotAvailable
    );
    Ok(())
}
