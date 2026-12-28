mod common;

use std::io::ErrorKind;
use std::net::{SocketAddr, UdpSocket};
use std::time::Duration;

use common::{LIMIT, LOOPBACK, Nn};

fn socket() -> UdpSocket {
    let socket = UdpSocket::bind((LOOPBACK, 0)).unwrap();
    socket.set_read_timeout(Some(LIMIT)).unwrap();
    socket.set_write_timeout(Some(LIMIT)).unwrap();
    socket
}

fn client(peer: &UdpSocket, flags: &[&str]) -> Nn {
    let port = peer.local_addr().unwrap().port().to_string();
    let mut args = flags.to_vec();
    args.extend([LOOPBACK, &port]);
    Nn::start(&args)
}

fn expect_packet(socket: &UdpSocket, expected: &[u8]) -> SocketAddr {
    let mut buf = [0; 128];
    let (n, addr) = socket.recv_from(&mut buf).unwrap();
    assert_eq!(&buf[..n], expected);
    addr
}

#[test]
fn trace_shows_each_udp_sender_and_escapes_untrusted_bytes() {
    let (mut server, addr) = Nn::listen(&["--trace", "-ulkW2", LOOPBACK, "0"]);
    let first = socket();
    let second = socket();
    first.send_to(b"", addr).unwrap();
    let empty = server.stderr.recv_timeout(LIMIT).unwrap();
    assert!(empty.contains("← RX"));
    assert!(empty.ends_with(&format!("0 B  {}  \"\"", first.local_addr().unwrap())));

    let payload = "猫\n\"\\\x1b[31m".as_bytes();
    second.send_to(payload, addr).unwrap();
    let message = server.stderr.recv_timeout(LIMIT).unwrap();
    assert!(message.contains(&second.local_addr().unwrap().to_string()));
    assert!(message.contains("猫\\n\\\"\\\\"));
    assert!(!message.chars().any(char::is_control));
    assert!(
        server
            .stderr
            .recv_timeout(LIMIT)
            .unwrap()
            .ends_with("UDP transfer complete")
    );
    server.child.kill().unwrap();
    assert_eq!(server.stdout.recv_timeout(LIMIT).unwrap(), payload);
}

#[test]
fn udp_hex_trace_groups_sixteen_bytes_and_preserves_empty_messages() {
    let peer = socket();
    let mut nn = client(&peer, &["-uvW2", "--verbose", "--trace=hex", "--stats"]);
    nn.send(b"hi");
    let addr = expect_packet(&peer, b"hi");
    let packet = b"0123456789abcdef\0\xff";
    peer.send_to(packet, addr).unwrap();
    peer.send_to(b"", addr).unwrap();
    let (out, log) = nn.finish();
    assert_eq!(out, packet);
    assert_eq!(log.matches("→ TX").count(), 1);
    assert_eq!(log.matches("← RX").count(), 2);
    assert!(log.contains("00000000  68 69 "));
    assert!(log.contains("|0123456789abcdef|\n  00000010  00 ff "));
    assert!(log.contains("|..|"));
    assert!(log.contains(&format!("0 B  {}", peer.local_addr().unwrap())));
    assert!(log.contains(&format!(
        "Selecting UDP peer {}",
        peer.local_addr().unwrap()
    )));
    assert_eq!(log.matches("UDP receive limit reached").count(), 1);
    assert!(log.ends_with("sent=2 received=18"));
}

#[test]
fn debug_reports_the_eof_deadline_without_logging_udp_data() {
    let peer = socket();
    let mut nn = client(&peer, &["--ipv4", "-uvvq0", "-W1", "-w5"]);
    nn.send(b"private datagram");
    nn.eof();
    expect_packet(&peer, b"private datagram");
    let (out, log) = nn.finish();
    assert!(out.is_empty());
    assert!(log.ends_with("Input EOF deadline reached"), "{log}");
    assert!(!log.contains("private") && !log.contains("TX") && !log.contains("sent="));
    assert!(!log.contains("limit reached") && !log.contains("Idle timeout"));
}

#[test]
fn client_sends_no_probe_and_receives_after_stdin_eof() {
    let peer = socket();
    let mut nn = client(&peer, &["-4unv", "-W2", "--stats", "-w5"]);
    nn.send(b"\xff\0ping");
    nn.eof();
    let addr = expect_packet(&peer, b"\xff\0ping");
    peer.send_to(b"", addr).unwrap();
    peer.send_to(b"\0pong\xfe", addr).unwrap();
    let (out, log) = nn.finish();
    assert_eq!(out, b"\0pong\xfe");
    assert!(log.contains("UDP peer"));
    assert!(log.ends_with("sent=6 received=6"));
}

#[test]
fn udp_quit_zero_sends_the_converted_input_and_exits_without_a_reply() {
    let peer = socket();
    let mut nn = client(&peer, &["-u", "--crlf", "--quit-after=0", "--stats"]);
    nn.send(b"one\ntwo\r\n");
    nn.eof();
    expect_packet(&peer, b"one\r\ntwo\r\n");
    let (out, log) = nn.finish();
    assert!(out.is_empty());
    assert_eq!(log, "sent=10 received=0");
}

