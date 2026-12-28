//! Run with `cargo bench --frozen --bench loopback`.

use std::io;
use std::net::{Ipv4Addr, SocketAddr};
use std::thread;
use std::time::{Duration, Instant};

use netnyan::{Client, Listener, TransferStats, UdpEndpoint};

const LOCAL: (Ipv4Addr, u16) = (Ipv4Addr::LOCALHOST, 0);
const TIMEOUT: Duration = Duration::from_secs(5);
const MIB: usize = 1024 * 1024;
const TCP_BYTES: usize = 8 * MIB;
const TCP_SAMPLES: usize = 21;
const UDP_SAMPLES: usize = 2_001;

#[path = "support/measure.rs"]
mod measure;
use measure::{latency, measure, throughput};

fn tcp(duplex: bool) -> io::Result<()> {
    let listener = Listener::bind(LOCAL)?.timeout(TIMEOUT);
    let address = listener.local_addr()?;
    let client = Client::new().timeout(TIMEOUT).shutdown_on_eof(true);
    let upload = vec![0x55; TCP_BYTES];
    let download = vec![0xaa; if duplex { TCP_BYTES } else { 0 }];
    let mut at_server = Vec::with_capacity(upload.len());
    let mut at_client = Vec::with_capacity(download.len());

    let label = if duplex { "full duplex" } else { "one way" };
    let mib = (upload.len() + download.len()) / MIB;
    let name = format!("TCP {label} ({mib} MiB total)");
    let times = measure(&name, 2, TCP_SAMPLES, || {
        let sender = client.connect(address)?;
        let peer = listener.accept()?.finish_on_peer_eof(false);
        at_server.clear();
        at_client.clear();

        // Time both sides of an established connection through EOF.
        let start = Instant::now();
        let (local, remote) = thread::scope(|scope| {
            let worker = scope.spawn(|| {
                if duplex {
                    peer.transfer(download.as_slice(), &mut at_server)
                } else {
                    peer.receive(&mut at_server)
                }
            });
            let local = sender.transfer(upload.as_slice(), &mut at_client);
            (local, worker.join().expect("TCP peer panicked"))
        });
        let elapsed = start.elapsed();

        let expected = |sent: &[u8], received: &[u8]| TransferStats {
            sent: sent.len() as u64,
            received: received.len() as u64,
            timed_out: false,
        };
        assert_eq!(local?, expected(&upload, &download));
        assert_eq!(remote?, expected(&download, &upload));
        assert!(
            at_server == upload && at_client == download,
            "TCP payload mismatch"
        );
        Ok(elapsed)
    })?;

    throughput(times, mib);
    Ok(())
}

fn udp(
    size: usize,
    label: &str,
    receive: impl Fn(&UdpEndpoint, &mut Vec<u8>) -> io::Result<SocketAddr>,
) -> io::Result<()> {
    let server = UdpEndpoint::bind(LOCAL)?.timeout(TIMEOUT);
    let server_addr = server.local_addr()?;
    let client = UdpEndpoint::connect(server_addr)?.timeout(TIMEOUT);
    let client_addr = client.local_addr()?;
    let mut message = vec![0x55; size];
    let mut packet = Vec::new();
    let mut sequence = 0_u64;

    let name = format!("UDP {label} ({size} B)");
    let times = measure(&name, 100, UDP_SAMPLES, || {
        sequence += 1;
        message[..8].copy_from_slice(&sequence.to_le_bytes());

        // One outstanding datagram keeps the socket queues from filling up.
        let start = Instant::now();
        client.send(&message)?;
        let from = receive(&server, &mut packet)?;
        server.send_to(&packet, client_addr)?;
        let reply_from = receive(&client, &mut packet)?;
        let elapsed = start.elapsed();

        assert_eq!(from, client_addr);
        assert_eq!(reply_from, server_addr);
        assert_eq!(packet, message);
        Ok(elapsed)
    })?;

    latency(times);
    Ok(())
}

fn main() -> io::Result<()> {
    tcp(false)?;
    tcp(true)?;

    for size in [64, 1200] {
        udp(size, "recv_from", |endpoint, packet| {
            let (data, peer) = endpoint.recv_from()?;
            *packet = data;
            Ok(peer)
        })?;
        udp(size, "recv_from_into", UdpEndpoint::recv_from_into)?;
    }
    Ok(())
}
