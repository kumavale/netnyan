use std::io::{self, ErrorKind, Read};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, mpsc::SyncSender};
use std::thread;

use super::Event;
#[cfg(feature = "tls")]
pub(super) use encrypted::run;

pub(super) fn start_input(
    mut input: impl Read + Send + 'static,
    events: SyncSender<Event>,
) -> io::Result<()> {
    thread::Builder::new().spawn(move || {
        let end = catch_unwind(AssertUnwindSafe(|| {
            let mut buffer = vec![0; 64 * 1024];
            loop {
                match input.read(&mut buffer) {
                    Ok(0) => return Ok(None),
                    Ok(n) => {
                        let bytes = Arc::from(&buffer[..n]);
                        if events.send(Event::Input(Ok(Some(bytes)))).is_err() {
                            return Ok(None);
                        }
                    }
                    Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                    Err(err) => return Err(err),
                }
            }
        }))
        .unwrap_or_else(|_| Err(io::Error::other("input reader panicked")));
        let _ = events.send(Event::Input(end));
    })?;
    Ok(())
}

#[cfg(feature = "tls")]
mod encrypted {
    use super::*;
    use std::io::Write;
    use std::net::SocketAddr;
    use std::sync::atomic::Ordering;
    use std::sync::mpsc;

    use super::super::{BroadcastPeer, BroadcastServer};
    use crate::{Connection, Direction, TraceEvent, TransferStats};

    // The controller owns stdout. All peers share this bounded FIFO, so local
    // output errors stop the entire broadcast and chunks cannot interleave.
    struct Output<'a>(&'a SyncSender<Event>);

    impl Write for Output<'_> {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0
                .send(Event::Output(bytes.to_vec()))
                .map_err(|_| ErrorKind::BrokenPipe)?;
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    pub(in crate::broadcast) fn run(
        server: &BroadcastServer,
        tcp: Connection,
        id: u64,
        addr: SocketAddr,
        tx: SyncSender<Event>,
        progress: SyncSender<()>,
    ) {
        // A panic in a user-supplied trace must also release this client's slot.
        let result = catch_unwind(AssertUnwindSafe(|| {
            transfer(server, tcp, id, addr, &tx, progress)
        }))
        .unwrap_or_else(|_| Err(io::Error::other("broadcast worker panicked")));
        let _ = tx.send(Event::Done(id, result));
    }

    fn transfer(
        server: &BroadcastServer,
        tcp: Connection,
        id: u64,
        addr: SocketAddr,
        tx: &SyncSender<Event>,
        progress: SyncSender<()>,
    ) -> io::Result<TransferStats> {
        let identity = server.tls.as_ref().expect("TLS listener");
        let tls = tcp
            .into_tls_server(identity)
            .map_err(|err| io::Error::new(err.kind(), format!("TLS handshake failed: {err}")))?;
        let peer = Arc::new(BroadcastPeer {
            id,
            addr,
            tls: Some(tls.info().clone()),
        });
        // Admission is serialized with distributing input. Wait until the
        // coordinator has registered this peer before reporting any traffic.
        let (start, ready) = mpsc::sync_channel(1);
        tx.send(Event::Ready(peer.clone(), start))
            .map_err(|_| ErrorKind::BrokenPipe)?;
        let (mut input, sent) = ready.recv().map_err(|_| ErrorKind::BrokenPipe)?;
        let trace = server.trace.clone();
        let observe = move |event: TraceEvent<'_>| {
            if event.direction == Direction::Send {
                sent.fetch_add(event.bytes.len() as u64, Ordering::Relaxed);
                let _ = progress.try_send(());
            }
            if let Some(trace) = &trace {
                trace(&peer, event);
            }
        };
        tls.trace(observe).transfer_from(&mut input, Output(tx))
    }
}
