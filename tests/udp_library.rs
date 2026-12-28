use std::io::{self, ErrorKind};
use std::net::UdpSocket;
use std::num::NonZeroUsize;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use netnyan::{Direction, TransferEnd, TransferOptions, UdpEndpoint};

const LIMIT: Duration = Duration::from_secs(5);
const LOCAL: (&str, u16) = ("127.0.0.1", 0);

#[test]
fn background_input_cannot_send_after_the_receive_limit() -> io::Result<()> {
    struct Delayed {
        reading: mpsc::Sender<()>,
        release: mpsc::Receiver<()>,
    }

    impl io::Read for Delayed {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.reading.send(()).unwrap();
            self.release.recv_timeout(LIMIT).unwrap();
            buf[0] = 42;
            Ok(1)
        }
    }

    let server = UdpSocket::bind(LOCAL)?;
    let client = UdpEndpoint::connect(server.local_addr()?)?
        .timeout(LIMIT)
        .recv_limit(NonZeroUsize::new(1));
    let addr = client.local_addr()?;
    let (reading, started) = mpsc::channel();
    let (resume, release) = mpsc::channel();
    let worker =
        thread::spawn(move || client.transfer_background(Delayed { reading, release }, io::sink()));
    started.recv_timeout(LIMIT).unwrap();
    server.send_to(b"done", addr)?;
    let stats = worker.join().unwrap()?;
    assert_eq!((stats.sent, stats.received, stats.timed_out), (0, 4, false));

    resume.send(()).unwrap();
    // The reader must exit after the pending read, without reading again.
    assert_eq!(
        started.recv_timeout(LIMIT),
        Err(mpsc::RecvTimeoutError::Disconnected)
    );
    server.set_read_timeout(Some(Duration::from_millis(100)))?;
    let err = server.recv_from(&mut [0; 1]).unwrap_err();
    assert!(matches!(
        err.kind(),
        ErrorKind::WouldBlock | ErrorKind::TimedOut
    ));
    Ok(())
}

#[test]
fn background_udp_preserves_chunks_trace_and_stats_after_crlf() -> io::Result<()> {
    let server = UdpEndpoint::bind(LOCAL)?.timeout(LIMIT);
    let (log, events) = mpsc::channel();
    let (finish, reasons) = mpsc::channel();
    let client = UdpEndpoint::connect(server.local_addr()?)?
        .on_finish(move |reason| finish.send(reason).unwrap())
        .crlf(true)
        .quit_after_eof(Duration::ZERO)
        .timeout(LIMIT)
        .trace(move |event| {
            log.send((event.direction, event.bytes.to_vec())).unwrap();
        });
    let mut data = vec![b'x'; 1199];
    data.extend_from_slice(b"\nend");
    let stats = client.transfer_background(io::Cursor::new(data), io::sink())?;
    assert_eq!(
        reasons.try_iter().collect::<Vec<_>>(),
        [TransferEnd::EofDeadline]
    );
    assert_eq!(stats.sent, 1204);
    assert!(!stats.timed_out);
    let mut first = vec![b'x'; 1199];
    first.push(b'\r');
    let expected = [first, b"\nend".to_vec()];
    // Trace order is deterministic, but UDP delivery order is not.
    let mut received = [server.recv_from()?.0, server.recv_from()?.0];
    received.sort_by_key(|packet| std::cmp::Reverse(packet.len()));
    assert_eq!(received, expected);
    for expected in expected {
        assert_eq!(events.try_recv().unwrap(), (Direction::Send, expected));
    }
    Ok(())
}

#[test]
fn background_udp_reports_input_errors_and_panicking_send_callbacks() -> io::Result<()> {
    struct Broken;
    impl io::Read for Broken {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            Err(io::Error::from(ErrorKind::InvalidData))
        }
    }

    let server = UdpEndpoint::bind(LOCAL)?;
    let client = || UdpEndpoint::connect(server.local_addr()?);
    let error = client()?
        .timeout(LIMIT)
        .transfer_background(Broken, io::sink())
        .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::InvalidData);

    let error = client()?
        .timeout(LIMIT)
        .trace(|_| panic!("send trace failed"))
        .transfer_background(b"ping".as_slice(), io::sink())
        .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Other);
    Ok(())
}

