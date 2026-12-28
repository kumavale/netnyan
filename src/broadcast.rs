//! Concurrent TCP listeners with one input and one combined output.

mod plain;
mod worker;

use std::collections::BTreeMap;
use std::io::{self, ErrorKind, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, SyncSender};
use std::thread;
use std::time::{Duration, Instant};

use crate::relay::{Crlf, Notifier};
use crate::{Input, Listener, TraceEvent, TransferStats};

// Give a runnable writer one shared scheduling window before evicting laggards.
// The same grace period applies to the whole group, never per client.
const QUEUE_BYTES: u64 = 1024 * 1024;
const FULL_GRACE: Duration = Duration::from_millis(100);
const ACCEPT_INTERVAL: Duration = Duration::from_millis(5);
const EVENT_CAPACITY: usize = 16;

/// One admitted TCP or TLS connection.
#[derive(Debug)]
#[non_exhaustive]
pub struct BroadcastPeer {
    /// Unique within this run. A reconnect always gets a new ID.
    pub id: u64,
    /// The remote socket address.
    pub addr: SocketAddr,
    /// Negotiated TLS parameters, or `None` for plain TCP.
    #[cfg(feature = "tls")]
    pub tls: Option<crate::tls::ConnectionInfo>,
}

impl std::fmt::Display for BroadcastPeer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "#{} {}", self.id, self.addr)
    }
}

/// Cumulative counters for a broadcast listener.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct BroadcastStats {
    /// Successfully admitted connections, including those already closed.
    pub connections: u64,
    /// Connections currently subscribed to the input.
    pub active: usize,
    /// Connections refused at capacity or during setup (including TLS).
    pub rejected: u64,
    /// Clients disconnected because their send queue remained full.
    pub slow_clients: u64,
    /// Application bytes sent, summed across clients after CRLF conversion.
    /// A disconnect callback sees the sum for completed connections.
    pub sent: u64,
    /// Bytes forwarded to the combined output.
    pub received: u64,
    /// Raw input bytes discarded while no clients were connected.
    pub discarded: u64,
}

/// Why one client left a broadcast.
#[derive(Debug)]
#[non_exhaustive]
pub enum BroadcastEnd {
    /// Peer EOF or the configured EOF deadline.
    Finished,
    /// This connection reached its idle timeout.
    IdleTimeout,
    /// The pending data limit persisted beyond the scheduling grace period.
    SlowClient,
    /// An error specific to this connection.
    Error(io::Error),
}

