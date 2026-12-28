use std::io::{self, ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::time::Duration;

use crate::TransferOptions;
use crate::relay::{Input, TransferStats, Transport};
use crate::trace::{Observer, TraceEvent, TransferEnd};

/// Address families to consider when resolving a host.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum AddressFamily {
    /// Keep all addresses in the order returned by the resolver.
    #[default]
    Any,
    /// Use only IPv4 addresses.
    V4,
    /// Use only IPv6 addresses.
    V6,
}

impl AddressFamily {
    /// Resolve addresses for [Client::connect] or [Listener::bind].
    /// Pass a numeric IP address to skip hostname resolution.
    pub fn resolve(self, address: impl ToSocketAddrs) -> io::Result<Vec<SocketAddr>> {
        let addresses: Vec<_> = address
            .to_socket_addrs()?
            .filter(|addr| match self {
                Self::Any => true,
                Self::V4 => addr.is_ipv4(),
                Self::V6 => addr.is_ipv6(),
            })
            .collect();
        if addresses.is_empty() {
            return Err(io::Error::new(
                ErrorKind::AddrNotAvailable,
                "no matching address",
            ));
        }
        Ok(addresses)
    }
}

/// Reusable settings for outgoing TCP connections.
///
/// By default there is no timeout, and input EOF leaves the socket open.
#[derive(Debug, Default, Clone, Copy)]
#[must_use]
pub struct Client {
    options: TransferOptions,
    shutdown_on_eof: bool,
}

impl Client {
    /// Create a client with the default settings.
    pub fn new() -> Self {
        Self::default()
    }

    /// Replace the shared settings. The TCP half-close setting is preserved.
    pub fn with_options(mut self, options: TransferOptions) -> Self {
        self.options = options;
        self
    }

    /// Limit each connection attempt and subsequent inactivity to this duration.
    /// Address resolution is excluded. Zero is rejected when connecting.
    pub fn timeout(mut self, timeout: impl Into<Option<Duration>>) -> Self {
        self.options = self.options.timeout(timeout);
        self
    }

    /// Send a TCP FIN after the input reaches EOF, then keep reading the response.
    pub fn shutdown_on_eof(mut self, enabled: bool) -> Self {
        self.shutdown_on_eof = enabled;
        self
    }

    /// Send a FIN at input EOF and wait at most this long for the reply.
    /// A zero duration ends the transfer immediately after sending the input.
    pub fn quit_after_eof(mut self, delay: impl Into<Option<Duration>>) -> Self {
        self.options = self.options.quit_after_eof(delay);
        self
    }

    /// Convert outgoing LF to CRLF, preserving existing CRLF pairs.
    pub fn crlf(mut self, enabled: bool) -> Self {
        self.options = self.options.crlf(enabled);
        self
    }

    /// Connect without transferring application data. Try resolved addresses in order.
    pub fn connect(&self, address: impl ToSocketAddrs) -> io::Result<Connection> {
        self.options.validate()?;
        let result = match self.options.timeout {
            Some(timeout) => connect_timeout(address, timeout),
            None => TcpStream::connect(address),
        };
        #[cfg(feature = "log")]
        match &result {
            Ok(stream) if log::log_enabled!(log::Level::Info) => {
                if let Ok(peer) = stream.peer_addr() {
                    log::info!(peer:%; "TCP connected");
                }
            }
            Err(err) => log::debug!(kind:? = err.kind(); "TCP connect failed"),
            _ => {}
        }
        Ok(Connection {
            stream: result?,
            options: self.options,
            shutdown_on_eof: self.shutdown_on_eof,
            finish_on_peer_eof: false,
            observer: Observer::default(),
        })
    }

    /// Connect and [transfer](Connection::transfer) in one call.
    pub fn transfer(
        &self,
        address: impl ToSocketAddrs,
        input: impl Read + Send,
        output: impl Write + Send,
    ) -> io::Result<TransferStats> {
        self.connect(address)?.transfer(input, output)
    }
}

fn connect_timeout(address: impl ToSocketAddrs, timeout: Duration) -> io::Result<TcpStream> {
    let mut error = io::Error::new(ErrorKind::AddrNotAvailable, "no matching address");
    for addr in address.to_socket_addrs()? {
        match TcpStream::connect_timeout(&addr, timeout) {
            Ok(stream) => return Ok(stream),
            Err(err) => error = err,
        }
    }
    Err(error)
}

/// A TCP listener. Each call to [accept](Self::accept) returns one connection.
/// By default, a peer finishing its output ends an accepted connection's transfer.
#[derive(Debug)]
#[must_use]
pub struct Listener {
    pub(crate) socket: TcpListener,
    pub(crate) options: TransferOptions,
    shutdown_on_eof: bool,
}

impl Listener {
    /// Listen on the given address. A port of zero asks the OS to select a port.
    pub fn bind(address: impl ToSocketAddrs) -> io::Result<Self> {
        let socket = TcpListener::bind(address)?;
        #[cfg(feature = "log")]
        if log::log_enabled!(log::Level::Info)
            && let Ok(local) = socket.local_addr()
        {
            log::info!(local:%; "TCP listening");
        }
        Ok(Self {
            socket,
            options: TransferOptions::default(),
            shutdown_on_eof: false,
        })
    }

