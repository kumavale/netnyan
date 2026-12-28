use std::fs::File;
use std::io::{self, ErrorKind};
use std::path::Path;
use std::sync::Arc;

use rustls::crypto::CryptoProvider;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject};
use rustls::{ConfigBuilder, RootCertStore, WantsVerifier};
use rustls_platform_verifier::BuilderVerifierExt;

// Respect a provider selected by the application. Never change the process default.
fn provider() -> Arc<CryptoProvider> {
    CryptoProvider::get_default()
        .cloned()
        .unwrap_or_else(|| Arc::new(rustls::crypto::aws_lc_rs::default_provider()))
}

pub(super) fn invalid(err: impl std::fmt::Display) -> io::Error {
    io::Error::new(ErrorKind::InvalidInput, err.to_string())
}

fn certificates(file: &Path) -> io::Result<Vec<CertificateDer<'static>>> {
    let certs = CertificateDer::pem_reader_iter(File::open(file)?)
        .collect::<Result<Vec<_>, _>>()
        .map_err(invalid)?;
    if certs.is_empty() {
        return Err(invalid("expected a PEM certificate"));
    }
    Ok(certs)
}

fn protocol(name: &[u8]) -> io::Result<Vec<Vec<u8>>> {
    if !(1..=255).contains(&name.len()) {
        return Err(invalid("ALPN protocol must contain 1 to 255 bytes"));
    }
    Ok(vec![name.to_vec()])
}

/// Reusable client trust policy. Certificate and name verification are mandatory.
#[derive(Clone)]
#[must_use]
pub struct ClientConfig(pub(super) Arc<rustls::ClientConfig>);

impl ClientConfig {
    fn builder() -> io::Result<ConfigBuilder<rustls::ClientConfig, WantsVerifier>> {
        rustls::ClientConfig::builder_with_provider(provider())
            .with_safe_default_protocol_versions()
            .map_err(invalid)
    }

    /// Use the platform's certificate verifier or system CA bundle.
    pub fn system() -> io::Result<Self> {
        let config = Self::builder()?
            .with_platform_verifier()
            .map_err(invalid)?
            .with_no_client_auth();
        Ok(Self(Arc::new(config)))
    }

    /// Trust only the CA certificates in this PEM file, replacing system trust.
    pub fn from_ca_file(path: impl AsRef<Path>) -> io::Result<Self> {
        let mut roots = RootCertStore::empty();
        for cert in certificates(path.as_ref())? {
            roots.add(cert).map_err(invalid)?;
        }
        let config = Self::builder()?
            .with_root_certificates(roots)
            .with_no_client_auth();
        Ok(Self(Arc::new(config)))
    }

    /// Require the server to negotiate this one ALPN protocol.
    pub fn alpn(mut self, name: impl AsRef<[u8]>) -> io::Result<Self> {
        Arc::make_mut(&mut self.0).alpn_protocols = protocol(name.as_ref())?;
        Ok(self)
    }
}

/// A server certificate chain and private key shared across accepted connections.
/// Clients are not required to present a certificate.
#[derive(Clone)]
#[must_use]
pub struct ServerConfig(pub(super) Arc<rustls::ServerConfig>);

impl ServerConfig {
    /// Load a leaf-first PEM chain and a matching unencrypted PEM private key.
    pub fn from_pem_files(cert: impl AsRef<Path>, key: impl AsRef<Path>) -> io::Result<Self> {
        let certs = certificates(cert.as_ref())?;
        let key = PrivateKeyDer::from_pem_reader(File::open(key)?).map_err(invalid)?;
        let mut config = rustls::ServerConfig::builder_with_provider(provider())
            .with_safe_default_protocol_versions()
            .map_err(invalid)?
            .with_no_client_auth()
            .with_single_cert(certs, key)
            .map_err(invalid)?;
        // A connection check (-z) can close as soon as the handshake completes.
        // Unread post-handshake tickets can cause a TCP reset on close.
        config.send_tls13_tickets = 0;
        Ok(Self(Arc::new(config)))
    }

    /// Require the client to negotiate this one ALPN protocol.
    pub fn alpn(mut self, name: impl AsRef<[u8]>) -> io::Result<Self> {
        Arc::make_mut(&mut self.0).alpn_protocols = protocol(name.as_ref())?;
        Ok(self)
    }
}
