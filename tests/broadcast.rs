mod common;

use std::io::{self, ErrorKind, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use common::{LIMIT, LOOPBACK, Nn};
use netnyan::Listener;

fn listen(args: &[&str]) -> (Nn, SocketAddr) {
    let mut flags = vec!["-lv", "--broadcast", "--stats"];
    flags.extend(args);
    flags.extend([LOOPBACK, "0"]);
    Nn::listen(&flags)
}

fn wait(server: &Nn, pattern: &str) -> String {
    let mut log = String::new();
    let start = Instant::now();
    loop {
        let line = server
            .stderr
            .recv_timeout(LIMIT.saturating_sub(start.elapsed()))
            .unwrap_or_else(|_| panic!("missing {pattern:?} in {log}"));
        log.push_str(&line);
        log.push('\n');
        if line.contains(pattern) {
            return log;
        }
    }
}

fn connect(addr: SocketAddr) -> TcpStream {
    let client = TcpStream::connect_timeout(&addr, LIMIT).unwrap();
    client.set_read_timeout(Some(LIMIT)).unwrap();
    client.set_write_timeout(Some(LIMIT)).unwrap();
    client
}

fn joined(server: &Nn, addr: SocketAddr, count: usize) -> TcpStream {
    let client = connect(addr);
    let log = wait(server, &format!("Connected ({count} active)"));
    assert!(
        log.contains(&client.local_addr().unwrap().to_string()),
        "{log}"
    );
    client
}

fn expect_closed(socket: &mut TcpStream) {
    match socket.read(&mut [0]) {
        Ok(0) => {}
        Err(err)
            if matches!(
                err.kind(),
                ErrorKind::ConnectionReset | ErrorKind::ConnectionAborted
            ) => {}
        other => panic!("expected a closed socket, got {other:?}"),
    }
}

#[test]
fn late_join_receives_only_new_input_and_clients_never_hear_each_other() {
    let (mut server, addr) = listen(&["-CN", "--trace"]);
    let mut a = joined(&server, addr, 1);
    server.send(b"before\n");
    let mut before = [0; 8];
    a.read_exact(&mut before).unwrap();
    assert_eq!(&before, b"before\r\n");
    let mut b = joined(&server, addr, 2);
    a.write_all(b"one").unwrap();
    let rx = wait(&server, "RX");
    assert!(rx.contains("[#1 ") && rx.contains("one"), "{rx}");
    server.send(b"\x00\xff\r");
    for client in [&mut a, &mut b] {
        let mut data = [0; 3];
        client.read_exact(&mut data).unwrap();
        assert_eq!(data, [0, 255, b'\r']);
    }
    server.send(b"\nend\n");
    server.eof();
    for client in [&mut a, &mut b] {
        let mut data = Vec::new();
        client.read_to_end(&mut data).unwrap();
        assert_eq!(data, b"\nend\r\n");
    }
    b.write_all(b"two").unwrap();
    a.shutdown(Shutdown::Write).unwrap();
    b.shutdown(Shutdown::Write).unwrap();
    let (bytes, log) = server.finish();
    assert_eq!(bytes, b"onetwo");
    assert!(
        log.contains("[#2 ") && log.contains("TX") && log.contains("two"),
        "{log}"
    );
    assert!(log.ends_with("sent=26 received=6"), "{log}");
}

#[test]
fn excess_clients_are_refused_and_departing_clients_release_capacity() {
    let (server, addr) = listen(&["-d", "--max-clients", "2"]);
    let mut first = joined(&server, addr, 1);
    let mut second = joined(&server, addr, 2);
    let mut excess = connect(addr);
    wait(&server, "maximum clients reached");
    expect_closed(&mut excess);
    first.write_all(b"a").unwrap();
    drop(first);
    wait(&server, "Disconnected (1 active)");
    let mut third = joined(&server, addr, 2);
    third.write_all(b"b").unwrap();
    drop(third);
    wait(&server, "Disconnected (1 active)");
    second.write_all(b"c").unwrap();
    drop(second);
    let (out, log) = server.finish();
    assert_eq!(out, b"abc");
    assert!(log.contains("connections=3 rejected=1"), "{log}");
    assert!(log.ends_with("sent=0 received=3"), "{log}");
}

#[test]
fn last_client_leaving_ends_a_nonpersistent_server_even_with_open_stdin() {
    let (mut server, addr) = listen(&[]);
    let a = joined(&server, addr, 1);
    let mut b = joined(&server, addr, 2);
    drop(a);
    wait(&server, "Disconnected (1 active)");
    server.send(b"ok");
    let mut message = [0; 2];
    b.read_exact(&mut message).unwrap();
    assert_eq!(&message, b"ok");
    drop(b);
    assert!(server.finish().1.ends_with("sent=2 received=0"));
}

#[test]
fn shared_workers_relay_both_directions_without_reordering_or_echoing() -> io::Result<()> {
    const CLIENTS: u8 = 6;
    const SIZE: usize = 512 * 1024 + 37;
    let (joined, ready) = mpsc::channel();
    let (traced, traces) = mpsc::channel();
    let listener = Listener::bind((LOOPBACK, 0))?
        .timeout(LIMIT)
        .shutdown_on_eof(true);
    let addr = listener.local_addr()?;
    let server = listener
        .into_broadcast()
        .on_connect(move |_, count| joined.send(count).unwrap())
        .trace(move |peer, event| {
            traced
                .send((
                    thread::current().id(),
                    peer.id,
                    event.direction,
                    event.bytes.len(),
                ))
                .unwrap();
        });
    let (source, mut input) = io::pipe()?;
    let worker = thread::spawn(move || {
        let mut output = Vec::new();
        let stats = server.serve(source, &mut output)?;
        io::Result::Ok((stats, output))
    });
    let mut sockets = Vec::new();
    for id in 1..=CLIENTS {
        sockets.push(connect(addr));
        assert_eq!(ready.recv_timeout(LIMIT).unwrap(), id as usize);
    }
    let payload: Vec<_> = (0..SIZE).map(|i| (i >> 4) as u8).collect();
    thread::scope(|scope| -> io::Result<()> {
        for (id, mut socket) in (0..CLIENTS).zip(sockets) {
            let mut writer = socket.try_clone()?;
            let expected = &payload;
            scope.spawn(move || {
                // Each peer's high bits identify its stream in the merged output.
                let bytes: Vec<_> = (0..SIZE).map(|i| id << 5 | (i % 31) as u8).collect();
                writer.write_all(&bytes).unwrap();
            });
            scope.spawn(move || {
                let mut out = Vec::new();
                socket.read_to_end(&mut out).unwrap();
                assert!(&out == expected);
            });
        }
        input.write_all(&payload)?;
        drop(input);
        Ok(())
    })?;
    let (stats, output) = worker.join().unwrap()?;
    let total = SIZE as u64 * u64::from(CLIENTS);
    assert_eq!(
        (stats.received, stats.sent, stats.slow_clients),
        (total, total, 0)
    );
    let mut counts = [0; CLIENTS as usize];
    for byte in output {
        let pos = &mut counts[(byte >> 5) as usize];
        assert_eq!(byte & 31, (*pos % 31) as u8);
        *pos += 1;
    }
    assert_eq!(counts, [SIZE; CLIENTS as usize]);
    let mut threads = std::collections::HashSet::new();
    let mut by_peer = [[0; 2]; CLIENTS as usize];
    for (thread, peer, direction, size) in traces {
        threads.insert(thread);
        by_peer[peer as usize - 1][usize::from(direction == netnyan::Direction::Send)] += size;
    }
    assert!(threads.len() <= 2, "plain TCP should share workers");
    assert_eq!(by_peer, [[SIZE; 2]; CLIENTS as usize]);
    Ok(())
}

#[test]
fn quiet_workers_resume_for_replies_reconnects_and_input_eof() {
    // No idle timeout to rescue a missing socket or input notification.
    let (mut server, addr) = listen(&["-kq0", "--trace"]);
    for round in 0..2 {
        let mut first = joined(&server, addr, 1);
        let mut second = joined(&server, addr, 2);
        let mut third = joined(&server, addr, 3);
        // Let the workers go quiet. The third client shares the first worker.
        thread::sleep(Duration::from_millis(25));
        third.write_all(b"reply").unwrap();
        wait(&server, "RX");
        server.send(b"ok");
        for client in [&mut first, &mut second, &mut third] {
            let mut bytes = [0; 2];
            client.read_exact(&mut bytes).unwrap();
            assert_eq!(&bytes, b"ok");
        }
        if round == 0 {
            drop((first, second, third));
            wait(&server, "Disconnected (0 active)");
        } else {
            thread::sleep(Duration::from_millis(25));
            server.eof();
            for client in [&mut first, &mut second, &mut third] {
                expect_closed(client);
            }
        }
    }
    let (out, log) = server.finish();
    assert_eq!(out, b"replyreply");
    assert!(log.ends_with("sent=12 received=10"), "{log}");
}

#[test]
fn idle_timeout_is_per_peer() {
    let (server, addr) = listen(&["-dw1"]);
    let mut active = joined(&server, addr, 1);
    let other = joined(&server, addr, 2);
    let mut idle = joined(&server, addr, 3);
    // Leave two different deadlines on the same worker.
    drop(other);
    wait(&server, "Disconnected (2 active)");
    for _ in 0..6 {
        active.write_all(b"x").unwrap();
        thread::sleep(Duration::from_millis(220));
    }
    let log = wait(&server, "Idle timeout (1 active)");
    assert!(log.contains("[#3 "), "{log}");
    expect_closed(&mut idle);
    active.write_all(b"y").unwrap();
    drop(active);
    assert_eq!(server.finish().0, b"xxxxxxy");
}

#[test]
fn positive_eof_deadline_is_shared_even_with_keep_open() {
    let (mut server, addr) = listen(&["-kq1"]);
    let mut a = joined(&server, addr, 1);
    let mut b = joined(&server, addr, 2);
    server.send(b"A");
    let start = Instant::now();
    server.eof();
    for peer in [&mut a, &mut b] {
        let mut out = Vec::new();
        peer.read_to_end(&mut out).unwrap();
        assert_eq!(out, b"A");
        peer.write_all(b"b").unwrap();
    }
    assert_eq!(server.finish().0, b"bb");
    assert!((Duration::from_millis(900)..Duration::from_secs(4)).contains(&start.elapsed()));
}

#[test]
fn zero_eof_delay_drains_both_writers_before_exit() {
    let (mut server, addr) = listen(&["-q0"]);
    let mut first = joined(&server, addr, 1);
    let mut second = joined(&server, addr, 2);
    let input = vec![42; 256 * 1024 + 1];
    thread::scope(|scope| {
        let read = |socket: &mut TcpStream| {
            let mut received = Vec::new();
            socket.read_to_end(&mut received).unwrap();
            assert!(received == input);
        };
        scope.spawn(move || read(&mut first));
        scope.spawn(move || read(&mut second));
        server.send(&input);
        server.eof();
    });
    let (_, log) = server.finish();
    assert!(log.ends_with("sent=524290 received=0"), "{log}");
}

#[test]
fn keep_open_discards_input_during_a_gap_and_does_not_replay_it() -> io::Result<()> {
    // Acknowledging the next read proves the previous chunk entered the FIFO
    // before the next client connected. No scheduling sleeps are needed.
    struct Reader(mpsc::Receiver<Vec<u8>>, mpsc::Sender<()>);
    impl Read for Reader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.1.send(()).unwrap();
            let chunk = self.0.recv_timeout(LIMIT).unwrap();
            buf[..chunk.len()].copy_from_slice(&chunk);
            Ok(chunk.len())
        }
    }
    let (send, input) = mpsc::channel();
    let (read, ack) = mpsc::channel();
    let (events, observed) = mpsc::channel();
    let disconnected = events.clone();
    let server = Listener::bind((LOOPBACK, 0))?
        .timeout(LIMIT)
        .quit_after_eof(Duration::ZERO)
        .into_broadcast()
        .keep_open(true)
        .on_connect(move |peer, _| events.send((peer.id, true)).unwrap())
        .on_disconnect(move |peer, _, _| disconnected.send((peer.id, false)).unwrap());
    let addr = server.local_addr()?;
    let worker = thread::spawn(move || server.serve(Reader(input, read), io::sink()));
    let mut first = connect(addr);
    assert_eq!(observed.recv_timeout(LIMIT).unwrap(), (1, true));
    ack.recv_timeout(LIMIT).unwrap();
    send.send(b"1".to_vec()).unwrap();
    first.read_exact(&mut [0])?;
    ack.recv_timeout(LIMIT).unwrap();
    drop(first);
    assert_eq!(observed.recv_timeout(LIMIT).unwrap(), (1, false));
    send.send(b"secret".to_vec()).unwrap();
    ack.recv_timeout(LIMIT).unwrap();
    let mut next = connect(addr);
    assert_eq!(observed.recv_timeout(LIMIT).unwrap(), (2, true));
    send.send(b"2".to_vec()).unwrap();
    send.send(vec![]).unwrap();
    let mut bytes = Vec::new();
    next.read_to_end(&mut bytes)?;
    assert_eq!(bytes, b"2");
    let stats = worker.join().unwrap()?;
    assert_eq!(
        (stats.connections, stats.active, stats.discarded, stats.sent),
        (2, 0, 6, 2)
    );
    Ok(())
}

