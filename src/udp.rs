use std::io::{self, ErrorKind, Read, Write};
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, ToSocketAddrs, UdpSocket};
use std::num::NonZeroUsize;
use std::time::Duration;

use crate::TransferOptions;
use crate::relay::{Input, TransferStats, Transport};
use crate::trace::{Direction, Observer, TraceEvent, TransferEnd};

pub(crate) const PACKET_BUFFER: usize = u16::MAX as usize;

/// A UDP socket that can exchange individual datagrams or relay a byte stream.
///
/// [`connect`](Self::connect) selects a destination locally. Sending a datagram
/// does not confirm delivery to the remote application. A bound endpoint
/// can receive from any sender until [`select_peer`](Self::select_peer) is called.
///
/// ```
/// use netnyan::UdpEndpoint;
/// use std::time::Duration;
///
/// # fn main() -> std::io::Result<()> {
/// let timeout = Duration::from_secs(5);
/// let mut server = UdpEndpoint::bind(("127.0.0.1", 0))?.timeout(timeout);
/// let client = UdpEndpoint::connect(server.local_addr()?)?.timeout(timeout);
/// client.send(b"ping")?;
/// let peer = server.select_peer()?;
/// let (packet, from) = server.recv_from()?;
/// assert_eq!(from, peer);
/// assert_eq!(packet, b"ping");
/// server.send(b"pong")?;
/// assert_eq!(client.recv_from()?.0, b"pong");
/// # Ok(())
/// # }
/// ```
#[derive(Debug)]
#[must_use]
pub struct UdpEndpoint {
    pub(crate) socket: UdpSocket,
    pub(crate) observer: Observer,
    pub(crate) options: TransferOptions,
    pub(crate) recv_limit: Option<NonZeroUsize>,
    peer: Option<SocketAddr>,
}

impl UdpEndpoint {
    /// Bind to a local address. Port zero selects an available port.
    pub fn bind(address: impl ToSocketAddrs) -> io::Result<Self> {
        let socket = UdpSocket::bind(address)?;
        #[cfg(feature = "log")]
        if log::log_enabled!(log::Level::Debug)
            && let Ok(local) = socket.local_addr()
        {
            log::debug!(local:%; "UDP bound");
        }
        Ok(Self {
            socket,
            observer: Observer::default(),
            peer: None,
            options: TransferOptions::default(),
            recv_limit: None,
        })
    }

