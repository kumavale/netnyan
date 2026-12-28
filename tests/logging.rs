#![cfg(feature = "log")]

use std::collections::BTreeMap;
use std::io;
use std::net::TcpStream;
use std::num::NonZeroUsize;
use std::sync::{Mutex, mpsc};
use std::thread;
use std::time::Duration;

use log::{Level, LevelFilter, Log, Metadata, Record, kv};
use netnyan::{Client, Listener, UdpEndpoint};

const TIMEOUT: Duration = Duration::from_secs(5);
const PAYLOAD: &str = "private application data";
const ALPN: &str = "private-protocol";
const WRONG_HOST: &str = "private-host.invalid";

#[derive(Debug)]
struct Entry {
    level: Level,
    message: String,
    fields: BTreeMap<String, String>,
}

impl<'a> kv::VisitSource<'a> for Entry {
    fn visit_pair(&mut self, key: kv::Key<'a>, value: kv::Value<'a>) -> Result<(), kv::Error> {
        self.fields.insert(key.to_string(), value.to_string());
        Ok(())
    }
}

struct Capture(Mutex<Vec<Entry>>);

impl Log for Capture {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        metadata.target().starts_with("netnyan::")
    }

    fn log(&self, record: &Record<'_>) {
        if self.enabled(record.metadata()) {
            let mut entry = Entry {
                level: record.level(),
                message: record.args().to_string(),
                fields: BTreeMap::new(),
            };
            record.key_values().visit(&mut entry).unwrap();
            self.0.lock().unwrap().push(entry);
        }
    }

    fn flush(&self) {}
}

fn broadcast() -> io::Result<()> {
    let (joined, ready) = mpsc::channel();
    let (rejected, full) = mpsc::channel();
    let server = Listener::bind("127.0.0.1:0")?
        .timeout(TIMEOUT)
        .into_broadcast()
        .max_clients(1)
        .on_connect(move |_, _| joined.send(()).unwrap())
        .on_reject(move |_, _| rejected.send(()).unwrap());
    let addr = server.local_addr()?;
    let worker = thread::spawn(move || server.receive(io::sink()));
    let first = TcpStream::connect(addr)?;
    ready.recv_timeout(TIMEOUT).unwrap();
    let second = TcpStream::connect(addr)?;
    full.recv_timeout(TIMEOUT).unwrap();
    drop((first, second));
    worker.join().unwrap()?;
    Ok(())
}

#[cfg(feature = "tls")]
fn tls_transfer() -> io::Result<()> {
    use netnyan::tls::{ClientConfig, ServerConfig};

    let server = ServerConfig::from_pem_files(
        "tests/fixtures/tls/localhost.pem",
        "tests/fixtures/tls/test-only.key",
    )?
    .alpn(ALPN)?;
    let client = ClientConfig::from_ca_file("tests/fixtures/tls/ca.pem")?.alpn(ALPN)?;
    let listener = Listener::bind("127.0.0.1:0")?.timeout(TIMEOUT);
    let addr = listener.local_addr()?;
    let worker = thread::spawn(move || {
        // The first client rejects the certificate due to a name mismatch.
        let _ = listener.accept()?.into_tls_server(&server);
        listener
            .accept()?
            .into_tls_server(&server)?
            .receive(io::sink())
    });
    let tcp = Client::new().timeout(TIMEOUT).shutdown_on_eof(true);
    assert!(
        tcp.connect(addr)?
            .into_tls_client(&client, WRONG_HOST)
            .is_err()
    );
    tcp.connect(addr)?
        .into_tls_client(&client, "localhost")?
        .transfer(PAYLOAD.as_bytes(), io::sink())?;
    worker.join().unwrap()?;
    Ok(())
}

// The application owns the process-wide logger, so exercise all transports together.
#[test]
fn structured_diagnostics_exclude_application_data() -> io::Result<()> {
    static LOG: Capture = Capture(Mutex::new(Vec::new()));
    log::set_logger(&LOG).unwrap();
    log::set_max_level(LevelFilter::Trace);

    let listener = Listener::bind("127.0.0.1:0")?.timeout(TIMEOUT);
    let addr = listener.local_addr()?;
    let client = Client::new()
        .timeout(TIMEOUT)
        .shutdown_on_eof(true)
        .connect(addr)?;
    let server = listener.accept()?;
    let worker = thread::spawn(move || server.receive(io::sink()));
    client.transfer(PAYLOAD.as_bytes(), io::sink())?;
    worker.join().unwrap()?;

    let mut receiver = UdpEndpoint::bind("127.0.0.1:0")?
        .timeout(TIMEOUT)
        .recv_limit(NonZeroUsize::new(1));
    let sender = UdpEndpoint::connect(receiver.local_addr()?)?.timeout(TIMEOUT);
    sender.send(PAYLOAD.as_bytes())?;
    receiver.recv_from()?;
    sender.send(PAYLOAD.as_bytes())?;
    receiver.receive(io::sink())?;

    broadcast()?;
    #[cfg(feature = "tls")]
    tls_transfer()?;

    let entries = LOG.0.lock().unwrap();
    let dump = format!("{entries:?}");
    for private in [
        PAYLOAD,
        ALPN,
        WRONG_HOST,
        "localhost",
        "PRIVATE KEY",
        "CERTIFICATE",
    ] {
        assert!(!dump.contains(private));
    }
    assert!(!dump.contains(&format!("{:?}", PAYLOAD.as_bytes())));
    let fields = |level, message: &str| {
        &entries
            .iter()
            .find(|e| e.level == level && e.message == message)
            .unwrap_or_else(|| panic!("missing {message} in {entries:?}"))
            .fields
    };
    assert_eq!(
        fields(Level::Info, "TCP connected")["peer"],
        addr.to_string()
    );
    assert_eq!(
        fields(Level::Trace, "UDP datagram received")["size"],
        PAYLOAD.len().to_string()
    );
    let joined = fields(Level::Info, "Broadcast peer joined");
    let left = fields(Level::Info, "Broadcast peer left");
    assert_eq!(joined["peer_id"], left["peer_id"]);
    assert_eq!(left["active"], "0");
    let rejected = fields(Level::Warn, "Broadcast peer rejected");
    assert_eq!(rejected["active"], "1");
    assert_eq!(rejected["at_capacity"], "true");
    for (transport, reason) in [
        ("tcp", "PeerEof"),
        ("udp", "ReceiveLimit"),
        #[cfg(feature = "tls")]
        ("tls", "PeerEof"),
    ] {
        assert!(entries.iter().any(|e| e.level == Level::Debug
            && e.message == "Transfer finished"
            && e.fields["transport"] == transport
            && e.fields["received"] == PAYLOAD.len().to_string()
            && e.fields["reason"] == reason));
    }
    #[cfg(feature = "tls")]
    {
        let failed = fields(Level::Debug, "TLS handshake failed");
        assert_eq!(failed.len(), 1);
        assert!(failed.contains_key("kind"));
        let handshake = fields(Level::Debug, "TLS handshake completed");
        assert!(!handshake["version"].is_empty());
        assert!(!handshake["cipher_suite"].is_empty());
        assert!(handshake["duration_us"].parse::<u128>().is_ok());
    }
    Ok(())
}
