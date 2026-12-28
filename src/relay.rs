use std::io::{self, ErrorKind, Read, Write};
use std::net::{Shutdown, SocketAddr};
use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use crate::trace::{Direction, FinishCallback, Observer, TransferEnd};
use crate::udp::{PACKET_BUFFER, UdpEndpoint};
use crate::{Connection, TransferOptions};

// A full pipe can supply a large chunk in one read. Forward short reads
// immediately and let the reader get a few chunks ahead of the socket.
const INPUT_BUFFER: usize = 64 * 1024;
const QUEUE_CAPACITY: usize = 4;
// Keep writes to the output smaller so a slow pipe can drain concurrently.
const TCP_RECEIVE_BUFFER: usize = 16 * 1024;

// A caller's reader, writer or trace callback can unwind on either thread.
// Always release its counterpart before the thread scope tries to join it.
struct OnDrop<F: FnMut()>(F);

impl<F: FnMut()> Drop for OnDrop<F> {
    fn drop(&mut self) {
        (self.0)();
    }
}

// Remember a trailing CR across reads, but never across connections.
#[derive(Default)]
pub(crate) struct Crlf {
    previous_cr: bool,
    buffer: Vec<u8>,
}

impl Crlf {
    #[cfg(feature = "tls")]
    pub(crate) fn encode_into(&mut self, bytes: &[u8], output: &mut Vec<u8>) {
        self.encode(bytes);
        std::mem::swap(&mut self.buffer, output);
    }

    pub(crate) fn convert<'a>(encoder: &'a mut Option<Self>, bytes: &'a [u8]) -> &'a [u8] {
        match encoder {
            Some(encoder) => encoder.encode(bytes),
            None => bytes,
        }
    }

    fn encode(&mut self, input: &[u8]) -> &[u8] {
        self.buffer.clear();
        for &byte in input {
            if byte == b'\n' && !self.previous_cr {
                self.buffer.push(b'\r');
            }
            self.buffer.push(byte);
            self.previous_cr = byte == b'\r';
        }
        &self.buffer
    }
}

#[derive(Clone, Copy)]
pub(crate) enum Transport<'a> {
    Tcp(&'a Connection),
    Udp(&'a UdpEndpoint),
}

// Only transfers with an idle timeout need a shared clock. Record activity
// without waking the waiting thread for every packet in either direction.
struct IdleTimer {
    limit: Duration,
    last: Mutex<Instant>,
}

impl IdleTimer {
    fn record(&self) {
        // Sample under the lock so concurrent sends and receives cannot
        // overwrite a newer timestamp with an older one.
        let mut last = self.last.lock().unwrap();
        *last = Instant::now();
    }

    fn remaining(&self) -> Duration {
        self.limit
            .saturating_sub(self.last.lock().unwrap().elapsed())
    }
}

struct Session {
    options: TransferOptions,
    idle: Option<Arc<IdleTimer>>,
}

impl<'a> Transport<'a> {
    fn observer(self) -> &'a Observer {
        match self {
            Self::Tcp(connection) => &connection.observer,
            Self::Udp(endpoint) => &endpoint.observer,
        }
    }

    fn prepare(self) -> io::Result<Session> {
        let options = match self {
            Self::Tcp(connection) => connection.options,
            Self::Udp(endpoint) => endpoint.options,
        };
        options.validate()?;
        // UDP has no shutdown operation. On Windows even a TCP shutdown can
        // leave a pending read blocked. Bound cancellation latency in both cases.
        let poll = Some(Duration::from_millis(100));
        match self {
            Self::Tcp(connection) => {
                connection.stream.set_write_timeout(options.timeout)?;
                if cfg!(windows) {
                    connection.stream.set_read_timeout(poll)?;
                }
            }
            Self::Udp(endpoint) => {
                endpoint.socket.set_write_timeout(options.timeout)?;
                endpoint.socket.set_read_timeout(poll)?;
            }
        }
        let idle = options.timeout.map(|limit| {
            Arc::new(IdleTimer {
                limit,
                last: Mutex::new(Instant::now()),
            })
        });
        Ok(Session { options, idle })
    }

    pub(crate) fn transfer(
        self,
        reader: impl Read + Send,
        output: impl Write + Send,
    ) -> io::Result<TransferStats> {
        // Reject invalid settings before consuming any caller-owned input.
        let session = self.prepare()?;
        let completed = Input::scoped(reader, |input| input.transfer(self, output, &session))?;
        Ok(completed.report(self.observer().on_finish.as_deref()))
    }

    pub(crate) fn transfer_from(
        self,
        input: &mut Input,
        output: impl Write + Send,
    ) -> io::Result<TransferStats> {
        let session = self.prepare()?;
        let completed = input.transfer(self, output, &session)?;
        Ok(completed.report(self.observer().on_finish.as_deref()))
    }

    fn send(self, bytes: &[u8]) -> io::Result<()> {
        match self {
            Self::Tcp(connection) => {
                #[cfg(windows)]
                write_cancellable(connection, bytes)?;
                #[cfg(not(windows))]
                (&connection.stream).write_all(bytes)?;
                connection.observer.emit(Direction::Send, bytes, None);
                Ok(())
            }
            Self::Udp(endpoint) => {
                // Byte streams have no packet boundaries. Limit each datagram
                // independently of the input buffer size.
                for packet in bytes.chunks(1200) {
                    endpoint.send_chunk(packet)?;
                }
                Ok(())
            }
        }
    }

    fn read(self, buf: &mut [u8]) -> io::Result<(usize, Option<SocketAddr>)> {
        match self {
            Self::Tcp(connection) => (&connection.stream).read(buf).map(|n| (n, None)),
            Self::Udp(endpoint) => endpoint.read_packet(buf).map(|(n, peer)| (n, Some(peer))),
        }
    }

    fn input_eof(self) -> io::Result<()> {
        if let Self::Tcp(connection) = self
            && (connection.shutdown_on_eof || connection.options.quit_after_eof.is_some())
        {
            connection.stream.shutdown(Shutdown::Write)?;
        }
        Ok(())
    }

    fn stop(self) {
        if let Self::Tcp(connection) = self {
            let _ = connection.stream.shutdown(Shutdown::Both);
        }
    }
}