type Trace = dyn Fn(&BroadcastPeer, TraceEvent<'_>) + Send + Sync;
type Connect = dyn Fn(&BroadcastPeer, usize) + Send + Sync;
type Disconnect = dyn Fn(&BroadcastPeer, &BroadcastEnd, BroadcastStats) + Send + Sync;
type Reject = dyn Fn(SocketAddr, &io::Error) + Send + Sync;

/// Send one input stream to all currently connected clients.
///
/// Created by [`Listener::into_broadcast`]. The first successful connection
/// starts the reader. Membership is determined when each input chunk is
/// distributed. There is no replay. Clients receive only server input.
/// Incoming bytes are merged in read order, without separators or client IDs.
/// Use [`trace`](Self::trace) to identify the sender of each chunk.
///
/// Plain TCP uses at most two workers for all sockets. Each worker services
/// both directions without blocking on a peer. Queued input wakes it immediately.
/// By default, workers check quiet sockets for replies and EOF at intervals of
/// up to 2 ms, subject to OS scheduling. The optional `mio` feature wakes them
/// on socket readiness. TLS uses a dedicated worker per connection.
///
/// Each peer has an independent queue with up to 1 MiB of outstanding data
/// and at most 1,024 queued chunks. After offering a chunk to every ready
/// writer, the coordinator gives full queues up to 100 ms together to make
/// space. Remaining laggards are disconnected. Socket or handshake failures
/// are local to a client. Local input, output and listener errors stop the server.
///
/// ```no_run
/// use netnyan::Listener;
/// use std::io;
///
/// # fn main() -> io::Result<()> {
/// let server = Listener::bind("127.0.0.1:22222")?
///     .into_broadcast()
///     .max_clients(8)
///     .on_connect(|peer, count| eprintln!("{peer} joined ({count} active)"));
/// let stats = server.serve(io::stdin(), io::stdout())?;
/// eprintln!("sent {} bytes", stats.sent);
/// # Ok(())
/// # }
/// ```
#[must_use]
pub struct BroadcastServer {
    listener: Listener,
    limit: usize,
    keep: bool,
    trace: Option<Arc<Trace>>,
    connect: Option<Box<Connect>>,
    disconnect: Option<Box<Disconnect>>,
    reject: Option<Box<Reject>>,
    #[cfg(feature = "tls")]
    tls: Option<crate::tls::ServerConfig>,
}

impl Listener {
    /// Consume this listener to serve multiple clients concurrently.
    /// Retains timeout, CRLF and EOF policies set on the listener.
    pub fn into_broadcast(self) -> BroadcastServer {
        BroadcastServer {
            listener: self,
            limit: BroadcastServer::DEFAULT_MAX_CLIENTS,
            keep: false,
            trace: None,
            connect: None,
            disconnect: None,
            reject: None,
            #[cfg(feature = "tls")]
            tls: None,
        }
    }
}

impl BroadcastServer {
    /// Default simultaneous connection limit, including pending handshakes.
    pub const DEFAULT_MAX_CLIENTS: usize = 32;

    /// Bound live clients, including TLS handshakes. Zero fails before serving.
    pub fn max_clients(mut self, limit: usize) -> Self {
        self.limit = limit;
        self
    }

    /// Continue accepting after the last client leaves. Input read during
    /// gaps is discarded. The default is to stop when the last client leaves.
    pub fn keep_open(mut self, enabled: bool) -> Self {
        self.keep = enabled;
        self
    }

    /// Require a separate TLS handshake before subscribing each client.
    /// The server certificate does not authenticate clients.
    #[cfg(feature = "tls")]
    pub fn tls(mut self, config: crate::tls::ServerConfig) -> Self {
        self.tls = Some(config);
        self
    }

    /// Observe plaintext on the socket workers. Calls may overlap. Return
    /// promptly since a slow callback can delay other peers on the same worker.
    /// A chunk can combine multiple input reads or represent a partial write.
    pub fn trace(
        mut self,
        trace: impl Fn(&BroadcastPeer, TraceEvent<'_>) + Send + Sync + 'static,
    ) -> Self {
        self.trace = Some(Arc::new(trace));
        self
    }

    /// Called on admission with the new number of active clients.
    pub fn on_connect(
        mut self,
        callback: impl Fn(&BroadcastPeer, usize) + Send + Sync + 'static,
    ) -> Self {
        self.connect = Some(Box::new(callback));
        self
    }

    /// Called after a transfer ends with updated cumulative statistics.
    pub fn on_disconnect(
        mut self,
        callback: impl Fn(&BroadcastPeer, &BroadcastEnd, BroadcastStats) + Send + Sync + 'static,
    ) -> Self {
        self.disconnect = Some(Box::new(callback));
        self
    }

    /// Called for excess connections and setup failures, including invalid TLS.
    pub fn on_reject(
        mut self,
        callback: impl Fn(SocketAddr, &io::Error) + Send + Sync + 'static,
    ) -> Self {
        self.reject = Some(Box::new(callback));
        self
    }

    /// Return the bound address, including an OS-assigned port.
    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.listener.local_addr()
    }

    /// Serve until the last client leaves or the shared EOF deadline expires.
    /// Input EOF alone leaves the server receiving. A configured EOF deadline
    /// stops new admissions even in keep-open mode. Zero drains pending writes
    /// before closing, with a 10-second upper bound for stalled writes.
    /// Idle timeouts apply to each connection separately.
    ///
    /// Like [`Input::background`], a blocking input read may outlive this call.
    /// The reader has no socket handles. Output and callbacks must not block
    /// indefinitely. All connection workers are joined before returning.
    pub fn serve(
        self,
        input: impl Read + Send + 'static,
        output: impl Write,
    ) -> io::Result<BroadcastStats> {
        self.run(Some(input), output)
    }

    /// Collect data from multiple clients without starting an input reader.
    pub fn receive(self, output: impl Write) -> io::Result<BroadcastStats> {
        self.run(None::<io::Empty>, output)
    }

    fn plain(&self) -> bool {
        #[cfg(feature = "tls")]
        {
            self.tls.is_none()
        }
        #[cfg(not(feature = "tls"))]
        true
    }

    fn run(
        &self,
        mut input: Option<impl Read + Send + 'static>,
        mut output: impl Write,
    ) -> io::Result<BroadcastStats> {
        if self.limit == 0 {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "max_clients must be positive",
            ));
        }
        self.listener.options.validate()?;
        self.listener.socket.set_nonblocking(true)?;
        // Drop the receiver and shut down sockets before the scope joins,
        // including on a local I/O error or a panicking application callback.
        thread::scope(move |scope| {
            let mut group = Group::new(self, input.is_none());
            let (events, queue) = mpsc::sync_channel(EVENT_CAPACITY);
            let mut last_accept = None;
            let mut next = None;
            let mut batch = Vec::new();
            loop {
                if group.expired() {
                    group.stop()?;
                }
                if group.finished() {
                    return Ok(group.stats);
                }
                if group.quitting.is_none()
                    && last_accept.is_none_or(|t: Instant| t.elapsed() >= ACCEPT_INTERVAL)
                {
                    group.accept_pending(scope, &events)?;
                    last_accept = Some(Instant::now());
                }
                match next
                    .take()
                    .map_or_else(|| queue.recv_timeout(ACCEPT_INTERVAL), Ok)
                {
                    Ok(Event::Ready(peer, start)) => {
                        group.admit(peer, start)?;
                        if group.stats.active > 0
                            && let Some(reader) = input.take()
                        {
                            worker::start_input(reader, events.clone())?;
                        }
                    }
                    Ok(Event::Done(id, result)) => group.completed(id, result),
                    Ok(Event::WorkerError(err)) => return Err(err),
                    Ok(Event::Output(bytes)) => {
                        output.write_all(&bytes)?;
                        output.flush()?;
                        group.stats.received += bytes.len() as u64;
                    }
                    Ok(Event::Input(Ok(Some(first)))) if self.plain() && group.stats.active > 1 => {
                        // Never wait to form a batch or cross an admission, EOF,
                        // receive or disconnect event. Limit each turn even
                        // when a reader keeps refilling the queue one byte at
                        // a time. Leave room for a final 64 KiB input read.
                        batch.clear();
                        for event in queue.try_iter().take(EVENT_CAPACITY - 1) {
                            match event {
                                Event::Input(Ok(Some(bytes))) => {
                                    if batch.is_empty() {
                                        batch.extend_from_slice(&first);
                                    }
                                    batch.extend_from_slice(&bytes);
                                    if batch.len() >= 192 * 1024 {
                                        break;
                                    }
                                }
                                other => {
                                    next = Some(other);
                                    break;
                                }
                            }
                        }
                        let data = if batch.is_empty() {
                            first
                        } else {
                            Arc::from(&batch[..])
                        };
                        group.distribute(Some(data))?;
                    }
                    Ok(Event::Input(result)) => group.distribute(result?)?,
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => unreachable!("server holds a sender"),
                }
            }
        })
    }
}

