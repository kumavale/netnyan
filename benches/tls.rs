//! Run with `cargo bench --frozen --features tls --bench tls`.
#[path = "support/measure.rs"]
mod measure;
#[path = "support/pipes.rs"]
mod pipes;

use std::io::{self, BufRead, BufReader, Read, Write};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use measure::{latency, measure, throughput};
use netnyan::{Client, Listener, TransferStats, tls};

const HOST: &str = "127.0.0.1";
const CA: &str = "tests/fixtures/tls/ca.pem";
const CERT: &str = "tests/fixtures/tls/localhost.pem";
const KEY: &str = "tests/fixtures/tls/test-only.key";
const ALPN: &str = "bench/1";
const TIMEOUT: Duration = Duration::from_secs(10);
const MIB: usize = 1024 * 1024;

struct Peers {
    listener: Listener,
    server: tls::ServerConfig,
    client: tls::ClientConfig,
}

impl Peers {
    fn new() -> io::Result<Self> {
        Ok(Self {
            listener: Listener::bind((HOST, 0))?.timeout(TIMEOUT),
            server: tls::ServerConfig::from_pem_files(CERT, KEY)?.alpn(ALPN)?,
            client: tls::ClientConfig::from_ca_file(CA)?.alpn(ALPN)?,
        })
    }

    fn connect(&self, finish_on_peer_eof: bool) -> io::Result<(tls::Connection, tls::Connection)> {
        let client = Client::new()
            .timeout(TIMEOUT)
            .shutdown_on_eof(true)
            .connect(self.listener.local_addr()?)?;
        let server = self
            .listener
            .accept()?
            .finish_on_peer_eof(finish_on_peer_eof);
        let (client, server) = thread::scope(|scope| {
            let worker = scope.spawn(|| server.into_tls_server(&self.server));
            (
                client.into_tls_client(&self.client, "localhost"),
                worker.join().unwrap(),
            )
        });
        let (client, server) = (client?, server?);
        for conn in [&client, &server] {
            assert_eq!(conn.info().version, "TLSv1.3");
            assert_eq!(conn.info().alpn.as_deref(), Some(ALPN.as_bytes()));
        }
        assert_eq!(client.info().cipher_suite, server.info().cipher_suite);
        Ok((client, server))
    }
}

fn check(stats: TransferStats, sent: usize, received: usize) {
    assert_eq!(
        stats,
        TransferStats {
            sent: sent as u64,
            received: received as u64,
            timed_out: false
        }
    );
}

fn handshake(peers: &Peers) -> io::Result<()> {
    let times = measure("TLS client handshake", 5, 101, || {
        let (client, server) = peers.connect(true)?;
        let elapsed = client.info().handshake_duration;
        client.close()?;
        check(server.receive(io::sink())?, 0, 0);
        Ok(elapsed)
    })?;
    latency(times);
    Ok(())
}

fn bulk(peers: &Peers, case: &str, upload: &[u8], reply: &[u8]) -> io::Result<()> {
    let mut at_client = Vec::with_capacity(reply.len());
    let mut at_server = Vec::with_capacity(upload.len());
    let times = measure(&format!("TLS library {case}"), 2, 21, || {
        let (client, server) = peers.connect(false)?;
        at_client.clear();
        at_server.clear();
        // Same timing boundaries as the TCP library bench, through orderly EOF.
        let start = Instant::now();
        let (local, remote) = thread::scope(|scope| {
            let worker = scope.spawn(|| {
                if reply.is_empty() {
                    server.receive(&mut at_server)
                } else {
                    server.transfer(reply, &mut at_server)
                }
            });
            (
                client.transfer(upload, &mut at_client),
                worker.join().unwrap(),
            )
        });
        let elapsed = start.elapsed();
        check(local?, upload.len(), reply.len());
        check(remote?, reply.len(), upload.len());
        assert!(
            at_client == reply && at_server == upload,
            "TLS payload mismatch"
        );
        Ok(elapsed)
    })?;
    throughput(times, (upload.len() + reply.len()) / MIB);
    Ok(())
}

