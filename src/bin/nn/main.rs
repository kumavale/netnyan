mod broadcast;
mod cli;
#[cfg(feature = "tls")]
mod tls;
mod trace;

use std::fmt::Display;
use std::io::{self, ErrorKind, IsTerminal, Read, Write};
use std::net::SocketAddr;
use std::{env, process::ExitCode};

use netnyan::{
    Client, Connection, Input, Listener, TransferEnd, TransferOptions, TransferStats, UdpEndpoint,
};

use cli::{Config, Mode, Verbosity};
use trace::Trace;

fn main() -> ExitCode {
    let args = env::args_os()
        .skip(1)
        .map(|arg| {
            arg.into_string()
                .map_err(|_| "arguments must be UTF-8".to_owned())
        })
        .collect::<Result<Vec<_>, _>>();

    let result = match args.and_then(|args| cli::parse(args.iter().map(String::as_str))) {
        Ok(cli::Command::Help) => cli::write_help(io::stdout().lock()),
        Ok(cli::Command::Version) => writeln!(
            io::stdout().lock(),
            "netnyan v{} =^..^=",
            env!("CARGO_PKG_VERSION")
        ),
        Ok(cli::Command::Run(config)) => run(config),
        Err(error) => {
            diagnostic(format_args!("nn: {error}\nTry 'nn --help' for usage."));
            return ExitCode::from(2);
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            diagnostic(format_args!("nn: {error}"));
            ExitCode::FAILURE
        }
    }
}

// A closed diagnostics pipe must not interrupt a transfer or change its exit code.
fn diagnostic(message: impl Display) {
    let _ = writeln!(io::stderr().lock(), "{message}");
}

fn debug(message: impl Display) {
    diagnostic(format_args!("nn: debug: {message}"));
}

fn open<T>(config: &Config, mut attempt: impl FnMut(SocketAddr) -> io::Result<T>) -> io::Result<T> {
    let diagnostics = config.verbosity == Verbosity::Debug;
    let addresses = config.addresses().inspect_err(|_| {
        if diagnostics {
            debug(format_args!(
                "Could not resolve {:?} ({:?})",
                config.host, config.family
            ));
        }
    })?;
    if diagnostics {
        debug(format_args!("Resolved {:?} to {addresses:?}", config.host));
        if let Some(limit) = config.timeout {
            debug(format_args!("Timeout set to {limit:?}"));
        }
    }
    let action = match (&config.mode, config.udp) {
        (Mode::Connect { .. }, false) => "Connecting to TCP",
        (Mode::Connect { .. }, true) => "Selecting UDP peer",
        (Mode::Listen { .. }, false) => "Binding TCP to",
        (Mode::Listen { .. }, true) => "Binding UDP to",
    };
    // Log intermediate failures here. The caller reports the final error.
    let mut addresses = addresses.into_iter().peekable();
    while let Some(address) = addresses.next() {
        if diagnostics {
            debug(format_args!("{action} {address}"));
        }
        match attempt(address) {
            Err(err) if addresses.peek().is_some() => {
                if diagnostics {
                    debug(format_args!("{address} failed ({:?}): {err}", err.kind()));
                }
            }
            result => return result,
        }
    }
    Err(ErrorKind::AddrNotAvailable.into())
}

enum Stream {
    Tcp(Connection),
    #[cfg(feature = "tls")]
    Tls(Box<netnyan::tls::Connection>),
}