#[test]
fn listener_replies_to_and_accepts_only_the_first_sender() {
    let (mut server, addr) = Nn::listen(&["-ulvW2", "-s", LOOPBACK, "-p0", "--stats"]);
    let first = socket();
    let second = socket();
    server.send(b"reply");
    first.send_to(b"one", addr).unwrap();
    assert_eq!(expect_packet(&first, b"reply"), addr);
    second.send_to(b"ignore", addr).unwrap();
    first.send_to(b"two", addr).unwrap();
    let (out, log) = server.finish();
    assert_eq!(out, b"onetwo");
    assert!(log.ends_with("sent=5 received=6"));
}

#[test]
fn keep_open_receives_multiple_senders_without_choosing_a_reply_target() {
    let (mut server, addr) = Nn::listen(&["-ulkvW1", "--stats", LOOPBACK, "0"]);
    let first = socket();
    let second = socket();
    first.send_to(b"one", addr).unwrap();
    assert_eq!(
        server.stderr.recv_timeout(LIMIT).unwrap(),
        "sent=0 received=3"
    );
    server.send(b"no automatic reply");
    second.send_to(b"two", addr).unwrap();
    assert_eq!(
        server.stderr.recv_timeout(LIMIT).unwrap(),
        "sent=0 received=3"
    );

    for socket in [first, second] {
        socket
            .set_read_timeout(Some(Duration::from_millis(100)))
            .unwrap();
        let err = socket.recv_from(&mut [0; 32]).unwrap_err();
        assert!(matches!(
            err.kind(),
            ErrorKind::WouldBlock | ErrorKind::TimedOut
        ));
    }
    server.child.kill().unwrap();
    assert_eq!(server.stdout.recv_timeout(LIMIT).unwrap(), b"onetwo");
}

#[test]
fn empty_first_datagram_counts_without_ending_the_transfer() {
    let (server, addr) = Nn::listen(&["--udp", "-ldv", "--recv-limit=2", LOOPBACK, "0"]);
    let peer = socket();
    peer.send_to(b"", addr).unwrap();
    assert!(
        server
            .stderr
            .recv_timeout(LIMIT)
            .unwrap()
            .contains("UDP peer")
    );
    let packet = vec![0xab; 1400];
    peer.send_to(&packet, addr).unwrap();
    let (out, _) = server.finish();
    assert_eq!(out.len(), packet.len());
    assert!(out == packet);
}

#[test]
#[cfg(target_os = "linux")]
fn large_ipv6_datagram_is_not_truncated_to_the_tcp_buffer_size() {
    let Ok(peer) = UdpSocket::bind("[::1]:0") else {
        return;
    };
    peer.set_read_timeout(Some(LIMIT)).unwrap();
    let port = peer.local_addr().unwrap().port().to_string();
    let mut nn = Nn::start(&["--ipv6", "-unW1", "::1", &port]);
    nn.send(b"ready");
    let addr = expect_packet(&peer, b"ready");
    let packet = vec![0xab; 60_000];
    peer.send_to(&packet, addr).unwrap();
    assert!(nn.finish().0 == packet);
}

#[test]
fn udp_sends_and_replies_each_extend_the_idle_deadline() {
    let peer = socket();
    let mut nn = client(&peer, &["-uw1", "-W3", "--stats"]);
    nn.send(b"x");
    let addr = expect_packet(&peer, b"x");

    // Each direction stays active for longer than the one-second timeout.
    for _ in 0..3 {
        std::thread::sleep(Duration::from_millis(400));
        nn.send(b"x");
        assert_eq!(expect_packet(&peer, b"x"), addr);
    }
    nn.eof();
    for _ in 0..3 {
        std::thread::sleep(Duration::from_millis(400));
        peer.send_to(b"a\n\0\xff", addr).unwrap();
    }
    let (out, log) = nn.finish();
    assert_eq!(out, b"a\n\0\xff".repeat(3));
    assert_eq!(log, "sent=4 received=12");
}

#[test]
fn udp_idle_timeout_ends_with_open_stdin() {
    let peer = socket();
    let mut nn = client(&peer, &["-uw1", "--stats"]);
    nn.send(b"ping");
    let addr = expect_packet(&peer, b"ping");
    peer.send_to(b"pong", addr).unwrap();
    let (out, log) = nn.finish();
    assert_eq!(out, b"pong");
    assert_eq!(log, "sent=4 received=4");
}

#[test]
fn udp_ipv6_loopback_when_available() {
    let Ok(peer) = UdpSocket::bind("[::1]:0") else {
        return;
    };
    peer.set_read_timeout(Some(LIMIT)).unwrap();
    let port = peer.local_addr().unwrap().port().to_string();
    let mut nn = Nn::start(&["-6unW1", "::1", &port]);
    nn.send(b"hello");
    let addr = expect_packet(&peer, b"hello");
    assert!(addr.is_ipv6());
    peer.send_to(b"world", addr).unwrap();
    assert_eq!(nn.finish().0, b"world");
}