enum Event {
    WorkerError(io::Error),
    Ready(Arc<BroadcastPeer>, SyncSender<(Input, Arc<AtomicU64>)>),
    Done(u64, io::Result<TransferStats>),
    Output(Vec<u8>),
    Input(io::Result<Option<Arc<[u8]>>>),
}

struct Slot {
    addr: SocketAddr,
    socket: TcpStream,
    active: Option<Subscription>,
    stopped: bool,
}

impl Slot {
    fn new(socket: TcpStream, addr: SocketAddr) -> Self {
        Self {
            addr,
            socket,
            active: None,
            stopped: false,
        }
    }

    fn stop(&mut self) {
        if !self.stopped {
            self.stopped = true;
            let _ = self.socket.shutdown(Shutdown::Both);
            if let Some(sub) = &self.active {
                sub.sender.abort();
            }
        }
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.stop();
    }
}

struct Subscription {
    peer: Arc<BroadcastPeer>,
    sender: Notifier,
    sent: Arc<AtomicU64>,
    queued: u64,
    slow: bool,
}

impl Subscription {
    fn offer(&mut self, chunk: Option<&Arc<[u8]>>) -> bool {
        let end = self.queued + chunk.map_or(0, |buf| buf.len() as u64);
        if end - self.sent.load(Ordering::Relaxed) <= QUEUE_BYTES && self.sender.enqueue(chunk) {
            self.queued = end;
            return true;
        }
        false
    }
}