#[test]
fn configuration_and_local_io_errors_are_fatal() -> io::Result<()> {
    struct BadInput;
    impl Read for BadInput {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            Err(io::Error::other("input failed"))
        }
    }
    let bind = || Listener::bind((LOOPBACK, 0)).map(|l| l.timeout(LIMIT).into_broadcast());
    let err = bind()?
        .max_clients(0)
        .serve(BadInput, io::sink())
        .unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidInput);

    let server = bind()?;
    let mut a = connect(server.local_addr()?);
    assert_eq!(
        server.serve(BadInput, io::sink()).unwrap_err().to_string(),
        "input failed"
    );
    expect_closed(&mut a);

    let server = bind()?;
    let mut b = connect(server.local_addr()?);
    b.write_all(b"data")?;
    assert_eq!(
        server.receive(&mut [][..]).unwrap_err().kind(),
        ErrorKind::WriteZero
    );
    expect_closed(&mut b);
    Ok(())
}

#[cfg(feature = "tls")]
#[test]
fn tls_clients_join_only_after_negotiation_and_stalled_handshakes_count() {
    let (mut server, addr) = listen(&[
        "--tls",
        "--cert",
        "tests/fixtures/tls/localhost.pem",
        "--key",
        "tests/fixtures/tls/test-only.key",
        "--alpn",
        "test/1",
        "--max-clients=3",
        "-Nw5",
    ]);
    let start = || {
        Nn::start(&[
            "--tls",
            "--ca",
            "tests/fixtures/tls/ca.pem",
            "--alpn",
            "test/1",
            "-dw5",
            LOOPBACK,
            &addr.port().to_string(),
        ])
    };
    let a = start();
    wait(&server, "Connected (1 active)");
    let mut incomplete = connect(addr);
    let b = start();
    let log = wait(&server, "Connected (2 active)");
    assert!(log.contains("ALPN: test/1"), "{log}");
    let mut excess = connect(addr);
    wait(&server, "maximum clients reached");
    expect_closed(&mut excess);
    server.send(b"both\n");
    incomplete.write_all(b"plain text").unwrap();
    wait(&server, "TLS handshake failed");
    server.eof();
    for client in [a, b] {
        assert_eq!(client.finish().0, b"both\n");
    }
    let (_, log) = server.finish();
    assert!(log.contains("connections=2 rejected=2"), "{log}");
    assert!(log.ends_with("sent=10 received=0"), "{log}");
}

