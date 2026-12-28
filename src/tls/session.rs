use std::io::{self, ErrorKind, Read, Write};
use std::sync::Arc;
use std::task::Poll as InputPoll;
use std::time::{Duration, Instant};

use mio::{Events, Interest, Poll, Token, Waker, net::TcpStream};

use super::{Connection, ConnectionInfo};
use crate::relay::{Chunk, Crlf};
use crate::trace::Observer;
use crate::{Direction, Input, TransferEnd, TransferStats};

const CONTROL_TIMEOUT: Duration = Duration::from_secs(10);

// Only this thread touches the TLS state. A blocked socket write must never
// prevent reading the peer's records or processing a deadline.
pub(super) struct Session {
    pub socket: TcpStream,
    tls: rustls::Connection,
    poll: Poll,
    events: Events,
}

impl Session {
    pub fn handshake(
        socket: std::net::TcpStream,
        tls: rustls::Connection,
        timeout: Option<Duration>,
        alpn: &[Vec<u8>],
    ) -> io::Result<(Self, ConnectionInfo)> {
        socket.set_nonblocking(true)?;
        let mut socket = TcpStream::from_std(socket);
        let poll = Poll::new()?;
        poll.registry().register(
            &mut socket,
            Token(0),
            Interest::READABLE | Interest::WRITABLE,
        )?;
        let mut session = Self {
            socket,
            tls,
            poll,
            events: Events::with_capacity(8),
        };
        let start = Instant::now();
        let limit = timeout.unwrap_or(CONTROL_TIMEOUT);
        while session.tls.is_handshaking() || session.tls.wants_write() {
            if start.elapsed() >= limit {
                return Err(io::Error::new(
                    ErrorKind::TimedOut,
                    "TLS handshake timed out",
                ));
            }
            let mut progress = session.write_records()?;
            if session.tls.is_handshaking() {
                progress |= session.read_records()?;
            }
            if !progress {
                session.wait(Some(limit.saturating_sub(start.elapsed())))?;
            }
        }
        let negotiated = session.tls.alpn_protocol();
        if !alpn.is_empty() && negotiated != Some(alpn[0].as_slice()) {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                "TLS peer did not negotiate the requested ALPN protocol",
            ));
        }
        let version = session.tls.protocol_version().expect("handshake complete");
        let suite = session
            .tls
            .negotiated_cipher_suite()
            .expect("handshake complete")
            .suite();
        let info = ConnectionInfo {
            version: match version {
                rustls::ProtocolVersion::TLSv1_2 => "TLSv1.2".into(),
                rustls::ProtocolVersion::TLSv1_3 => "TLSv1.3".into(),
                _ => format!("{version:?}"),
            },
            // rustls prefixes TLS 1.3 suites with TLS13_ rather than the IANA TLS_.
            cipher_suite: format!("{suite:?}").replacen("TLS13_", "TLS_", 1),
            alpn: negotiated.map(<[u8]>::to_vec),
            handshake_duration: start.elapsed(),
        };
        Ok((session, info))
    }

    fn wait(&mut self, timeout: Option<Duration>) -> io::Result<()> {
        // Readiness can be spurious. Always retry both directions and the
        // input queue until they would block before polling again.
        match self.poll.poll(&mut self.events, timeout) {
            Err(err) if err.kind() == ErrorKind::Interrupted => Ok(()),
            result => result,
        }
    }

    fn write_records(&mut self) -> io::Result<bool> {
        if !self.tls.wants_write() {
            return Ok(false);
        }
        match self.tls.write_tls(&mut self.socket) {
            Ok(0) => Err(ErrorKind::WriteZero.into()),
            Ok(_) => Ok(true),
            Err(err) if err.kind() == ErrorKind::WouldBlock => Ok(false),
            Err(err) if err.kind() == ErrorKind::Interrupted => Ok(true),
            Err(err) => Err(err),
        }
    }

    fn read_records(&mut self) -> io::Result<bool> {
        if !self.tls.wants_read() {
            return Ok(false);
        }
        match self.tls.read_tls(&mut self.socket) {
            Ok(0) => Err(io::Error::new(
                ErrorKind::UnexpectedEof,
                "TCP EOF without TLS close_notify",
            )),
            Ok(_) => match self.tls.process_new_packets() {
                Ok(_) => Ok(true),
                Err(err) => {
                    // Best-effort delivery of the fatal alert. Preserve the TLS error.
                    let _ = self.write_records();
                    Err(io::Error::new(ErrorKind::InvalidData, err))
                }
            },
            Err(err) if err.kind() == ErrorKind::WouldBlock => Ok(false),
            Err(err) if err.kind() == ErrorKind::Interrupted => Ok(true),
            Err(err) => Err(err),
        }
    }

    pub fn close(&mut self, timeout: Option<Duration>) -> io::Result<()> {
        self.tls.send_close_notify();
        let start = Instant::now();
        let limit = timeout.unwrap_or(CONTROL_TIMEOUT);
        while self.tls.wants_write() {
            let left = limit.saturating_sub(start.elapsed());
            if left.is_zero() {
                return Err(io::Error::new(ErrorKind::TimedOut, "TLS close timed out"));
            }
            if !self.write_records()? {
                self.wait(Some(left))?;
            }
        }
        Ok(())
    }
}