    /// Choose a peer and bind an ephemeral local port in the same address family.
    /// This sends no packets and performs no handshake.
    pub fn connect(address: impl ToSocketAddrs) -> io::Result<Self> {
        let mut error = io::Error::new(ErrorKind::AddrNotAvailable, "no matching address");
        for peer in address.to_socket_addrs()? {
            let local = match peer {
                SocketAddr::V4(_) => SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)),
                SocketAddr::V6(_) => SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0)),
            };
            match Self::bind(local).and_then(|mut endpoint| {
                endpoint.socket.connect(peer)?;
                let peer = endpoint.socket.peer_addr()?;
                endpoint.peer = Some(peer);
                #[cfg(feature = "log")]
                log::info!(peer:%; "UDP peer selected");
                Ok(endpoint)
            }) {
                Ok(endpoint) => return Ok(endpoint),
                Err(err) => error = err,
            }
        }
        Err(error)
    }

    /// Replace the shared settings, preserving the selected peer, trace
    /// callback and datagram limit.
    pub fn with_options(mut self, options: TransferOptions) -> Self {
        self.options = options;
        self
    }

    /// Observe individual datagrams, including those in stream transfers.
    /// The callback may run concurrently for sends and receives. Peeking at
    /// the first sender with [Self::select_peer] does not trigger it.
    pub fn trace(mut self, callback: impl Fn(TraceEvent<'_>) + Send + Sync + 'static) -> Self {
        self.observer.trace = Some(Box::new(callback));
        self
    }

    /// Report why each successful transfer ended, once on the calling thread.
    /// Individual datagram operations do not trigger this callback.
    pub fn on_finish(mut self, callback: impl Fn(TransferEnd) + Send + Sync + 'static) -> Self {
        self.observer.on_finish = Some(Box::new(callback));
        self
    }

    /// Limit inactivity during transfers and waits for individual sends,
    /// receives and peer selection. Pass `None` for no timeout (the default).
    /// Zero is rejected before performing I/O.
    pub fn timeout(mut self, timeout: impl Into<Option<Duration>>) -> Self {
        self.options = self.options.timeout(timeout);
        self
    }

    /// Limit the time spent receiving after input EOF, even if replies keep arriving.
    /// A zero duration ends the transfer immediately after sending the input.
    pub fn quit_after_eof(mut self, delay: impl Into<Option<Duration>>) -> Self {
        self.options = self.options.quit_after_eof(delay);
        self
    }

    /// Convert outgoing LF to CRLF during stream transfers, preserving existing CRLF.
    /// Individual datagrams sent with [Self::send] or [Self::send_to] are unchanged.
    pub fn crlf(mut self, enabled: bool) -> Self {
        self.options = self.options.crlf(enabled);
        self
    }

    /// End each transfer after this many received datagrams, including empty ones.
    pub fn recv_limit(mut self, limit: impl Into<Option<NonZeroUsize>>) -> Self {
        self.recv_limit = limit.into();
        self
    }

    /// Return the bound address, including the port selected by the OS.
    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.socket.local_addr()
    }

    /// Return the selected peer, if any.
    pub fn peer_addr(&self) -> Option<SocketAddr> {
        self.peer
    }

    /// Wait for the first sender and select it as the sole peer. The first
    /// datagram remains available to the next receive or transfer.
    pub fn select_peer(&mut self) -> io::Result<SocketAddr> {
        if let Some(peer) = self.peer {
            return Ok(peer);
        }
        self.prepare_read()?;
        let mut buffer = vec![0; PACKET_BUFFER];
        let (_, peer) = self.socket.peek_from(&mut buffer)?;
        self.socket.connect(peer)?;
        self.peer = Some(peer);
        #[cfg(feature = "log")]
        log::info!(peer:%; "UDP peer selected");
        Ok(peer)
    }

    /// Send one datagram, which may be empty, to the selected peer.
    pub fn send(&self, bytes: &[u8]) -> io::Result<()> {
        self.send_to(bytes, self.require_peer()?)
    }

    /// Reply to a specific address returned by [Self::recv_from]. When a peer is
    /// selected, only that peer is a valid destination.
    pub fn send_to(&self, bytes: &[u8], destination: SocketAddr) -> io::Result<()> {
        self.options.validate()?;
        self.socket.set_write_timeout(self.options.timeout)?;
        self.send_packet(bytes, destination)?;
        #[cfg(feature = "log")]
        log::trace!(peer:% = destination, size = bytes.len(); "UDP datagram sent");
        Ok(())
    }

    // The relay sets the socket timeout once for the entire transfer.
    pub(crate) fn send_chunk(&self, bytes: &[u8]) -> io::Result<()> {
        self.send_packet(bytes, self.require_peer()?)
    }

    fn send_packet(&self, bytes: &[u8], destination: SocketAddr) -> io::Result<()> {
        let sent = match self.peer {
            Some(peer) if peer == destination => self.socket.send(bytes)?,
            Some(_) => {
                return Err(io::Error::new(
                    ErrorKind::InvalidInput,
                    "different UDP peer selected",
                ));
            }
            None => self.socket.send_to(bytes, destination)?,
        };
        if sent != bytes.len() {
            return Err(io::Error::new(ErrorKind::WriteZero, "incomplete datagram"));
        }
        self.observer
            .emit(Direction::Send, bytes, Some(destination));
        Ok(())
    }

    /// Receive one entire datagram and its source address, preserving boundaries.
    /// Use [`Self::recv_from_into`] to reuse an allocation across calls.
    pub fn recv_from(&self) -> io::Result<(Vec<u8>, SocketAddr)> {
        let mut packet = Vec::new();
        let from = self.recv_from_into(&mut packet)?;
        packet.shrink_to_fit();
        Ok((packet, from))
    }

    /// Replace `packet` with one complete datagram and return its sender.
    ///
    /// The vector grows as needed and keeps its allocation for the next call.
    /// On error it is empty. An empty datagram still returns a sender.
    ///
    /// ```
    /// use netnyan::UdpEndpoint;
    /// use std::time::Duration;
    ///
    /// # fn main() -> std::io::Result<()> {
    /// let receiver = UdpEndpoint::bind(("127.0.0.1", 0))?.timeout(Duration::from_secs(3));
    /// let sender = UdpEndpoint::connect(receiver.local_addr()?)?;
    /// let mut packet = Vec::new();
    /// for data in [b"hello".as_slice(), b""] {
    ///     sender.send(data)?;
    ///     let from = receiver.recv_from_into(&mut packet)?;
    ///     assert_eq!(from, sender.local_addr()?);
    ///     assert_eq!(packet, data);
    /// }
    /// # Ok(())
    /// # }
    /// ```
    pub fn recv_from_into(&self, packet: &mut Vec<u8>) -> io::Result<SocketAddr> {
        packet.clear();
        self.prepare_read()?;
        packet.resize(PACKET_BUFFER, 0);
        let (n, from) = self.read_packet(packet).inspect_err(|_| packet.clear())?;
        packet.truncate(n);
        self.observer.emit(Direction::Receive, packet, Some(from));
        #[cfg(feature = "log")]
        log::trace!(peer:% = from, size = n; "UDP datagram received");
        Ok(from)
    }

    fn prepare_read(&self) -> io::Result<()> {
        self.options.validate()?;
        self.socket.set_read_timeout(self.options.timeout)
    }

    /// Receive datagrams from all eligible senders, writing their payloads in
    /// arrival order. Input EOF policies apply immediately. Use [Self::recv_from]
    /// to retain message boundaries.
    pub fn receive(&mut self, output: impl Write + Send) -> io::Result<TransferStats> {
        Transport::Udp(self).transfer_from(&mut Input::empty(), output)
    }

    /// Relay bytes to and from a selected peer. Each nonempty read is sent in
    /// datagrams of at most 1,200 bytes. Use [Self::send] for exact packet
    /// boundaries. Input EOF leaves the receive side active by default. Configure
    /// [Self::quit_after_eof], a receive limit or a timeout to end the transfer.
    /// As with TCP, a blocking reader must return before the scoped worker
    /// can finish.
    pub fn transfer(
        &mut self,
        input: impl Read + Send,
        output: impl Write + Send,
    ) -> io::Result<TransferStats> {
        self.require_peer()?;
        Transport::Udp(self).transfer(input, output)
    }

    /// Relay bytes using an existing input source, such as [Input::background].
    pub fn transfer_from(
        &mut self,
        input: &mut Input,
        output: impl Write + Send,
    ) -> io::Result<TransferStats> {
        self.require_peer()?;
        Transport::Udp(self).transfer_from(input, output)
    }

    /// Relay one session with an owned input such as standard input.
    ///
    /// The background reader sends each chunk directly to the selected peer.
    /// A receive limit or timeout can end the session while the reader is
    /// blocked. That read can still consume input when it returns, but it
    /// cannot send any more data. Use [Self::transfer_from] to keep the input
    /// available for a later session.
    ///
    /// A panic on the input thread, including in a send trace callback, is
    /// reported as [`ErrorKind::Other`].
    pub fn transfer_background(
        self,
        input: impl Read + Send + 'static,
        output: impl Write + Send,
    ) -> io::Result<TransferStats> {
        self.require_peer()?;
        crate::relay::udp_background(self, input, output)
    }

    fn require_peer(&self) -> io::Result<SocketAddr> {
        self.peer
            .ok_or_else(|| io::Error::new(ErrorKind::NotConnected, "no UDP peer selected"))
    }

    pub(crate) fn read_packet(&self, buf: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
        loop {
            let (size, source) = self.socket.recv_from(buf)?;
            // Other senders' datagrams may already be queued at connect().
            if self.peer.is_none_or(|peer| peer == source) {
                return Ok((size, source));
            }
        }
    }
}