#[test]
fn reusable_buffer_preserves_packet_boundaries_and_clears_on_error() -> io::Result<()> {
    let server = UdpEndpoint::bind(LOCAL)?.timeout(LIMIT);
    let client = UdpEndpoint::connect(server.local_addr()?)?;
    let mut packet = vec![1];
    let large = vec![0xff; 1400];
    client.send(&large)?;
    let peer = server.recv_from_into(&mut packet)?;
    assert_eq!(peer, client.local_addr()?);
    assert_eq!(packet, large);
    let capacity = packet.capacity();
    for data in [b"".as_slice(), b"next"] {
        client.send(data)?;
        assert_eq!(server.recv_from_into(&mut packet)?, peer);
        assert_eq!(packet, data);
        assert_eq!(packet.capacity(), capacity);
    }
    let server = server.timeout(Duration::from_millis(100));
    let err = server.recv_from_into(&mut packet).unwrap_err();
    assert!(matches!(
        err.kind(),
        ErrorKind::WouldBlock | ErrorKind::TimedOut
    ));
    assert!(packet.is_empty());
    assert_eq!(packet.capacity(), capacity);
    Ok(())
}

#[test]
#[cfg(target_os = "linux")]
fn recv_from_into_keeps_a_large_ipv6_packet_intact() -> io::Result<()> {
    let Ok(server) = UdpEndpoint::bind("[::1]:0") else {
        return Ok(());
    };
    let server = server.timeout(LIMIT);
    let client = UdpEndpoint::connect(server.local_addr()?)?;
    let data = vec![0xab; 60_000];
    client.send(&data)?;
    let mut packet = Vec::with_capacity(16);
    assert_eq!(server.recv_from_into(&mut packet)?, client.local_addr()?);
    assert!(packet == data);
    Ok(())
}

#[test]
fn invalid_options_do_not_send_consume_or_accept_datagrams() -> io::Result<()> {
    let invalid = TransferOptions::new().timeout(Duration::ZERO);
    let mut server = UdpEndpoint::bind(LOCAL)?.with_options(invalid);
    let mut client = UdpEndpoint::connect(server.local_addr()?)?.with_options(invalid);
    assert_eq!(
        client.send(b"bad").unwrap_err().kind(),
        ErrorKind::InvalidInput
    );
    assert_eq!(
        server
            .send_to(b"bad", client.local_addr()?)
            .unwrap_err()
            .kind(),
        ErrorKind::InvalidInput
    );
    let mut input = io::Cursor::new(b"unread");
    let err = client.transfer(&mut input, io::sink()).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidInput);
    assert_eq!(input.position(), 0);

    client.timeout(LIMIT).send(b"queued")?;
    assert_eq!(
        server.select_peer().unwrap_err().kind(),
        ErrorKind::InvalidInput
    );
    assert_eq!(server.peer_addr(), None);
    assert_eq!(
        server.recv_from().unwrap_err().kind(),
        ErrorKind::InvalidInput
    );
    assert_eq!(
        server.receive(io::sink()).unwrap_err().kind(),
        ErrorKind::InvalidInput
    );
    assert_eq!(server.timeout(LIMIT).recv_from()?.0, b"queued");
    Ok(())
}

#[test]
fn shared_options_preserve_the_udp_limit_and_leave_raw_packets_unchanged() -> io::Result<()> {
    let options = TransferOptions::new().crlf(true).timeout(LIMIT);
    let mut server = UdpEndpoint::bind(LOCAL)?
        .recv_limit(NonZeroUsize::new(1))
        .with_options(options);
    let client = UdpEndpoint::connect(server.local_addr()?)?.with_options(options);
    client.send(b"raw\n")?;
    let mut data = Vec::new();
    let stats = server.receive(&mut data)?;
    assert!(!stats.timed_out);
    assert_eq!(stats.received, 4);
    assert_eq!(data, b"raw\n");
    Ok(())
}

#[test]
fn trace_preserves_datagrams_and_does_not_count_peeking() -> io::Result<()> {
    let (log, events) = std::sync::mpsc::channel();
    let mut server = UdpEndpoint::bind(LOCAL)?
        .timeout(LIMIT)
        .trace(move |event| {
            log.send((event.direction, event.udp_peer, event.bytes.to_vec()))
                .unwrap();
        });
    let client = UdpEndpoint::connect(server.local_addr()?)?.timeout(LIMIT);
    client.send(b"")?;
    let peer = server.select_peer()?;
    assert!(events.try_recv().is_err());
    server.recv_from()?;
    server.send(b"ok")?;
    assert_eq!(
        events.try_recv().unwrap(),
        (Direction::Receive, Some(peer), vec![])
    );
    assert_eq!(
        events.try_recv().unwrap(),
        (Direction::Send, Some(peer), b"ok".to_vec())
    );
    assert!(events.try_recv().is_err());
    Ok(())
}

