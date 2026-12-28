//! One poller per worker. Any readiness event resumes the fair round-robin
//! loop, which drains both directions before waiting again.

use std::io;
use std::sync::Arc;
use std::time::Duration;

pub(super) use mio::net::TcpStream as Stream;
use mio::{Events, Interest, Poll, Token, Waker};

use super::Client;

pub(super) struct Wake(Arc<Waker>);
pub(super) struct Signal {
    poll: Poll,
    events: Events,
    // Keep the final wake live until the worker observes the closed job queue.
    _waker: Arc<Waker>,
}

pub(super) fn pair() -> io::Result<(Wake, Signal)> {
    let poll = Poll::new()?;
    let waker = Arc::new(Waker::new(poll.registry(), Token(0))?);
    Ok((
        Wake(waker.clone()),
        Signal {
            poll,
            events: Events::with_capacity(32),
            _waker: waker,
        },
    ))
}

pub(super) fn stream(socket: std::net::TcpStream) -> Stream {
    Stream::from_std(socket)
}

impl Wake {
    pub fn notify(&self) -> io::Result<()> {
        self.0.wake()
    }
}

impl Drop for Wake {
    fn drop(&mut self) {
        let _ = self.notify();
    }
}

impl Signal {
    pub fn register(&self, socket: &mut Stream) -> io::Result<()> {
        self.poll
            .registry()
            .register(socket, Token(1), Interest::READABLE | Interest::WRITABLE)
    }

    pub fn active(&mut self) {}

    pub fn wait(&mut self, clients: &[Client], backlog: bool) -> io::Result<()> {
        // Free space in the coordinator's bounded output queue has no
        // socket event. Retry a pending notification even on a quiet socket.
        let retry = backlog.then_some(Duration::from_millis(1));
        let timeout = clients
            .iter()
            .filter_map(|client| {
                client
                    .job
                    .options
                    .timeout
                    .map(|t| t.saturating_sub(client.last.elapsed()))
            })
            .chain(retry)
            .min();
        match self.poll.poll(&mut self.events, timeout) {
            Err(err) if err.kind() == io::ErrorKind::Interrupted => Ok(()),
            result => result,
        }
    }
}