// Keep at most one input chunk in flight. Only report a slice to the caller
// after its encrypted records have been flushed to the socket.
struct Upload {
    chunk: Chunk,
    offset: usize,
    queued: usize,
    crlf: Option<Crlf>,
}

impl Upload {
    fn flushed(&mut self, observer: &Observer, stats: &mut TransferStats) {
        if self.queued > 0 {
            let end = self.offset + self.queued;
            observer.emit(Direction::Send, &self.chunk[self.offset..end], None);
            stats.sent += self.queued as u64;
            self.offset = end;
            self.queued = 0;
        }
    }

    fn next(&mut self, input: &mut Input) -> io::Result<InputPoll<Option<&[u8]>>> {
        if self.offset == self.chunk.len() {
            let bytes = match input.try_read()? {
                InputPoll::Pending => return Ok(InputPoll::Pending),
                InputPoll::Ready(None) => return Ok(InputPoll::Ready(None)),
                InputPoll::Ready(Some(bytes)) => bytes,
            };
            if let (Some(crlf), Chunk::Owned(buffer)) = (&mut self.crlf, &mut self.chunk) {
                crlf.encode_into(&bytes, buffer);
            } else {
                self.chunk = bytes;
            }
            self.offset = 0;
        }
        Ok(InputPoll::Ready(Some(&self.chunk[self.offset..])))
    }
}

impl Connection {
    pub(super) fn relay(
        &mut self,
        input: &mut Input,
        mut output: impl Write,
    ) -> io::Result<(TransferStats, TransferEnd)> {
        let session = &mut self.session;
        let waker = Arc::new(Waker::new(session.poll.registry(), Token(1))?);
        input.wake_on_input(&waker);
        let mut stats = TransferStats::default();
        let mut last = Instant::now();
        let mut eof: Option<Instant> = None;
        let mut peer_finished = false;
        let mut upload = Upload {
            crlf: self.options.crlf.then(Crlf::default),
            chunk: Chunk::Owned(Vec::new()),
            offset: 0,
            queued: 0,
        };
        let mut received = [0; 16 * 1024];
        let reason = loop {
            let idle = self
                .options
                .timeout
                .map(|t| t.saturating_sub(last.elapsed()));
            let quit = self
                .options
                .quit_after_eof
                .zip(eof)
                .map(|(t, start)| t.saturating_sub(start.elapsed()));
            if quit == Some(Duration::ZERO) {
                break TransferEnd::EofDeadline;
            }
            if idle == Some(Duration::ZERO) {
                break TransferEnd::IdleTimeout;
            }

            let mut progress = session.write_records()?;
            if progress && upload.queued > 0 {
                last = Instant::now();
                if !session.tls.wants_write() {
                    upload.flushed(&self.observer, &mut stats);
                }
            }
            if !peer_finished {
                progress |= session.read_records()?;
                loop {
                    match session.tls.reader().read(&mut received) {
                        Ok(0) => {
                            peer_finished = true;
                            break;
                        }
                        Ok(n) => {
                            let bytes = &received[..n];
                            self.observer.emit(Direction::Receive, bytes, None);
                            output.write_all(bytes)?;
                            output.flush()?;
                            stats.received += n as u64;
                            last = Instant::now();
                            progress = true;
                        }
                        Err(err) if err.kind() == ErrorKind::WouldBlock => break,
                        Err(err) => return Err(err),
                    }
                }
            }
            if peer_finished
                && (self.finish_on_peer_eof
                    || eof.is_some()
                    || session.tls.protocol_version() == Some(rustls::ProtocolVersion::TLSv1_2))
            {
                break TransferEnd::PeerEof;
            }

            // Drain all queued data before acting on -q0.
            if !session.tls.wants_write() && eof.is_none() {
                match upload.next(input)? {
                    InputPoll::Pending => {}
                    InputPoll::Ready(None) => {
                        if self.shutdown_on_eof || self.options.quit_after_eof.is_some() {
                            session.close(self.options.timeout)?;
                        }
                        eof = Some(Instant::now());
                        continue;
                    }
                    InputPoll::Ready(Some(bytes)) => {
                        upload.queued = session.tls.writer().write(bytes)?;
                        if upload.queued == 0 {
                            return Err(ErrorKind::WriteZero.into());
                        }
                        progress = true;
                    }
                }
            }
            if !progress {
                session.wait(idle.into_iter().chain(quit).min())?;
            }
        };
        if reason == TransferEnd::IdleTimeout {
            stats.timed_out = true;
            // A blocked writer must not extend the idle deadline.
            session.tls.send_close_notify();
            let _ = session.write_records();
        } else {
            session.close(self.options.timeout)?;
        }
        if !session.tls.wants_write() {
            upload.flushed(&self.observer, &mut stats);
        }
        Ok((stats, reason))
    }
}
