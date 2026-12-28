//! Run with `cargo bench --frozen --bench broadcast` (add `--features tls` for TLS).
#[path = "support/measure.rs"]
mod measure;

use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use measure::{latency, measure, throughput};
use netnyan::{BroadcastEnd, BroadcastServer, Listener};

const LIMIT: Duration = Duration::from_secs(15);
const MIB: usize = 1024 * 1024;
const BULK: usize = 8 * MIB;

#[derive(Clone, Copy)]
enum Protocol {
    Tcp,
    #[cfg(feature = "tls")]
    Tls,
}

impl Protocol {
    fn label(self) -> &'static str {
        match self {
            Self::Tcp => "TCP",
            #[cfg(feature = "tls")]
            Self::Tls => "TLS",
        }
    }

    fn server(self, server: BroadcastServer) -> io::Result<BroadcastServer> {
        match self {
            Self::Tcp => Ok(server),
            #[cfg(feature = "tls")]
            Self::Tls => Ok(server.tls(netnyan::tls::ServerConfig::from_pem_files(
                "tests/fixtures/tls/localhost.pem",
                "tests/fixtures/tls/test-only.key",
            )?)),
        }
    }

    fn connect(self, addr: SocketAddr) -> io::Result<Reader> {
        let socket = TcpStream::connect_timeout(&addr, LIMIT)?;
        socket.set_read_timeout(Some(LIMIT))?;
        socket.set_write_timeout(Some(LIMIT))?;
        match self {
            Self::Tcp => Ok(Reader::Tcp(socket)),
            #[cfg(feature = "tls")]
            Self::Tls => {
                use rustls::pki_types::{CertificateDer, pem::PemObject};
                let mut roots = rustls::RootCertStore::empty();
                roots
                    .add(CertificateDer::from_pem_file("tests/fixtures/tls/ca.pem").unwrap())
                    .unwrap();
                let config = rustls::ClientConfig::builder_with_provider(
                    rustls::crypto::aws_lc_rs::default_provider().into(),
                )
                .with_protocol_versions(&[&rustls::version::TLS13])
                .unwrap()
                .with_root_certificates(roots)
                .with_no_client_auth();
                let conn =
                    rustls::ClientConnection::new(config.into(), "localhost".try_into().unwrap())
                        .map_err(io::Error::other)?;
                let mut stream = rustls::StreamOwned::new(conn, socket);
                stream.conn.complete_io(&mut stream.sock)?;
                Ok(Reader::Tls(Box::new(stream)))
            }
        }
    }
}

enum Reader {
    Tcp(TcpStream),
    #[cfg(feature = "tls")]
    Tls(Box<rustls::StreamOwned<rustls::ClientConnection, TcpStream>>),
}

impl Reader {
    fn read(&mut self) -> &mut dyn Read {
        match self {
            Self::Tcp(socket) => socket,
            #[cfg(feature = "tls")]
            Self::Tls(stream) => stream,
        }
    }

    fn check(
        mut self,
        expected: mpsc::Receiver<Arc<[u8]>>,
        window: usize,
        done: &mpsc::Sender<io::Result<Instant>>,
    ) -> io::Result<()> {
        let mut buffer = vec![0; 64 * 1024];
        for payload in expected {
            for block in payload.chunks(window) {
                for chunk in block.chunks(buffer.len()) {
                    let received = &mut buffer[..chunk.len()];
                    self.read().read_exact(received)?;
                    assert!(received == chunk, "broadcast payload mismatch");
                }
                if done.send(Ok(Instant::now())).is_err() {
                    return Ok(());
                }
            }
        }
        assert_eq!(self.read().read(&mut [0])?, 0, "unexpected trailing data");
        #[cfg(feature = "tls")]
        if let Self::Tls(mut stream) = self {
            stream.conn.send_close_notify();
            stream.flush()?;
        }
        Ok(())
    }
}

// Called after admission but before starting client reader threads.
fn resources(label: &str) {
    if let Ok(status) = std::fs::read_to_string("/proc/self/status") {
        let counters: Vec<_> = status
            .lines()
            .filter(|s| s.starts_with("VmRSS:") || s.starts_with("Threads:"))
            .collect();
        println!("{label:<30} {}", counters.join("  "));
    }
}