fn round_trip(peers: &Peers, size: usize) -> io::Result<()> {
    let (client, server) = peers.connect(true)?;
    // Feed the server's output back into its input. The client side keeps
    // exactly one message in flight, independent of TLS record boundaries.
    let (echo_in, echo_out) = io::pipe()?;
    let (input, mut send) = io::pipe()?;
    let (mut receive, output) = io::pipe()?;
    let mut message = vec![0x55; size];
    let mut reply = vec![0; size];
    let mut sequence = 0_u64;
    thread::scope(move |scope| -> io::Result<()> {
        let echo = scope.spawn(move || server.transfer(echo_in, echo_out));
        let relay = scope.spawn(move || client.transfer(input, output));
        let times = measure(&format!("TLS RTT {size} B"), 100, 2001, || {
            sequence += 1;
            message[..8].copy_from_slice(&sequence.to_le_bytes());
            let start = Instant::now();
            send.write_all(&message)?;
            receive.read_exact(&mut reply)?;
            let elapsed = start.elapsed();
            assert!(reply == message, "TLS echo mismatch");
            Ok(elapsed)
        })?;
        drop(send);
        assert_eq!(receive.read(&mut [0])?, 0);
        let total = sequence as usize * size;
        check(relay.join().unwrap()?, total, total);
        check(echo.join().unwrap()?, total, total);
        latency(times);
        Ok(())
    })
}

fn command() -> Command {
    let mut nn = Command::new(env!("CARGO_BIN_EXE_nn"));
    nn.args(["--tls", "--alpn", ALPN, "-n", "-w5"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped());
    nn
}

fn cli(upload: &[u8], reply: &[u8]) -> io::Result<Duration> {
    let mut server = command()
        .args(["-lv", "--cert", CERT, "--key", KEY, HOST, "0"])
        .stderr(Stdio::piped())
        .spawn()?;
    let mut log = BufReader::new(server.stderr.take().unwrap());
    let mut server_in = server.stdin.take().unwrap();
    let mut server_out = server.stdout.take().unwrap();
    thread::scope(move |scope| {
        let listening = scope.spawn(move || pipes::wait(server, TIMEOUT));
        let mut ready = String::new();
        log.read_line(&mut ready)?;
        let port = ready
            .trim_end()
            .strip_prefix("Listening on 127.0.0.1 ")
            .ok_or_else(|| io::Error::other(format!("TLS listener failed: {ready}")))?;
        let mut client = command().args(["-N", "--ca", CA, HOST, port]).spawn()?;
        let mut client_in = client.stdin.take().unwrap();
        let mut client_out = client.stdout.take().unwrap();
        let connecting = scope.spawn(move || pipes::wait(client, TIMEOUT));

        let elapsed = pipes::exchange(
            &mut client_in,
            &mut server_out,
            &mut server_in,
            &mut client_out,
            upload,
            reply,
        )?;
        drop(client_in);
        drop(server_in);
        assert_eq!(client_out.read(&mut [0])?, 0);
        assert_eq!(server_out.read(&mut [0])?, 0);
        connecting.join().unwrap()?;
        listening.join().unwrap()?;
        let mut diagnostics = String::new();
        log.read_to_string(&mut diagnostics)?;
        assert!(
            diagnostics.contains("TLS version: TLSv1.3")
                && diagnostics.contains(&format!("ALPN: {ALPN}")),
            "{diagnostics}"
        );
        Ok(elapsed)
    })
}

fn main() -> io::Result<()> {
    let peers = Peers::new()?;
    handshake(&peers)?;
    for size in [64, 1200] {
        round_trip(&peers, size)?;
    }
    let upload: Vec<_> = (0..=255u8).cycle().take(8 * MIB).collect();
    let download: Vec<_> = upload.iter().rev().copied().collect();
    for (case, reply) in [("send", &[][..]), ("duplex", &download[..])] {
        bulk(&peers, case, &upload, reply)?;
        let times = measure(&format!("TLS CLI {case}"), 2, 63, || cli(&upload, reply))?;
        throughput(times, (upload.len() + reply.len()) / MIB);
    }
    Ok(())
}
