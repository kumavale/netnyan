use std::fmt;
use std::net::SocketAddr;

/// The direction of data relative to the local socket.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    /// Data written to the socket.
    Send,
    /// Data read from the socket.
    Receive,
}

/// One TCP transfer chunk or one complete UDP datagram.
///
/// Install a callback with [Connection::trace](crate::Connection::trace) or
/// [UdpEndpoint::trace](crate::UdpEndpoint::trace). The slice borrows the
/// transfer buffer and can contain sensitive data. Copy it to retain it.
#[derive(Debug, Clone, Copy)]
pub struct TraceEvent<'a> {
    /// Whether this data was sent or received.
    pub direction: Direction,
    /// Application bytes, after any outgoing CRLF conversion.
    pub bytes: &'a [u8],
    /// UDP destination or sender, including for empty datagrams. None for TCP.
    pub udp_peer: Option<SocketAddr>,
}

type Callback = dyn Fn(TraceEvent<'_>) + Send + Sync;

/// Why a transfer completed successfully. I/O failures are returned as errors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum TransferEnd {
    /// The TCP peer finished writing and the local EOF policy allowed the transfer to end.
    PeerEof,
    /// The UDP endpoint received the configured number of datagrams.
    ReceiveLimit,
    /// The transfer was idle for the configured timeout.
    IdleTimeout,
    /// The configured delay after input EOF elapsed, including a delay of zero.
    EofDeadline,
}

pub(crate) type FinishCallback = dyn Fn(TransferEnd) + Send + Sync;

#[derive(Default)]
pub(crate) struct Observer {
    pub trace: Option<Box<Callback>>,
    pub on_finish: Option<Box<FinishCallback>>,
}

impl Observer {
    pub fn emit(&self, direction: Direction, bytes: &[u8], udp_peer: Option<SocketAddr>) {
        if let Some(callback) = &self.trace {
            callback(TraceEvent {
                direction,
                bytes,
                udp_peer,
            });
        }
    }
}

impl fmt::Debug for Observer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Observer")
            .field("trace", &self.trace.is_some())
            .field("on_finish", &self.on_finish.is_some())
            .finish()
    }
}
