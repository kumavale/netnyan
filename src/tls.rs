//! Verified TLS 1.2 and 1.3 over TCP (feature `tls`).
//!
//! Upgrade a fresh TCP connection before starting any input reader. Both
//! upgrades perform the handshake immediately and consume the TCP connection,
//! including on failure. The timeout applies separately to the handshake
//! (10 seconds if unset) and transfer inactivity (unlimited if unset).
//!
//! ```no_run
//! use netnyan::{Client, tls};
//! use std::{io, time::Duration};
//!
//! # fn main() -> io::Result<()> {
//! let config = tls::ClientConfig::system()?.alpn("http/1.1")?;
//! let tcp = Client::new().timeout(Duration::from_secs(5)).connect("example.org:443")?;
//! let conn = tcp.into_tls_client(&config, "example.org")?;
//! eprintln!("{:?}", conn.info());
//! let request = b"GET / HTTP/1.1\r\nHost: example.org\r\nConnection: close\r\n\r\n";
//! conn.transfer(request.as_slice(), io::stdout())?;
//! # Ok(())
//! # }
//! ```
//!
//! ```no_run
//! use netnyan::{Listener, tls};
//! use std::io;
//!
//! # fn main() -> io::Result<()> {
//! let config = tls::ServerConfig::from_pem_files("server.pem", "server.key")?;
//! let listener = Listener::bind("127.0.0.1:8443")?;
//! let conn = listener.accept()?.into_tls_server(&config)?;
//! conn.receive(io::stdout())?;
//! # Ok(())
//! # }
//! ```
//!
//! Transfers count and trace application bytes. An unclean TCP EOF without
//! TLS `close_notify` is an error. TLS 1.2 peers must close both directions
//! on receipt of that alert. TLS 1.3 supports closing only the sending side.

mod config;
mod session;

use std::fmt;
use std::io::{self, Read, Write};
use std::net::SocketAddr;
use std::time::Duration;

use rustls::pki_types::ServerName;

use crate::trace::Observer;
use crate::{Input, TraceEvent, TransferEnd, TransferOptions, TransferStats};
pub use config::{ClientConfig, ServerConfig};
use session::Session;

/// Negotiated parameters available after a successful handshake.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ConnectionInfo {
    /// Negotiated TLS version, for example `TLSv1.3`.
    pub version: String,
    /// Negotiated cipher suite.
    pub cipher_suite: String,
    /// Negotiated application protocol bytes, if any.
    pub alpn: Option<Vec<u8>>,
    /// Time spent negotiating TLS, excluding TCP connect and DNS resolution.
    pub handshake_duration: Duration,
}

/// A negotiated TLS stream with the transfer policies of its TCP connection.
#[must_use]
pub struct Connection {
    session: Session,
    info: ConnectionInfo,
    options: TransferOptions,
    shutdown_on_eof: bool,
    finish_on_peer_eof: bool,
    observer: Observer,
}

impl fmt::Debug for Connection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("tls::Connection")
            .field("info", &self.info)
            .field("options", &self.options)
            .finish_non_exhaustive()
    }
}

impl crate::Connection {
    /// Negotiate TLS and verify the server against a DNS name or IP address.
    /// DNS names are also sent as SNI. An IP address must match an IP SAN.
    pub fn into_tls_client(self, config: &ClientConfig, name: &str) -> io::Result<Connection> {
        let name = ServerName::try_from(name.to_owned()).map_err(config::invalid)?;
        let tls = rustls::ClientConnection::new(config.0.clone(), name).map_err(config::invalid)?;
        Connection::negotiate(self, tls.into(), &config.0.alpn_protocols)
    }

    /// Negotiate TLS using the configured certificate chain and private key.
    pub fn into_tls_server(self, config: &ServerConfig) -> io::Result<Connection> {
        let tls = rustls::ServerConnection::new(config.0.clone()).map_err(config::invalid)?;
        Connection::negotiate(self, tls.into(), &config.0.alpn_protocols)
    }
}

impl Connection {
    fn negotiate(
        tcp: crate::Connection,
        tls: rustls::Connection,
        alpn: &[Vec<u8>],
    ) -> io::Result<Self> {
        tcp.options.validate()?;
        let handshake = Session::handshake(tcp.stream, tls, tcp.options.timeout, alpn);
        #[cfg(feature = "log")]
        match &handshake {
            Ok((_, info)) => log::debug!(
                version = info.version.as_str(), cipher_suite = info.cipher_suite.as_str(),
                duration_us = info.handshake_duration.as_micros();
                "TLS handshake completed"
            ),
            Err(err) => log::debug!(kind:? = err.kind(); "TLS handshake failed"),
        }
        let (session, info) = handshake?;
        Ok(Self {
            session,
            info,
            options: tcp.options,
            shutdown_on_eof: tcp.shutdown_on_eof,
            finish_on_peer_eof: tcp.finish_on_peer_eof,
            observer: tcp.observer,
        })
    }

    /// Return the negotiated parameters.
    pub fn info(&self) -> &ConnectionInfo {
        &self.info
    }

    /// Return the local socket address.
    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.session.socket.local_addr()
    }

    /// Return the remote socket address.
    pub fn peer_addr(&self) -> io::Result<SocketAddr> {
        self.session.socket.peer_addr()
    }

    /// Observe plaintext application data. This can include sensitive content.
    pub fn trace(mut self, callback: impl Fn(TraceEvent<'_>) + Send + Sync + 'static) -> Self {
        self.observer.trace = Some(Box::new(callback));
        self
    }

    /// Report the reason for successful transfer completion on the calling thread.
    pub fn on_finish(mut self, callback: impl Fn(TransferEnd) + Send + Sync + 'static) -> Self {
        self.observer.on_finish = Some(Box::new(callback));
        self
    }

    /// Send the TLS closure alert without transferring application data.
    pub fn close(mut self) -> io::Result<()> {
        self.session.close(self.options.timeout)
    }

    /// Receive without starting an input reader. Input EOF policies apply immediately.
    pub fn receive(self, output: impl Write) -> io::Result<TransferStats> {
        self.transfer_from(&mut Input::empty(), output)
    }

    /// Transfer in both directions. A borrowed input reader must return before
    /// this method can finish. For a terminal use [Self::transfer_from].
    pub fn transfer(
        self,
        reader: impl Read + Send,
        output: impl Write,
    ) -> io::Result<TransferStats> {
        Input::scoped(reader, |input| self.transfer_from(input, output))
    }

    /// Relay plaintext using a reusable input reader. The connection is closed
    /// after the transfer. Socket deadlines cannot interrupt blocked output.
    pub fn transfer_from(
        mut self,
        input: &mut Input,
        output: impl Write,
    ) -> io::Result<TransferStats> {
        let (stats, reason) = self.relay(input, output)?;
        #[cfg(feature = "log")]
        stats.log("tls", reason);
        if let Some(callback) = self.observer.on_finish {
            callback(reason);
        }
        Ok(stats)
    }
}