fn group(protocol: Protocol, count: usize, stall: bool, data: &Arc<[u8]>) -> io::Result<()> {
    let (input, mut send) = io::pipe()?;
    let (admit, ready) = mpsc::channel();
    // Early peers are idle while the remaining TLS handshakes run. Limit
    // shutdown separately from the per-client admission and read deadlines.
    let listener = Listener::bind(("127.0.0.1", 0))?.quit_after_eof(LIMIT);
    let server = protocol
        .server(listener.into_broadcast())?
        .on_connect(move |_, n| admit.send(n).unwrap())
        .on_disconnect(move |peer, reason, _| {
            assert!(
                matches!(reason, BroadcastEnd::Finished)
                    || (stall && matches!(reason, BroadcastEnd::SlowClient)),
                "{} x{count:02} {peer} disconnected unexpectedly: {reason:?}",
                protocol.label()
            );
        });
    let addr = server.local_addr()?;
    let server = thread::spawn(move || server.serve(input, io::sink()));
    let label = format!("{} x{count:02}", protocol.label());
    let mut clients = Vec::new();
    for n in 1..=count {
        clients.push(protocol.connect(addr)?);
        assert_eq!(ready.recv_timeout(LIMIT).unwrap(), n);
    }
    let stalled = stall.then(|| clients.pop().unwrap());
    let benchmark = measure::benchmarking();
    if benchmark && !stall {
        resources(&label);
    }
    // Under cargo test, keep each healthy reader below the 1 MiB queue limit
    // even if it is briefly descheduled. Benchmarks stream the full payload.
    let window = if benchmark { BULK } else { MIB / 2 };
    let healthy = clients.len();
    let mut total = 0;
    thread::scope(|scope| -> io::Result<()> {
        let (completed, done) = mpsc::channel();
        let mut readers = Vec::new();
        let mut work = Vec::new();
        for client in clients {
            let (job, expected) = mpsc::channel();
            work.push(job);
            let tx = completed.clone();
            readers.push(scope.spawn(move || {
                if let Err(err) = client.check(expected, window, &tx) {
                    let _ = tx.send(Err(err));
                }
            }));
        }
        drop(completed);
        let mut transfer = |bytes: &Arc<[u8]>| -> io::Result<Duration> {
            for job in &work {
                job.send(bytes.clone()).unwrap();
            }
            let start = Instant::now();
            let mut last = start;
            for block in bytes.chunks(window) {
                send.write_all(block)?;
                for _ in 0..healthy {
                    last = last.max(done.recv_timeout(LIMIT).expect("reader timed out")?);
                }
            }
            total += bytes.len() as u64;
            Ok(last - start)
        };
        if stall {
            let elapsed = transfer(data)?;
            if benchmark {
                println!(
                    "{label} one stalled, both healthy readers received 8 MiB each in {elapsed:.2?}"
                );
            }
        } else {
            for size in [64, 1200] {
                let payload = Arc::from(&data[..size]);
                let name = format!("{label} {size} B");
                latency(measure(&name, 10, 201, || transfer(&payload))?);
            }
            let name = format!("{label} 8 MiB per peer");
            throughput(
                measure(&name, 2, 11, || transfer(data))?,
                count * BULK / MIB,
            );
        }
        drop(send);
        drop(work);
        for reader in readers {
            reader.join().unwrap();
        }
        if let Some(result) = done.into_iter().next() {
            result?;
            panic!("unexpected extra read");
        }
        Ok(())
    })?;
    // Keep the intentionally stalled socket open until the server evicts it.
    let stats = server.join().unwrap()?;
    drop(stalled);
    assert_eq!(stats.connections, count as u64);
    assert_eq!(stats.active, 0);
    assert_eq!(stats.rejected, 0);
    assert_eq!(stats.received, 0);
    assert_eq!(stats.slow_clients, u64::from(stall), "{stats:?}");
    if stall {
        println!("{label} isolated slow reader ... ok");
    } else {
        assert_eq!(stats.sent, total * count as u64);
    }
    Ok(())
}

// Client writes do not wake the server's input channel. Measure the cost of
// noticing them separately from server-to-client delivery.
fn replies(count: usize, gap: Duration, samples: usize) -> io::Result<()> {
    let (mut read, output) = io::pipe()?;
    let (joined, ready) = mpsc::channel();
    let server = Listener::bind(("127.0.0.1", 0))?
        .timeout(LIMIT)
        .into_broadcast()
        .on_connect(move |_, _| joined.send(()).unwrap());
    let addr = server.local_addr()?;
    let worker = thread::spawn(move || server.receive(output));
    let mut clients = Vec::with_capacity(count);
    for _ in 0..count {
        let client = TcpStream::connect_timeout(&addr, LIMIT)?;
        client.set_write_timeout(Some(LIMIT))?;
        client.set_nodelay(true)?;
        ready
            .recv_timeout(LIMIT)
            .expect("client admission timed out");
        clients.push(client);
    }
    let mut peers = clients.iter().cycle();
    let mut sequence = 0_u64;
    let mut label = format!("TCP x{count:02} 64 B client to server");
    if !gap.is_zero() {
        label.push_str(&format!(" after {gap:?}"));
    }
    latency(measure(&label, 10, samples, || {
        let mut client = peers.next().unwrap();
        if !gap.is_zero() {
            thread::sleep(gap);
        }
        let mut payload = [0; 64];
        payload[..8].copy_from_slice(&sequence.to_le_bytes());
        let mut received = [0; 64];
        let start = Instant::now();
        client.write_all(&payload)?;
        read.read_exact(&mut received)?;
        let elapsed = start.elapsed();
        assert_eq!(received, payload);
        sequence += 1;
        Ok(elapsed)
    })?);
    drop(clients);
    let stats = worker.join().unwrap()?;
    assert_eq!(stats.connections, count as u64);
    assert_eq!(stats.received, sequence * 64);
    Ok(())
}

fn main() -> io::Result<()> {
    // Unique word offsets also catch reordered and repeated chunks.
    let payload: Arc<[u8]> = (0..(BULK / 4) as u32).flat_map(u32::to_le_bytes).collect();
    for protocol in [
        Protocol::Tcp,
        #[cfg(feature = "tls")]
        Protocol::Tls,
    ] {
        for count in [1, 2, 4, 8, 16, 32] {
            group(protocol, count, false, &payload)?;
        }
        // With three clients, the stalled third reader and the healthy
        // first reader share a plain TCP worker.
        group(protocol, 3, true, &payload)?;
    }
    replies(1, Duration::ZERO, 201)?;
    replies(32, Duration::from_millis(25), 65)
}