fn run(config: Config) -> io::Result<()> {
    let trace = config.trace.map(Trace::new);
    let options = TransferOptions::new()
        .timeout(config.timeout)
        .crlf(config.crlf)
        .quit_after_eof(config.quit_after_eof);
    if config.udp {
        return run_udp(&config, options, trace);
    }
    #[cfg(feature = "tls")]
    let tls = config.tls.as_ref().map(tls::Settings::load).transpose()?;
    let prepare = |mut connection: Connection| -> io::Result<Stream> {
        if let Some(trace) = trace {
            connection = connection.trace(move |event| trace.record(event));
        }
        if config.verbosity == Verbosity::Debug {
            let encrypted = config.tls.is_some();
            connection = connection.on_finish(move |reason| debug_end(reason, trace, encrypted));
        }
        #[cfg(feature = "tls")]
        if let Some(settings) = &tls {
            return settings
                .handshake(connection, config.verbosity)
                .map(Box::new)
                .map(Stream::Tls);
        }
        Ok(Stream::Tcp(connection))
    };
    let shutdown = config.shutdown && !config.detach;
    let mut input = None;
    match config.mode {
        Mode::Connect { zero } => {
            let client = Client::new()
                .with_options(options)
                .shutdown_on_eof(shutdown);
            let connection = open(&config, |address| client.connect(address))?;
            let peer = connection.peer_addr()?;
            let connection = prepare(connection)?;
            let connected = || {
                if let Some(trace) = trace {
                    trace.status(format_args!("Connected to {peer}"));
                } else if config.verbose() || zero {
                    diagnostic(format_args!("Connection to {peer} succeeded!"));
                }
            };
            if zero {
                #[cfg(feature = "tls")]
                if let Stream::Tls(tls) = connection {
                    tls.close()?;
                }
                connected();
                if config.verbosity == Verbosity::Debug {
                    debug(if config.tls.is_some() {
                        "TLS connection check complete (-z)"
                    } else {
                        "TCP connection check complete (-z)"
                    });
                }
                report(&config, trace, TransferStats::default());
                return Ok(());
            }
            connected();
            transfer(&config, connection, &mut input, trace)
        }
        Mode::Listen { keep } => {
            let listener = open(&config, Listener::bind)?
                .with_options(options)
                .shutdown_on_eof(shutdown);
            if config.verbose() || trace.is_some() {
                listening(listener.local_addr()?);
            }
            if let Some(limit) = config.broadcast {
                let server = listener.into_broadcast().max_clients(limit).keep_open(keep);
                #[cfg(feature = "tls")]
                let server = match tls {
                    Some(tls::Settings::Server(identity)) => server.tls(identity),
                    Some(tls::Settings::Client(..)) => unreachable!("validated TLS listener"),
                    None => server,
                };
                return broadcast::run(server, &config, trace, keep);
            }
            loop {
                let connection = listener.accept()?;
                let peer = connection.peer_addr()?;
                let connection = match prepare(connection) {
                    Ok(connection) => connection,
                    Err(err) if keep => {
                        if config.verbose() || trace.is_some() {
                            diagnostic(format_args!("nn: {peer}: {err}"));
                        }
                        continue;
                    }
                    Err(err) => return Err(err),
                };
                if let Some(trace) = trace {
                    trace.status(format_args!("Connection received from {peer}"));
                } else if config.verbose() {
                    diagnostic(format_args!("Connection received from {peer}"));
                }
                if !keep {
                    drop(listener);
                    return transfer(&config, connection, &mut input, trace);
                }
                if let Err(err) = transfer(&config, connection, &mut input, trace) {
                    let err = match err.kind() {
                        ErrorKind::ConnectionReset | ErrorKind::ConnectionAborted => err,
                        ErrorKind::UnexpectedEof | ErrorKind::InvalidData
                            if config.tls.is_some() =>
                        {
                            err
                        }
                        // Blocking TCP writes with -w report either error, depending on the OS.
                        ErrorKind::WouldBlock | ErrorKind::TimedOut
                            if config.tls.is_none() && config.timeout.is_some() =>
                        {
                            io::Error::new(ErrorKind::TimedOut, "TCP write timed out")
                        }
                        _ => return Err(err),
                    };
                    if config.verbose() || trace.is_some() {
                        diagnostic(format_args!("nn: {peer}: {err}"));
                    }
                }
            }
        }
    }
}

fn listening(addr: SocketAddr) {
    diagnostic(format_args!("Listening on {} {}", addr.ip(), addr.port()));
}

// Stdout is line buffered. An embedded LF can split a datagram into two
// writes before the relay flushes it. Bypass that buffer for redirected
// output, keeping the normal console handling and a fallback if dup fails.
fn udp_output() -> Box<dyn Write + Send> {
    let stdout = io::stdout();
    if !stdout.is_terminal() {
        #[cfg(unix)]
        {
            use std::os::fd::AsFd;
            if let Ok(fd) = stdout.as_fd().try_clone_to_owned() {
                return Box::new(std::fs::File::from(fd));
            }
        }
        #[cfg(windows)]
        {
            use std::os::windows::io::AsHandle;
            if let Ok(handle) = stdout.as_handle().try_clone_to_owned() {
                return Box::new(std::fs::File::from(handle));
            }
        }
    }
    Box::new(stdout)
}

