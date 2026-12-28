//! Plain broadcast sockets share a small number of duplex workers. Both
//! backends drain the same queues and retry until no socket makes progress.

#[cfg(feature = "mio")]
mod readiness;
#[cfg(not(feature = "mio"))]
mod timed;
#[cfg(feature = "mio")]
use readiness as wait;
#[cfg(not(feature = "mio"))]
use timed as wait;

use std::collections::VecDeque;
use std::io::{self, ErrorKind, Read, Write};
use std::net::Shutdown;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TryRecvError, TrySendError};
use std::task::Poll;
use std::thread;
use std::time::{Duration, Instant};

use super::{BroadcastPeer, Event, Trace};
use crate::relay::Chunk;
use crate::{Connection, Direction, Input, TraceEvent, TransferOptions, TransferStats};

const WORKERS: usize = 2;

struct Handle {
    // Drop the job sender before waking the worker for the last time.
    jobs: mpsc::Sender<Job>,
    wake: wait::Wake,
}

#[derive(Default)]
pub(super) struct Pool {
    workers: Vec<Handle>,
    next: usize,
}

impl Pool {
    pub fn dispatch<'scope>(
        &mut self,
        scope: &'scope thread::Scope<'scope, '_>,
        events: &SyncSender<Event>,
        progress: &SyncSender<()>,
        trace: Option<Arc<Trace>>,
        tcp: Connection,
        peer: BroadcastPeer,
    ) -> io::Result<()> {
        if self.next == self.workers.len() {
            // Jobs are bounded by the listener's connection limit. Coalesce
            // wakeups independently so bulk transfers can't pile up signals.
            let (jobs, inbox) = mpsc::channel();
            let (wake, signal) = wait::pair()?;
            let mut worker = Worker {
                events: events.clone(),
                progress: progress.clone(),
                trace,
                outbox: VecDeque::new(),
            };
            thread::Builder::new().spawn_scoped(scope, move || {
                if let Err(err) = worker.run(inbox, signal) {
                    let _ = worker.events.send(Event::WorkerError(err));
                }
            })?;
            self.workers.push(Handle { jobs, wake });
        }
        let handle = &self.workers[self.next];
        self.next = (self.next + 1) % WORKERS;
        handle
            .jobs
            .send(Job {
                stream: wait::stream(tcp.stream),
                options: tcp.options,
                shutdown_on_eof: tcp.shutdown_on_eof,
                peer: Arc::new(peer),
            })
            .map_err(|_| ErrorKind::BrokenPipe)?;
        handle.wake.notify()
    }

    pub fn wake(&self) -> io::Result<()> {
        for handle in &self.workers {
            handle.wake.notify()?;
        }
        Ok(())
    }
}

struct Job {
    stream: wait::Stream,
    options: TransferOptions,
    shutdown_on_eof: bool,
    peer: Arc<BroadcastPeer>,
}

struct Worker {
    events: SyncSender<Event>,
    progress: SyncSender<()>,
    trace: Option<Arc<Trace>>,
    outbox: VecDeque<Event>,
}

impl Worker {
    fn run(&mut self, jobs: Receiver<Job>, mut signal: wait::Signal) -> io::Result<()> {
        let mut joining = Vec::new();
        let mut clients: Vec<Client> = Vec::new();
        let mut buffer = [0; 16 * 1024];
        loop {
            loop {
                let mut job = match jobs.try_recv() {
                    Ok(job) => job,
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => return Ok(()),
                };
                if let Err(err) = signal.register(&mut job.stream) {
                    self.outbox.push_back(Event::Done(job.peer.id, Err(err)));
                    continue;
                }
                let (start, ready) = mpsc::sync_channel(1);
                self.outbox.push_back(Event::Ready(job.peer.clone(), start));
                joining.push((job, ready));
            }
            // Never block on the coordinator: it may itself be waiting for
            // these sockets to drain. Pause reads while stdout is backed up.
            while let Some(event) = self.outbox.pop_front() {
                match self.events.try_send(event) {
                    Ok(()) => {}
                    Err(TrySendError::Disconnected(_)) => return Ok(()),
                    Err(TrySendError::Full(event)) => {
                        self.outbox.push_front(event);
                        break;
                    }
                }
            }
            // Admission is ordered with input distribution. While waiting
            // for the handshake with the coordinator, serve existing peers.
            let mut index = 0;
            while index < joining.len() {
                match joining[index].1.try_recv() {
                    Ok((input, sent)) => {
                        let (job, _) = joining.swap_remove(index);
                        clients.push(Client::new(job, input, sent));
                    }
                    Err(TryRecvError::Empty) => index += 1,
                    Err(TryRecvError::Disconnected) => {
                        let (job, _) = joining.swap_remove(index);
                        self.outbox.push_back(Event::Done(
                            job.peer.id,
                            Err(ErrorKind::ConnectionAborted.into()),
                        ));
                    }
                }
            }

            let mut active = false;
            let read = self.outbox.is_empty();
            clients.retain_mut(|client| {
                // One bounded read and write per client per turn. Trace
                // callbacks must not take down the rest of this worker.
                let step = catch_unwind(AssertUnwindSafe(|| client.step(self, &mut buffer, read)))
                    .unwrap_or_else(|_| Err(io::Error::other("broadcast worker panicked")));
                let result = match step {
                    Ok(Step::Progress) => {
                        active = true;
                        return true;
                    }
                    Ok(Step::Idle) => return true,
                    Ok(Step::Finished) => {
                        client.stats.sent = client.sent.load(Ordering::Relaxed);
                        Ok(client.stats)
                    }
                    Err(e) => Err(e),
                };
                self.outbox
                    .push_back(Event::Done(client.job.peer.id, result));
                false
            });
            if active {
                signal.active();
                continue;
            }
            if read && !self.outbox.is_empty() {
                continue;
            }
            signal.wait(&clients, !self.outbox.is_empty())?;
        }
    }
}

