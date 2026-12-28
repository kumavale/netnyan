#![cfg(feature = "tls")]

use std::io::{self, ErrorKind};
use std::net::{IpAddr, Ipv4Addr};
use std::thread;
use std::time::Duration;

use netnyan::{Client, Listener, tls};
use rustls::CertificateError;

const ROOT: &str = "tests/fixtures/tls/chain-root.pem";
const CHAIN: &str = "tests/fixtures/tls/chain.pem";
const KEY: &str = "tests/fixtures/tls/test-only.key";
const LIMIT: Duration = Duration::from_secs(5);

// Use a fresh config for each side. No system roots or state from a previous
// connection can make these tests pass.
fn connect(cert: &str, ca: &str, name: &str) -> io::Result<tls::Connection> {
    let identity = tls::ServerConfig::from_pem_files(cert, KEY)?;
    let trust = tls::ClientConfig::from_ca_file(ca)?;
    let listener = Listener::bind((Ipv4Addr::LOCALHOST, 0))?.timeout(LIMIT);
    let client = Client::new()
        .timeout(LIMIT)
        .connect(listener.local_addr()?)?;
    let peer = listener.accept()?;
    let server = thread::spawn(move || peer.into_tls_server(&identity));
    let client = client.into_tls_client(&trust, name);
    let server = server.join().unwrap();
    let client = client?;
    server?.close()?;
    Ok(client)
}

fn rejected(cert: &str, ca: &str, name: &str) -> CertificateError {
    let err = connect(cert, ca, name).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidData, "{err}");
    match err
        .get_ref()
        .and_then(|cause| cause.downcast_ref::<rustls::Error>())
    {
        Some(rustls::Error::InvalidCertificate(why)) => why.clone(),
        _ => panic!("expected a certificate verification error, got {err:?}"),
    }
}

#[test]
fn only_the_configured_ca_can_validate_the_chain() -> io::Result<()> {
    let connection = connect(CHAIN, ROOT, "localhost")?;
    assert_eq!(
        connection.peer_addr()?.ip(),
        IpAddr::V4(Ipv4Addr::LOCALHOST)
    );
    let stats = connection.receive(io::sink())?;
    assert!(!stats.timed_out);
    assert_eq!(
        rejected(CHAIN, "tests/fixtures/tls/ca.pem", "localhost"),
        CertificateError::UnknownIssuer
    );
    Ok(())
}

#[test]
fn dns_only_certificate_does_not_authorize_the_resolved_ip() {
    for name in ["127.0.0.1", "wrong.test"] {
        let why = rejected(CHAIN, ROOT, name);
        assert!(
            matches!(
                why,
                CertificateError::NotValidForName | CertificateError::NotValidForNameContext { .. }
            ),
            "{why:?}"
        );
    }
}

#[test]
fn rejects_expired_and_not_yet_valid_certificates_for_the_right_reason() {
    let expired = rejected("tests/fixtures/tls/expired.pem", ROOT, "localhost");
    assert!(
        matches!(
            expired,
            CertificateError::Expired | CertificateError::ExpiredContext { .. }
        ),
        "{expired:?}"
    );
    let future = rejected("tests/fixtures/tls/future.pem", ROOT, "localhost");
    assert!(
        matches!(
            future,
            CertificateError::NotValidYet | CertificateError::NotValidYetContext { .. }
        ),
        "{future:?}"
    );
}

#[test]
fn malformed_pem_cannot_configure_a_client_or_listener() {
    let bad = "tests/fixtures/tls/malformed.pem";
    assert!(tls::ClientConfig::from_ca_file(bad).is_err());
    assert!(tls::ServerConfig::from_pem_files(bad, KEY).is_err());
    assert!(tls::ServerConfig::from_pem_files(CHAIN, bad).is_err());
}