// Winsock shutdown may leave a blocking send waiting on a peer that never
// reads. Keep each send cancellable, restoring blocking mode for the reader
// before waiting for more buffer space. Only the sender changes the mode.
#[cfg(windows)]
fn write_cancellable(connection: &Connection, mut bytes: &[u8]) -> io::Result<()> {
    let mut stream = &connection.stream;
    let mut blocked = None;
    while !bytes.is_empty() {
        stream.set_nonblocking(true)?;
        let result = stream.write(bytes);
        stream.set_nonblocking(false)?;
        match result {
            Ok(0) => return Err(ErrorKind::WriteZero.into()),
            Ok(n) => {
                bytes = &bytes[n..];
                blocked = None;
            }
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err) if err.kind() == ErrorKind::WouldBlock => {
                let start = blocked.get_or_insert_with(Instant::now);
                if connection
                    .options
                    .timeout
                    .is_some_and(|t| start.elapsed() >= t)
                {
                    return Err(ErrorKind::TimedOut.into());
                }
                thread::sleep(Duration::from_millis(1));
            }
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

/// Application bytes transferred over one TCP or UDP session.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct TransferStats {
    /// Bytes written to the peer, including any inserted carriage returns.
    pub sent: u64,
    /// Bytes delivered to the output.
    pub received: u64,
    /// Whether the idle timeout expired. The EOF deadline does not set this.
    pub timed_out: bool,
}

#[cfg(feature = "log")]
impl TransferStats {
    pub(crate) fn log(self, transport: &str, reason: TransferEnd) {
        log::debug!(
            transport, reason:?, sent = self.sent, received = self.received;
            "Transfer finished"
        );
    }
}

struct Completed {
    stats: TransferStats,
    reason: TransferEnd,
    #[cfg(feature = "log")]
    transport: &'static str,
}

impl Completed {
    fn report(self, on_finish: Option<&FinishCallback>) -> TransferStats {
        #[cfg(feature = "log")]
        self.stats.log(self.transport, self.reason);
        if let Some(callback) = on_finish {
            callback(self.reason);
        }
        self.stats
    }
}

enum Event {
    Data(Chunk),
    Eof,
    Error(io::Error),
    ReceiveFinished,
}

// Regular transfers retain their Vec. Only broadcast chunks share storage.
pub(crate) enum Chunk {
    Owned(Vec<u8>),
    Shared(Arc<[u8]>),
}

impl std::ops::Deref for Chunk {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        match self {
            Self::Owned(bytes) => bytes,
            Self::Shared(bytes) => bytes,
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct Notifier {
    sender: SyncSender<Event>,
    // A reusable reader may outlive any number of TLS sessions.
    #[cfg(feature = "tls")]
    wake: Arc<Mutex<std::sync::Weak<mio::Waker>>>,
}

impl Notifier {
    fn send(&self, event: Event) -> Result<(), mpsc::SendError<Event>> {
        self.sender.send(event)?;
        self.wake();
        Ok(())
    }

    fn wake(&self) {
        #[cfg(feature = "tls")]
        if let Some(waker) = self.wake.lock().unwrap().upgrade() {
            let _ = waker.wake();
        }
    }

    // False means that this queue is full. A disconnected receiver already
    // has a completion event on its way to the broadcast coordinator.
    pub(crate) fn enqueue(&self, bytes: Option<&Arc<[u8]>>) -> bool {
        let event = match bytes {
            Some(bytes) => Event::Data(Chunk::Shared(bytes.clone())),
            None => Event::Eof,
        };
        match self.sender.try_send(event) {
            Ok(()) => self.wake(),
            Err(mpsc::TrySendError::Full(_)) => return false,
            Err(mpsc::TrySendError::Disconnected(_)) => {}
        }
        true
    }

    pub(crate) fn abort(&self) {
        let _ = self
            .sender
            .try_send(Event::Error(ErrorKind::ConnectionAborted.into()));
        self.wake();
    }
}

/// A bounded input source shared by TCP and UDP transfers.
///
/// Use this for a long-lived reader such as a terminal. For ordinary files or
/// borrowed buffers, prefer [Connection::transfer](crate::Connection::transfer).
#[derive(Debug)]
#[must_use]
pub struct Input {
    notify: Notifier,
    events: Receiver<Event>,
    open: bool,
}

impl Input {
    /// An input that is already at EOF. No reader thread is started.
    pub fn empty() -> Self {
        Self::channel(QUEUE_CAPACITY, false)
    }

    fn channel(capacity: usize, open: bool) -> Self {
        let (sender, events) = mpsc::sync_channel(capacity);
        Self {
            notify: Notifier {
                sender,
                #[cfg(feature = "tls")]
                wake: Arc::default(),
            },
            events,
            open,
        }
    }

    pub(crate) fn subscription() -> (Notifier, Self) {
        // Bound metadata even when the source yields tiny reads. The
        // broadcaster separately limits outstanding application bytes.
        let input = Self::channel(1024, true);
        (input.notify.clone(), input)
    }

    pub(crate) fn scoped<T>(
        reader: impl Read + Send,
        transfer: impl FnOnce(&mut Self) -> io::Result<T>,
    ) -> io::Result<T> {
        thread::scope(|scope| {
            let mut input = Self::empty();
            input.open = true;
            let notify = input.notify.clone();
            thread::Builder::new().spawn_scoped(scope, move || read_input(reader, notify))?;
            // Drop the receiver before joining the reader, even on early peer EOF.
            transfer(&mut input)
        })
    }

    #[cfg(feature = "tls")]
    pub(crate) fn wake_on_input(&self, waker: &Arc<mio::Waker>) {
        *self.notify.wake.lock().unwrap() = Arc::downgrade(waker);
    }

    pub(crate) fn try_read(&mut self) -> io::Result<std::task::Poll<Option<Chunk>>> {
        use std::task::Poll;
        while self.open {
            match self.events.try_recv() {
                Ok(Event::Data(bytes)) => return Ok(Poll::Ready(Some(bytes))),
                Ok(Event::ReceiveFinished) => continue,
                Ok(Event::Eof) => self.open = false,
                Ok(Event::Error(err)) => {
                    self.open = false;
                    return Err(err);
                }
                Err(_) => return Ok(Poll::Pending),
            }
        }
        Ok(Poll::Ready(None))
    }

    /// Start one reader and reuse it across connections, including idle timeouts.
    ///
    /// The worker stops at EOF or on error. Dropping this handle closes its
    /// channel, but a pending blocking read can only finish when the reader
    /// returns. A later connection can consume queued input from this source.
    /// A panic in the background reader is reported as [`ErrorKind::Other`].
    pub fn background(reader: impl Read + Send + 'static) -> io::Result<Self> {
        let mut input = Self::empty();
        let notify = input.notify.clone();
        thread::Builder::new().spawn(move || read_input(reader, notify))?;
        input.open = true;
        Ok(input)
    }

    fn transfer(
        &mut self,
        stream: Transport<'_>,
        output: impl Write + Send,
        session: &Session,
    ) -> io::Result<Completed> {
        // Receive independently so concurrent large writes can't block each other.
        let received = OnceLock::new();
        let stopping = AtomicBool::new(false);
        let notify = self.notify.clone();
        let mut stats = TransferStats::default();
        let reason = thread::scope(|scope| {
            thread::Builder::new().spawn_scoped(scope, || {
                let _wake = OnDrop(|| {
                    let result =
                        received.get_or_init(|| Err(io::Error::other("receiver panicked")));
                    if result.is_err() {
                        // Unblock a pending TCP write if the output failed.
                        stream.stop();
                    }
                    // A queued event already wakes the writer. Never wait for
                    // space here: it may be leaving after an error or timeout.
                    let _ = notify.sender.try_send(Event::ReceiveFinished);
                });
                let result = receive(stream, output, session.idle.as_deref(), &stopping);
                let _ = received.set(result);
            })?;
            let _cancel = OnDrop(|| {
                if received.get().is_none() {
                    stopping.store(true, Ordering::Relaxed);
                    stream.stop();
                }
            });
            self.send(stream, &received, session, &mut stats)
        });
        // Preserve the output error if cancellation also interrupted a write.
        // There is no receive result if spawning the worker failed.
        if let Some(result) = received.into_inner() {
            stats.received = result?;
        }
        let reason = reason?;
        stats.timed_out = reason == TransferEnd::IdleTimeout;
        Ok(Completed {
            stats,
            reason,
            #[cfg(feature = "log")]
            transport: match stream {
                Transport::Tcp(_) => "tcp",
                Transport::Udp(_) => "udp",
            },
        })
    }

    fn send(
        &mut self,
        stream: Transport<'_>,
        received: &OnceLock<io::Result<u64>>,
        session: &Session,
        stats: &mut TransferStats,
    ) -> io::Result<TransferEnd> {
        let options = session.options;
        let mut crlf = options.crlf.then(Crlf::default);
        let mut eof = None;
        let mut idle_wait = options.timeout;
        let finish_on_peer_eof = match stream {
            Transport::Tcp(connection) => connection.finish_on_peer_eof,
            Transport::Udp(_) => true,
        };
        loop {
            if !self.open && eof.is_none() {
                stream.input_eof()?;
                eof = Some(Instant::now());
            }
            if received
                .get()
                .is_some_and(|r| r.is_err() || !self.open || finish_on_peer_eof)
            {
                // Receive errors take precedence when the workers rejoin.
                return Ok(match stream {
                    Transport::Tcp(_) => TransferEnd::PeerEof,
                    Transport::Udp(_) => TransferEnd::ReceiveLimit,
                });
            }
            // Incoming data restarts the idle timer, never the EOF timer.
            let remaining = eof
                .zip(options.quit_after_eof)
                .map(|(start, delay)| delay.saturating_sub(start.elapsed()));
            if remaining == Some(Duration::ZERO) {
                return Ok(TransferEnd::EofDeadline);
            }
            let wait = idle_wait.into_iter().chain(remaining).min();
            let event = match wait {
                Some(timeout) => match self.events.recv_timeout(timeout) {
                    Ok(event) => event,
                    Err(RecvTimeoutError::Timeout) if remaining == Some(timeout) => {
                        return Ok(TransferEnd::EofDeadline);
                    }
                    Err(RecvTimeoutError::Timeout) => {
                        // Network activity can extend the idle wait, never the EOF deadline.
                        idle_wait = session.idle.as_deref().map(IdleTimer::remaining);
                        if idle_wait.is_some_and(|left| !left.is_zero()) {
                            continue;
                        }
                        return Ok(TransferEnd::IdleTimeout);
                    }
                    Err(RecvTimeoutError::Disconnected) => unreachable!("input owns the sender"),
                },
                None => self.events.recv().expect("input owns the sender"),
            };
            idle_wait = options.timeout;
            match event {
                Event::Data(bytes) => {
                    let bytes = Crlf::convert(&mut crlf, &bytes);
                    stream.send(bytes)?;
                    stats.sent += bytes.len() as u64;
                }
                Event::Eof => self.open = false,
                Event::Error(err) => {
                    self.open = false;
                    return Err(err);
                }
                Event::ReceiveFinished => {}
            }
        }
    }
}

// A single UDP session can send directly on the input thread. The relay
// still owns the receive loop, idle timer, EOF deadline and error handling.
pub(crate) fn udp_background(
    mut endpoint: UdpEndpoint,
    reader: impl Read + Send + 'static,
    output: impl Write + Send,
) -> io::Result<TransferStats> {
    let on_finish = endpoint.observer.on_finish.take();
    let endpoint = Arc::new(endpoint);
    let stream = Transport::Udp(&endpoint);
    let session = stream.prepare()?;
    let idle = session.idle.clone();
    let options = session.options;
    let mut input = Input::empty();
    input.open = true;
    let notify = input.notify.clone();

    // Only the transfer owns the endpoint while the input thread is blocked
    // in read(). A late read cannot keep the socket alive or start a new send.
    let peer = Arc::downgrade(&endpoint);
    let sent = Arc::new(Mutex::new(0));
    let counter = sent.clone();
    thread::Builder::new().spawn(move || {
        let mut crlf = options.crlf.then(Crlf::default);
        read_chunks(reader, notify, |bytes, _| {
            let mut sent = counter.lock().unwrap();
            let Some(endpoint) = peer.upgrade() else {
                return Ok(false);
            };
            let bytes = Crlf::convert(&mut crlf, bytes);
            Transport::Udp(&endpoint).send(bytes)?;
            *sent += bytes.len() as u64;
            if let Some(timer) = &idle {
                timer.record();
            }
            Ok(true)
        });
    })?;
    let result = input.transfer(stream, output, &session);
    // Revoke the reader's access first, then wait for any in-flight send.
    drop(endpoint);
    let sent = *sent.lock().unwrap_or_else(|e| e.into_inner());
    let mut completed = result?;
    completed.stats.sent = sent;
    Ok(completed.report(on_finish.as_deref()))
}

fn read_input(reader: impl Read, notify: Notifier) {
    read_chunks(reader, notify, |bytes, notify| {
        Ok(notify
            .send(Event::Data(Chunk::Owned(bytes.to_vec())))
            .is_ok())
    });
}

fn read_chunks(
    mut reader: impl Read,
    notify: Notifier,
    mut forward: impl FnMut(&[u8], &Notifier) -> io::Result<bool>,
) {
    let _wake = OnDrop(|| {
        if thread::panicking() {
            let _ = notify.send(Event::Error(io::Error::other("input reader panicked")));
        }
    });
    let mut buf = vec![0; INPUT_BUFFER];
    let event = loop {
        match reader.read(&mut buf) {
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Ok(0) => break Event::Eof,
            Ok(n) => match forward(&buf[..n], &notify) {
                Ok(true) => {}
                Ok(false) => return,
                Err(err) => break Event::Error(err),
            },
            Err(err) => break Event::Error(err),
        }
    };
    let _ = notify.send(event);
}

fn receive(
    stream: Transport<'_>,
    mut output: impl Write,
    idle: Option<&IdleTimer>,
    stopping: &AtomicBool,
) -> io::Result<u64> {
    let (capacity, limit) = match stream {
        Transport::Tcp(_) => (TCP_RECEIVE_BUFFER, None),
        Transport::Udp(endpoint) => (PACKET_BUFFER, endpoint.recv_limit),
    };
    let mut buf = vec![0; capacity];
    let mut bytes = 0;
    let mut remaining = limit.map(NonZeroUsize::get);
    while !stopping.load(Ordering::Relaxed) {
        match stream.read(&mut buf) {
            // A pending UDP read can complete after the sender has stopped.
            // Do not append that late reply to this transfer's output.
            _ if stopping.load(Ordering::Relaxed) => break,
            // Only TCP can signal EOF. An empty UDP datagram has a sender.
            Ok((0, None)) => break,
            Ok((n, peer)) => {
                stream.observer().emit(Direction::Receive, &buf[..n], peer);
                output.write_all(&buf[..n])?;
                output.flush()?;
                bytes += n as u64;
                if let Some(count) = &mut remaining {
                    *count -= 1;
                    if *count == 0 {
                        break;
                    }
                }
                if let Some(timer) = idle {
                    timer.record();
                }
            }
            Err(err)
                if matches!(
                    err.kind(),
                    ErrorKind::Interrupted | ErrorKind::TimedOut | ErrorKind::WouldBlock
                ) =>
            {
                continue;
            }
            Err(err) => return Err(err),
        }
    }
    Ok(bytes)
}
