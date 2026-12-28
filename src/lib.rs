//! Bidirectional TCP and UDP transfers using only the Rust standard library by default.
//! Enable the `tls` feature for verified TLS over TCP.
//!
//! Use [`Client`] and [`Listener`] for TCP streams, or [`UdpEndpoint`] for UDP
//! datagrams. You supply the input and output. The library never opens a
//! terminal or prints diagnostics.
//!
//! # TCP streams
//!
//! [`Client::connect`] and [`Listener::accept`] each return a [`Connection`].
//! Use [`Connection::transfer`] to send and receive concurrently, or
//! [`Connection::receive`] for a receive-only transfer. [`Client::transfer`]
//! combines connecting and transferring in one call.
//!
//! The two peers below exchange greetings. Both use the same idle timeout.
//!
//! ```
//! use netnyan::{Client, Listener, TransferOptions};
//! use std::{io, thread, time::Duration};
//!
//! # fn main() -> io::Result<()> {
//! let options = TransferOptions::new().timeout(Duration::from_secs(5));
//! let listener = Listener::bind(("127.0.0.1", 0))?.with_options(options);
//! let client = Client::new()
//!     .with_options(options)
//!     .shutdown_on_eof(true)
//!     .connect(listener.local_addr()?)?;
//! let server = listener.accept()?.finish_on_peer_eof(false);
//!
//! let worker = thread::spawn(move || -> io::Result<_> {
//!     let mut message = Vec::new();
//!     server.transfer(b"hello".as_slice(), &mut message)?;
//!     Ok(message)
//! });
//!
//! let mut reply = Vec::new();
//! let stats = client.transfer(b"hi".as_slice(), &mut reply)?;
//! assert_eq!(worker.join().unwrap()?, b"hi");
//! assert_eq!(reply, b"hello");
//! assert_eq!((stats.sent, stats.received), (2, 5));
//! # Ok(())
//! # }
//! ```
//!
//! Two settings control what happens when a stream ends.
//!
//! - **Local input ends.** The write half stays open by default. Set
//!   [`shutdown_on_eof(true)`](Client::shutdown_on_eof) to signal EOF to the
//!   peer while you continue reading its reply.
//! - **The peer finishes writing.** Outgoing connections can keep sending.
//!   Accepted connections end their transfer by default. Set
//!   [`finish_on_peer_eof(false)`](Connection::finish_on_peer_eof) on an
//!   accepted connection to finish sending a reply.
//!
//! # UDP datagrams
//!
//! [`UdpEndpoint::bind`] accepts datagrams from any sender. Reply to a sender
//! with [`send_to`](UdpEndpoint::send_to), or call
//! [`select_peer`](UdpEndpoint::select_peer) to select the first sender and
//! keep its datagram queued. [`UdpEndpoint::connect`] selects a peer directly.
//!
//! Use [`recv_from`](UdpEndpoint::recv_from) for one complete datagram or
//! [`recv_from_into`](UdpEndpoint::recv_from_into) to reuse a buffer. Both return
//! the sender's address even for an empty datagram.
//!
//! ```
//! use netnyan::{TransferOptions, UdpEndpoint};
//! use std::{io, time::Duration};
//!
//! # fn main() -> io::Result<()> {
//! let options = TransferOptions::new().timeout(Duration::from_secs(3));
//! let server = UdpEndpoint::bind(("127.0.0.1", 0))?.with_options(options);
//! let client = UdpEndpoint::connect(server.local_addr()?)?.with_options(options);
//! let mut packet = Vec::new();
//!
//! client.send(b"ping")?;
//! let sender = server.recv_from_into(&mut packet)?;
//! assert_eq!(packet, b"ping");
//!
//! server.send_to(b"pong", sender)?;
//! client.recv_from_into(&mut packet)?;
//! assert_eq!(packet, b"pong");
//! # Ok(())
//! # }
//! ```
//!
//! For byte streams, [`UdpEndpoint::transfer`] splits outgoing data into
//! datagrams of up to 1,200 bytes. Both `transfer` and [`UdpEndpoint::receive`]
//! concatenate incoming payloads in arrival order. Set
//! [`recv_limit`](UdpEndpoint::recv_limit) to stop after a fixed number of
//! datagrams, including empty ones.
//! For a single session with a potentially blocking input such as stdin,
//! [`UdpEndpoint::transfer_background`] sends directly from the reader thread.
//! It consumes the endpoint and can finish while an input read is pending.
//!
//! # TCP broadcast
//!
//! [`Listener::into_broadcast`] accepts simultaneous clients. It sends each
//! input chunk to all current clients and collects their replies in one
//! output stream. Clients never receive one another's replies. See
//! [`BroadcastServer`] for limits, EOF handling and optional TLS.
//!
//! The `mio` feature lets plain TCP broadcast workers wait for socket
//! readiness, reducing idle wakeups and the delay before noticing replies.
//! It is independent of `tls`. TLS sessions always use their own event loop.
//!
//! # Transfer settings and results
//!
//! Use [`TransferOptions`] to share timeouts, EOF deadlines and CRLF conversion
//! across TCP and UDP. Call [`TransferOptions::validate`] to check settings
//! early. Operations also validate them before use.
//!
//! - [`timeout`](TransferOptions::timeout) must be positive. It limits each TCP
//!   connection attempt, individual UDP operations and periods of inactivity
//!   during a transfer. It excludes DNS resolution and [`Listener::accept`].
//! - [`quit_after_eof`](TransferOptions::quit_after_eof) limits how long to keep
//!   receiving after input ends, even if replies keep arriving. Zero ends the
//!   transfer immediately at input EOF.
//!
//! A successful transfer returns [`TransferStats`] with the byte counts
//! [`sent`](TransferStats::sent) and [`received`](TransferStats::received).
//! Only an idle timeout sets [`timed_out`](TransferStats::timed_out).
//! Use [`Connection::on_finish`] or [`UdpEndpoint::on_finish`] to observe the
//! [reason the transfer ended](TransferEnd) without inspecting any payloads.
//! Connection failures, individual datagram timeouts and I/O failures return
//! [`std::io::Error`]. Bytes already written to the output remain available.
//!
//! # Diagnostics
//!
//! Enable the `log` feature to send structured records to your application's
//! [`log`](https://docs.rs/log/) logger. The application installs the logger,
//! sets the level and chooses where records go. Filter on targets starting
//! with `netnyan::` and use a logger that reads `Record::key_values()`.
//!
//! - `warn` reports rejected or dropped broadcast clients.
//! - `info` reports TCP connections, UDP peer selection and broadcast membership.
//! - `debug` includes TLS handshakes and transfer summaries with `transport`,
//!   `sent`, `received` and `reason` fields.
//! - `trace` includes addresses and sizes for individual UDP send and receive calls.
//!
//! Records can include IP addresses and ports. netnyan omits payloads,
//! certificates and keys at every log level. Use [`Connection::trace`] or
//! [`UdpEndpoint::trace`] separately for access to application bytes.
//!
//! # Blocking input and output
//!
//! `transfer` waits for its workers to finish, so it can borrow local buffers.
//! Socket timeouts cannot interrupt a blocked reader, writer or trace callback.
//! For a terminal, reuse [`Input::background`] across calls to
//! [`Connection::transfer_from`] or [`UdpEndpoint::transfer_from`].
#![deny(missing_docs)]

mod broadcast;
mod options;
mod relay;
mod tcp;
#[cfg(feature = "tls")]
pub mod tls;
mod trace;
mod udp;

pub use broadcast::{BroadcastEnd, BroadcastPeer, BroadcastServer, BroadcastStats};
pub use options::TransferOptions;
pub use relay::{Input, TransferStats};
pub use tcp::{AddressFamily, Client, Connection, Listener};
pub use trace::{Direction, TraceEvent, TransferEnd};
pub use udp::UdpEndpoint;
