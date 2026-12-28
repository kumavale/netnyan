use std::io::{self, Write};

use netnyan::{Connection, tls};

use crate::cli::{Tls, Verbosity};

pub enum Settings<'a> {
    Client(tls::ClientConfig, &'a str),
    Server(tls::ServerConfig),
}

impl<'a> Settings<'a> {
    // Load the trust store or server identity once, before connecting or binding.
    pub fn load(options: &'a Tls) -> io::Result<Self> {
        match options {
            Tls::Client { name, ca, alpn } => {
                let mut config = match ca {
                    Some(path) => tls::ClientConfig::from_ca_file(path)?,
                    None => tls::ClientConfig::system()?,
                };
                if let Some(protocol) = alpn {
                    config = config.alpn(protocol)?;
                }
                Ok(Self::Client(config, name))
            }
            Tls::Server { cert, key, alpn } => {
                let mut config = tls::ServerConfig::from_pem_files(cert, key)?;
                if let Some(protocol) = alpn {
                    config = config.alpn(protocol)?;
                }
                Ok(Self::Server(config))
            }
        }
    }

    pub fn handshake(&self, tcp: Connection, verbosity: Verbosity) -> io::Result<tls::Connection> {
        if verbosity == Verbosity::Debug {
            crate::debug("Starting TLS handshake");
        }
        let connection = match self {
            Self::Client(config, name) => tcp.into_tls_client(config, name),
            Self::Server(config) => tcp.into_tls_server(config),
        }
        .map_err(|e| io::Error::new(e.kind(), format!("TLS handshake failed: {e}")))?;
        report(
            connection.info(),
            verbosity,
            matches!(self, Self::Client(..)),
        );
        Ok(connection)
    }
}

pub fn report(info: &tls::ConnectionInfo, verbosity: Verbosity, client: bool) {
    if verbosity != Verbosity::Quiet {
        if verbosity == Verbosity::Debug {
            crate::debug(format_args!(
                "TLS handshake completed in {:.2?}",
                info.handshake_duration
            ));
        }
        let mut stderr = io::stderr().lock();
        let _ = writeln!(stderr, "TLS version: {}", info.version);
        let _ = writeln!(stderr, "Cipher suite: {}", info.cipher_suite);
        if let Some(protocol) = &info.alpn {
            let _ = writeln!(stderr, "ALPN: {}", protocol.escape_ascii());
        }
        if client {
            let _ = writeln!(stderr, "Certificate verification: OK");
        }
    }
}