#[test]
fn individual_datagrams_preserve_boundaries_and_sources() -> io::Result<()> {
    let server = UdpEndpoint::bind(LOCAL)?.timeout(LIMIT);
    let client = UdpEndpoint::connect(server.local_addr()?)?.timeout(LIMIT);
    assert_eq!(server.peer_addr(), None);
    assert_eq!(client.peer_addr(), Some(server.local_addr()?));
    assert_eq!(
        server.send(b"no peer").unwrap_err().kind(),
        ErrorKind::NotConnected
    );

    for payload in [&b"one"[..], b"", b"two\0\xff"] {
        client.send(payload)?;
        let (data, from) = server.recv_from()?;
        assert_eq!(from, client.local_addr()?);
        assert_eq!(data, payload);
        server.send_to(&data, from)?;
        assert_eq!(client.recv_from()?, (data, server.local_addr()?));
    }
    Ok(())
}

#[test]
fn peer_selection_preserves_first_packet_and_excludes_other_senders() -> io::Result<()> {
    let mut server = UdpEndpoint::bind(LOCAL)?.timeout(LIMIT);
    let address = server.local_addr()?;
    let a = UdpEndpoint::connect(address)?;
    let b = UdpEndpoint::connect(address)?;
    a.send(b"first")?;
    assert_eq!(server.select_peer()?, a.local_addr()?);
    b.send(b"foreign")?;
    assert_eq!(server.select_peer()?, a.local_addr()?);
    assert_eq!(server.recv_from()?.0, b"first");
    a.send(b"next")?;
    assert_eq!(server.recv_from()?.0, b"next");
    assert_eq!(
        server
            .send_to(b"wrong", b.local_addr()?)
            .unwrap_err()
            .kind(),
        ErrorKind::InvalidInput
    );
    Ok(())
}

#[test]
fn stream_transfer_bounds_payloads_and_waits_for_reply_limit() -> io::Result<()> {
    let server = UdpEndpoint::bind(LOCAL)?.timeout(LIMIT);
    let mut client = UdpEndpoint::connect(server.local_addr()?)?
        .timeout(LIMIT)
        .recv_limit(NonZeroUsize::new(2));
    let worker = thread::spawn(move || -> io::Result<()> {
        let (first, from) = server.recv_from()?;
        let (last, _) = server.recv_from()?;
        let mut sizes = [first.len(), last.len()];
        sizes.sort();
        assert_eq!(sizes, [17, 1200]);
        server.send_to(b"", from)?;
        server.send_to(b"ack", from)
    });
    let request = vec![5; 1200 + 17];
    let mut reply = Vec::new();
    let stats = client.transfer(&request[..], &mut reply)?;
    worker.join().unwrap()?;
    assert_eq!(reply, b"ack");
    assert_eq!(stats.sent, request.len() as u64);
    assert_eq!(stats.received, 3);
    assert!(!stats.timed_out);
    Ok(())
}

#[test]
fn eof_deadline_keeps_udp_replies_and_crlf_only_affects_streams() -> io::Result<()> {
    let server = UdpEndpoint::bind(LOCAL)?.timeout(LIMIT);
    let mut client = UdpEndpoint::connect(server.local_addr()?)?
        .crlf(true)
        .timeout(LIMIT)
        .quit_after_eof(Duration::from_millis(250));
    client.send(b"raw\n")?;
    let (packet, from) = server.recv_from()?;
    assert_eq!(packet, b"raw\n");
    server.send_to(b"reply\n", from)?;

    let mut reply = Vec::new();
    let stats = client.transfer(&b"text\n"[..], &mut reply)?;
    assert_eq!(server.recv_from()?.0, b"text\r\n");
    assert_eq!(reply, b"reply\n");
    assert_eq!(stats.sent, 6);
    assert_eq!(stats.received, 6);
    assert!(!stats.timed_out);
    Ok(())
}

#[test]
fn unconnected_receive_times_out_and_is_reusable() -> io::Result<()> {
    let mut server = UdpEndpoint::bind(LOCAL)?.timeout(Duration::from_millis(200));
    let stats = server.receive(io::sink())?;
    assert!(stats.timed_out);
    assert_eq!(stats.received, 0);
    let client = UdpSocket::bind(LOCAL)?;
    client.send_to(b"after", server.local_addr()?)?;
    let mut received = Vec::new();
    let stats = server
        .recv_limit(NonZeroUsize::new(1))
        .receive(&mut received)?;
    assert!(!stats.timed_out);
    assert_eq!(received, b"after");
    Ok(())
}
