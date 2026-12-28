use std::fmt::Display;
use std::io::{self, Write};

use netnyan::{BroadcastEnd, BroadcastServer, BroadcastStats};

use crate::cli::{Config, Verbosity};
use crate::trace::Trace;

fn status(trace: Option<Trace>, message: impl Display) {
    if let Some(trace) = trace {
        trace.status(message);
    } else {
        let _ = writeln!(io::stderr().lock(), "{message}");
    }
}

fn report(stats: BroadcastStats) {
    let _ = writeln!(
        io::stderr().lock(),
        "connections={} rejected={} slow={} discarded={} sent={} received={}",
        stats.connections,
        stats.rejected,
        stats.slow_clients,
        stats.discarded,
        stats.sent,
        stats.received
    );
}

pub fn run(
    mut server: BroadcastServer,
    config: &Config,
    trace: Option<Trace>,
    keep: bool,
) -> io::Result<()> {
    let verbose = config.verbose() || trace.is_some();
    let periodic = config.stats && keep && config.quit_after_eof.is_none();
    if let Some(trace) = trace {
        server = server.trace(move |peer, event| trace.record_for(Some(peer), event));
    }
    if verbose {
        let verbosity = config.verbosity;
        server = server
            .on_connect(move |peer, count| {
                status(trace, format_args!("[{peer}] Connected ({count} active)"));
                #[cfg(feature = "tls")]
                if let Some(info) = &peer.tls {
                    crate::tls::report(info, verbosity, false);
                }
                if verbosity == Verbosity::Debug {
                    crate::debug(format_args!("Subscribed {peer} to server input"));
                }
            })
            .on_reject(move |addr, err| {
                status(trace, format_args!("Rejected {addr}: {err}"));
            });
    }
    server = server.on_disconnect(move |peer, reason, stats| {
        let count = stats.active;
        match reason {
            BroadcastEnd::SlowClient => status(
                trace,
                format_args!("[{peer}] Send queue full, disconnected ({count} active)"),
            ),
            BroadcastEnd::Error(err) => status(
                trace,
                format_args!("[{peer}] Disconnected: {err} ({count} active)"),
            ),
            BroadcastEnd::IdleTimeout if verbose => status(
                trace,
                format_args!("[{peer}] Idle timeout ({count} active)"),
            ),
            _ if verbose => status(
                trace,
                format_args!("[{peer}] Disconnected ({count} active)"),
            ),
            _ => {}
        }
        if periodic && count == 0 {
            report(stats);
        }
    });
    let stats = if config.detach {
        server.receive(io::stdout())?
    } else {
        server.serve(io::stdin(), io::stdout())?
    };
    if config.stats && !periodic {
        report(stats);
    }
    Ok(())
}