enum Step {
    Idle,
    Progress,
    Finished,
}

struct Client {
    job: Job,
    sent: Arc<AtomicU64>,
    input: Input,
    pending: Option<Chunk>,
    offset: usize,
    last: Instant,
    stats: TransferStats,
    closed: bool,
}

impl Client {
    fn new(job: Job, input: Input, sent: Arc<AtomicU64>) -> Self {
        Self {
            job,
            sent,
            input,
            pending: None,
            offset: 0,
            last: Instant::now(),
            stats: TransferStats::default(),
            closed: false,
        }
    }

    fn step(&mut self, worker: &mut Worker, buf: &mut [u8], read: bool) -> io::Result<Step> {
        let tcp = &mut self.job;
        if tcp
            .options
            .timeout
            .is_some_and(|limit| self.last.elapsed() >= limit)
        {
            self.stats.timed_out = true;
            return Ok(Step::Finished);
        }
        let mut active = false;
        if read {
            match retry_interrupted(|| tcp.stream.read(buf)) {
                Ok(0) => return Ok(Step::Finished),
                Ok(n) => {
                    let bytes = &buf[..n];
                    if let Some(trace) = &worker.trace {
                        trace(
                            &tcp.peer,
                            TraceEvent {
                                direction: Direction::Receive,
                                bytes,
                                udp_peer: None,
                            },
                        );
                    }
                    worker.outbox.push_back(Event::Output(bytes.to_vec()));
                    self.stats.received += n as u64;
                    active = true;
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                Err(err) => return Err(err),
            }
        }
        if !self.closed && self.pending.is_none() {
            match self.input.try_read()? {
                Poll::Ready(Some(bytes)) => self.pending = Some(bytes),
                Poll::Pending => {}
                Poll::Ready(None) => {
                    if tcp.shutdown_on_eof || tcp.options.quit_after_eof.is_some() {
                        tcp.stream.shutdown(Shutdown::Write)?;
                    }
                    if tcp.options.quit_after_eof == Some(Duration::ZERO) {
                        return Ok(Step::Finished);
                    }
                    self.closed = true;
                }
            }
        }
        if let Some(chunk) = &self.pending {
            let bytes = &chunk[self.offset..];
            match retry_interrupted(|| tcp.stream.write(bytes)) {
                Ok(0) => return Err(ErrorKind::WriteZero.into()),
                Ok(n) => {
                    self.sent.fetch_add(n as u64, Ordering::Relaxed);
                    let _ = worker.progress.try_send(());
                    if let Some(trace) = &worker.trace {
                        trace(
                            &tcp.peer,
                            TraceEvent {
                                direction: Direction::Send,
                                bytes: &bytes[..n],
                                udp_peer: None,
                            },
                        );
                    }
                    if n == bytes.len() {
                        self.pending = None;
                        self.offset = 0;
                    } else {
                        self.offset += n;
                    }
                    active = true;
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                Err(e) => return Err(e),
            }
        }
        if active {
            self.last = Instant::now();
            Ok(Step::Progress)
        } else {
            Ok(Step::Idle)
        }
    }
}

// An interrupted operation may still be ready without a new notification.
fn retry_interrupted(mut op: impl FnMut() -> io::Result<usize>) -> io::Result<usize> {
    loop {
        match op() {
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            result => return result,
        }
    }
}