fn run_udp(config: &Config, options: TransferOptions, trace: Option<Trace>) -> io::Result<()> {
    let mut endpoint = match config.mode {
        Mode::Connect { .. } => open(config, UdpEndpoint::connect)?,
        Mode::Listen { .. } => open(config, UdpEndpoint::bind)?,
    };
    if let Some(trace) = trace {
        endpoint = endpoint.trace(move |event| trace.record(event));
    }
    if config.verbosity == Verbosity::Debug {
        endpoint = endpoint.on_finish(move |reason| debug_end(reason, trace, false));
    }
    if let Mode::Listen { keep } = config.mode {
        if config.verbose() || trace.is_some() {
            listening(endpoint.local_addr()?);
        }
        if !keep {
            // Like TCP accept, waiting for the first sender is outside -w.
            endpoint.select_peer()?;
        }
    }
    let mut endpoint = endpoint.with_options(options).recv_limit(config.recv_limit);
    let mut output = udp_output();
    let Some(peer) = endpoint.peer_addr() else {
        // Multiple senders share the output. Never guess a reply address.
        loop {
            let stats = endpoint.receive(&mut output)?;
            report(config, trace, stats);
        }
    };
    if let Some(trace) = trace {
        trace.status(format_args!("UDP peer: {peer}"));
    } else if config.verbose() {
        diagnostic(format_args!("UDP peer: {peer}"));
    }
    let stats = if config.detach {
        endpoint.receive(output)?
    } else {
        endpoint.transfer_background(io::stdin(), output)?
    };
    report(config, trace, stats);
    Ok(())
}

// A local pipe can report the same errors as a disconnected or stalled peer.
// Keep its error message, but never let -k mistake it for a socket error.
struct LocalIo<T>(T);

fn local_error(err: io::Error) -> io::Error {
    if err.kind() == ErrorKind::Interrupted {
        err // Allow the usual read/write retry.
    } else {
        io::Error::other(err)
    }
}

impl<R: Read> Read for LocalIo<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read(buf).map_err(local_error)
    }
}

impl<W: Write> Write for LocalIo<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.write(buf).map_err(local_error)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush().map_err(local_error)
    }
}

fn transfer(
    config: &Config,
    connection: Stream,
    input: &mut Option<Input>,
    trace: Option<Trace>,
) -> io::Result<()> {
    // Start reading only after the handshake. Reuse blocked reads across -k sessions.
    let input = match input {
        Some(input) => input,
        None if config.detach => input.insert(Input::empty()),
        None => input.insert(Input::background(LocalIo(io::stdin())).map_err(local_error)?),
    };
    let output = LocalIo(io::stdout());
    let stats = match connection {
        Stream::Tcp(tcp) => tcp.transfer_from(input, output)?,
        #[cfg(feature = "tls")]
        Stream::Tls(tls) => tls.transfer_from(input, output)?,
    };
    report(config, trace, stats);
    Ok(())
}

fn debug_end(reason: TransferEnd, trace: Option<Trace>, encrypted: bool) {
    let message = match reason {
        TransferEnd::PeerEof if encrypted => "Disconnected (TLS close_notify)",
        TransferEnd::PeerEof => "Disconnected (TCP peer EOF)",
        TransferEnd::ReceiveLimit => "UDP receive limit reached",
        TransferEnd::IdleTimeout => "Idle timeout",
        TransferEnd::EofDeadline => "Input EOF deadline reached",
        _ => "Transfer complete",
    };
    if let Some(trace) = trace {
        trace.status(message);
    } else {
        debug(message);
    }
}

fn report(config: &Config, trace: Option<Trace>, stats: TransferStats) {
    if let Some(trace) = trace
        && config.verbosity != Verbosity::Debug
    {
        trace.status(if stats.timed_out {
            "Idle timeout"
        } else if config.udp {
            "UDP transfer complete"
        } else {
            "Disconnected"
        });
    }
    if config.stats {
        diagnostic(format_args!(
            "sent={} received={}",
            stats.sent, stats.received
        ));
    }
}
