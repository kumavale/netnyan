//! The standard library can wait on the input channel only. Check sockets
//! frequently around replies and back off when every connection is quiet.

use std::io;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use super::Client;
pub(super) use std::net::TcpStream as Stream;

const ACTIVE_POLL: Duration = Duration::from_micros(50);
const IDLE_POLL: Duration = Duration::from_millis(2);
const REPLY_WINDOW: Duration = Duration::from_millis(12);

pub(super) struct Wake(mpsc::SyncSender<()>);
pub(super) struct Signal {
    receiver: mpsc::Receiver<()>,
    last_io: Instant,
}

pub(super) fn pair() -> io::Result<(Wake, Signal)> {
    let (sender, receiver) = mpsc::sync_channel(1);
    Ok((
        Wake(sender),
        Signal {
            receiver,
            last_io: Instant::now(),
        },
    ))
}

pub(super) fn stream(socket: Stream) -> Stream {
    socket
}

impl Wake {
    pub fn notify(&self) -> io::Result<()> {
        match self.0.try_send(()) {
            Ok(()) | Err(mpsc::TrySendError::Full(())) => Ok(()),
            Err(mpsc::TrySendError::Disconnected(())) => Err(io::ErrorKind::BrokenPipe.into()),
        }
    }
}

impl Signal {
    pub fn register(&self, _: &mut Stream) -> io::Result<()> {
        Ok(())
    }

    pub fn active(&mut self) {
        self.last_io = Instant::now();
    }

    pub fn wait(&mut self, clients: &[Client], backlog: bool) -> io::Result<()> {
        if clients.is_empty() && !backlog {
            let _ = self.receiver.recv();
        } else {
            let interval = if self.last_io.elapsed() < REPLY_WINDOW {
                ACTIVE_POLL
            } else {
                IDLE_POLL
            };
            let _ = self.receiver.recv_timeout(interval);
        }
        Ok(())
    }
}