struct Group<'a> {
    server: &'a BroadcastServer,
    // Coalescing notifications avoid a fixed sleep after a transient burst.
    progress: (SyncSender<()>, mpsc::Receiver<()>),
    clients: BTreeMap<u64, Slot>,
    pool: plain::Pool,
    next_id: u64,
    stats: BroadcastStats,
    crlf: Option<Crlf>,
    eof: bool,
    quitting: Option<(Instant, Duration)>,
}

impl<'a> Group<'a> {
    fn new(server: &'a BroadcastServer, eof: bool) -> Self {
        Self {
            server,
            progress: mpsc::sync_channel(1),
            clients: BTreeMap::new(),
            pool: plain::Pool::default(),
            next_id: 0,
            stats: BroadcastStats::default(),
            crlf: server.listener.options.crlf.then(Crlf::default),
            eof,
            quitting: None,
        }
    }

    fn accept_pending<'scope>(
        &mut self,
        scope: &'scope thread::Scope<'scope, '_>,
        events: &SyncSender<Event>,
    ) -> io::Result<()>
    where
        'a: 'scope,
    {
        let server = self.server;
        // Cap work per turn so an endless connection backlog cannot
        // starve stdin, pending handshakes or disconnect events.
        for _ in 0..16 {
            let (mut conn, addr) = match server.listener.accept_with_addr() {
                Ok(conn) => conn,
                Err(err) if err.kind() == ErrorKind::WouldBlock => break,
                Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                Err(err) if err.kind() == ErrorKind::ConnectionAborted => continue,
                Err(err) => return Err(err),
            };
            if self.clients.len() >= server.limit {
                self.reject(addr, &io::Error::other("maximum clients reached"));
                continue;
            }
            if let Err(err) = conn.stream.set_nonblocking(server.plain()) {
                self.reject(addr, &err);
                continue;
            }
            conn.options.crlf = false;
            self.next_id += 1;
            let id = self.next_id;
            self.clients
                .insert(id, Slot::new(conn.stream.try_clone()?, addr));
            #[cfg(feature = "tls")]
            if server.tls.is_some() {
                let tx = events.clone();
                let progress = self.progress.0.clone();
                thread::Builder::new().spawn_scoped(scope, move || {
                    worker::run(server, conn, id, addr, tx, progress);
                })?;
                continue;
            }
            self.pool.dispatch(
                scope,
                events,
                &self.progress.0,
                server.trace.clone(),
                conn,
                BroadcastPeer {
                    id,
                    addr,
                    #[cfg(feature = "tls")]
                    tls: None,
                },
            )?;
        }
        Ok(())
    }

    fn reject(&mut self, addr: SocketAddr, err: &io::Error) {
        self.stats.rejected += 1;
        #[cfg(feature = "log")]
        log::warn!(
            peer:% = addr, kind:? = err.kind(), active = self.stats.active,
            at_capacity = self.clients.len() >= self.server.limit;
            "Broadcast peer rejected"
        );
        if let Some(callback) = &self.server.reject {
            callback(addr, err);
        }
    }

    fn admit(
        &mut self,
        peer: Arc<BroadcastPeer>,
        start: SyncSender<(Input, Arc<AtomicU64>)>,
    ) -> io::Result<()> {
        let slot = self.clients.get_mut(&peer.id).unwrap();
        if self.quitting.is_some() {
            slot.stop();
            drop(start);
            return self.pool.wake();
        }
        let (sender, input) = Input::subscription();
        if self.eof {
            sender.enqueue(None);
        }
        let sent = Arc::new(AtomicU64::new(0));
        self.stats.connections += 1;
        self.stats.active += 1;
        #[cfg(feature = "log")]
        log::info!(
            peer_id = peer.id, peer:% = peer.addr, active = self.stats.active;
            "Broadcast peer joined"
        );
        if let Some(callback) = &self.server.connect {
            callback(&peer, self.stats.active);
        }
        slot.active = Some(Subscription {
            peer,
            sender,
            sent: sent.clone(),
            queued: 0,
            slow: false,
        });
        let _ = start.send((input, sent));
        self.pool.wake()
    }

    fn completed(&mut self, id: u64, result: io::Result<TransferStats>) {
        let mut slot = self.clients.remove(&id).unwrap();
        let Some(sub) = slot.active.take() else {
            if let Err(err) = result {
                self.reject(slot.addr, &err);
            }
            return;
        };
        self.stats.active -= 1;
        let sent = sub.sent.load(Ordering::Relaxed);
        self.stats.sent += sent;
        let end = match result {
            _ if sub.slow => {
                self.stats.slow_clients += 1;
                BroadcastEnd::SlowClient
            }
            _ if slot.stopped => BroadcastEnd::Finished,
            Err(err) => BroadcastEnd::Error(err),
            Ok(stats) if stats.timed_out => BroadcastEnd::IdleTimeout,
            Ok(_) => BroadcastEnd::Finished,
        };
        if self.stats.active == 0 {
            self.crlf = self.server.listener.options.crlf.then(Crlf::default);
        }
        #[cfg(feature = "log")]
        {
            // Error messages can contain arbitrary data supplied by the caller.
            let (level, reason, kind) = match &end {
                BroadcastEnd::Finished => (log::Level::Info, "finished", None),
                BroadcastEnd::IdleTimeout => (log::Level::Info, "idle_timeout", None),
                BroadcastEnd::SlowClient => (log::Level::Warn, "slow_client", None),
                BroadcastEnd::Error(err) => (log::Level::Warn, "error", Some(err.kind())),
            };
            log::log!(
                level, peer_id = id, peer:% = sub.peer.addr, active = self.stats.active,
                sent, reason, kind:?; "Broadcast peer left"
            );
        }
        if let Some(callback) = &self.server.disconnect {
            callback(&sub.peer, &end, self.stats);
        }
    }

    fn finished(&self) -> bool {
        self.stats.connections != 0
            && self.stats.active == 0
            && (!self.server.keep || self.quitting.is_some())
    }

    fn expired(&self) -> bool {
        self.quitting
            .is_some_and(|(start, wait)| start.elapsed() >= wait)
    }

    fn stop(&mut self) -> io::Result<()> {
        for slot in self.clients.values_mut() {
            if self.server.listener.options.quit_after_eof == Some(Duration::ZERO)
                && let Some(sub) = &mut slot.active
                && sub.sent.load(Ordering::Relaxed) < sub.queued
            {
                sub.slow = true;
            }
            slot.stop();
        }
        self.pool.wake()
    }

    fn distribute(&mut self, bytes: Option<Arc<[u8]>>) -> io::Result<()> {
        let chunk = match bytes {
            Some(bytes) if self.stats.active == 0 => {
                self.stats.discarded += bytes.len() as u64;
                return Ok(());
            }
            Some(bytes) if self.crlf.is_some() => {
                Some(Arc::from(Crlf::convert(&mut self.crlf, &bytes)))
            }
            Some(bytes) => Some(bytes),
            None => {
                self.eof = true;
                if let Some(delay) = self.server.listener.options.quit_after_eof {
                    // -q0 closes each worker as soon as it flushes. Cap that
                    // flush too, even if a peer never reads.
                    let wait = if delay.is_zero() {
                        Duration::from_secs(10)
                    } else {
                        delay
                    };
                    self.quitting = Some((Instant::now(), wait));
                }
                None
            }
        };
        let mut full = Vec::new();
        for slot in self.clients.values_mut() {
            if !slot.stopped
                && let Some(sub) = &mut slot.active
                && !sub.offer(chunk.as_ref())
            {
                full.push(slot);
            }
        }
        self.pool.wake()?;
        if full.is_empty() {
            return Ok(());
        }
        let start = Instant::now();
        while !full.is_empty() {
            let remaining = FULL_GRACE.saturating_sub(start.elapsed());
            if remaining.is_zero() {
                for slot in full {
                    slot.active.as_mut().unwrap().slow = true;
                    slot.stop();
                }
                return self.pool.wake();
            }
            let _ = self.progress.1.recv_timeout(remaining);
            full.retain_mut(|slot| !slot.active.as_mut().unwrap().offer(chunk.as_ref()));
            self.pool.wake()?;
        }
        Ok(())
    }
}