#[cfg(feature = "tls")]
#[test]
fn tls_shutdown_cancels_pending_handshakes_and_quarantines_bad_clients() {
    let (mut server, addr) = listen(&[
        "--tls",
        "--cert",
        "tests/fixtures/tls/localhost.pem",
        "--key",
        "tests/fixtures/tls/test-only.key",
        "--max-clients=2",
        "-kq0",
        "-w30",
    ]);
    let client = || {
        Nn::start(&[
            "--tls",
            "--ca",
            "tests/fixtures/tls/ca.pem",
            "-dw5",
            LOOPBACK,
            &addr.port().to_string(),
        ])
    };
    let good = client();
    wait(&server, "Connected (1 active)");
    let mut other = client();
    wait(&server, "Connected (2 active)");
    other.child.kill().unwrap();
    wait(&server, "Disconnected:");
    let mut incomplete = connect(addr);
    let mut excess = connect(addr);
    wait(&server, "maximum clients reached");
    expect_closed(&mut excess);
    server.send(b"still here");
    server.eof();
    // Neither a 30-second handshake nor a dead client should delay -q0.
    assert_eq!(good.finish().0, b"still here");
    let (_, log) = server.finish();
    assert!(log.ends_with("sent=10 received=0"), "{log}");
    expect_closed(&mut incomplete);
}