    /// Replace the shared settings for future connections, preserving
    /// [`shutdown_on_eof`](Self::shutdown_on_eof).
    pub fn with_options(mut self, options: TransferOptions) -> Self {
        self.options = options;
        self
    }

    /// Limit inactivity on accepted connections. Waiting to accept has no timeout.
    /// A zero duration is rejected before waiting for a peer.
    pub fn timeout(mut self, timeout: impl Into<Option<Duration>>) -> Self {
        self.options = self.options.timeout(timeout);
        self
    }

    /// Send a TCP FIN at input EOF while continuing to receive from the peer.
    pub fn shutdown_on_eof(mut self, enabled: bool) -> Self {
        self.shutdown_on_eof = enabled;
        self
    }

    /// Send a FIN at input EOF and limit the time spent receiving on each connection.
    /// A zero duration ends the transfer immediately after sending the input.
    pub fn quit_after_eof(mut self, delay: impl Into<Option<Duration>>) -> Self {
        self.options = self.options.quit_after_eof(delay);
        self
    }

    /// Convert outgoing LF to CRLF, preserving existing CRLF pairs.
    pub fn crlf(mut self, enabled: bool) -> Self {
        self.options = self.options.crlf(enabled);
        self
    }

    /// Return the bound address, including the port selected by the OS.
    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.socket.local_addr()
    }

    /// Wait for one incoming connection. The connection can outlive the listener.
    pub fn accept(&self) -> io::Result<Connection> {
        let (connection, _peer) = self.accept_with_addr()?;
        #[cfg(feature = "log")]
        log::info!(peer:% = _peer; "TCP accepted");
        Ok(connection)
    }

    pub(crate) fn accept_with_addr(&self) -> io::Result<(Connection, SocketAddr)> {
        self.options.validate()?;
        let (stream, addr) = self.socket.accept()?;
        Ok((
            Connection {
                stream,
                options: self.options,
                shutdown_on_eof: self.shutdown_on_eof,
                finish_on_peer_eof: true,
                observer: Observer::default(),
            },
            addr,
        ))
    }
}

/// An established TCP connection, ready for a single full-duplex transfer.
#[derive(Debug)]
#[must_use]
pub struct Connection {
    pub(crate) stream: TcpStream,
    pub(crate) options: TransferOptions,
    pub(crate) shutdown_on_eof: bool,
    pub(crate) finish_on_peer_eof: bool,
    pub(crate) observer: Observer,
}

impl Connection {
    /// Replace the shared settings for this transfer only. The TCP EOF
    /// policies inherited from the client or listener are preserved.
    pub fn with_options(mut self, options: TransferOptions) -> Self {
        self.options = options;
        self
    }

    /// Choose whether a peer closing its write half ends the transfer.
    /// Defaults to true for accepted connections and false for outgoing ones.
    /// Set this to false to finish sending a response after a request ends.
    pub fn finish_on_peer_eof(mut self, enabled: bool) -> Self {
        self.finish_on_peer_eof = enabled;
        self
    }

    /// Observe transferred bytes. Reads and writes may call the callback
    /// concurrently. Keep it short to avoid delaying the transfer.
    pub fn trace(mut self, callback: impl Fn(TraceEvent<'_>) + Send + Sync + 'static) -> Self {
        self.observer.trace = Some(Box::new(callback));
        self
    }

    /// Report why the transfer ended, once on the calling thread on success.
    /// This callback is independent of [Self::trace].
    pub fn on_finish(mut self, callback: impl Fn(TransferEnd) + Send + Sync + 'static) -> Self {
        self.observer.on_finish = Some(Box::new(callback));
        self
    }

    /// Return the local address, including the port assigned by the OS.
    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.stream.local_addr()
    }

    /// Return the address of the connected peer.
    pub fn peer_addr(&self) -> io::Result<SocketAddr> {
        self.stream.peer_addr()
    }

    /// Receive the peer's bytes without starting an input reader. Input EOF
    /// policies, including [`TransferOptions::quit_after_eof`], apply immediately.
    pub fn receive(self, output: impl Write + Send) -> io::Result<TransferStats> {
        self.transfer_from(&mut Input::empty(), output)
    }

    /// Stream from input to the peer and from the peer to output concurrently.
    ///
    /// Both arguments can borrow local data. All workers finish before this call
    /// returns. Socket timeouts cannot interrupt a caller's blocked read or write.
    /// For input that may block indefinitely, use [Input::background] with
    /// [Self::transfer_from].
    pub fn transfer(
        self,
        input: impl Read + Send,
        output: impl Write + Send,
    ) -> io::Result<TransferStats> {
        Transport::Tcp(&self).transfer(input, output)
    }

    /// Reuse a background reader across successive connections. For a
    /// receive-only transfer, use [`Self::receive`].
    ///
    /// See [`Self::finish_on_peer_eof`] for how peer EOF affects the transfer.
    pub fn transfer_from(
        self,
        input: &mut Input,
        output: impl Write + Send,
    ) -> io::Result<TransferStats> {
        Transport::Tcp(&self).transfer_from(input, output)
    }
}
