//! Print transfer summaries using the application's logger.
// SPDX-License-Identifier: MIT-0

use std::{io, num::NonZeroUsize, time::Duration};

use log::{LevelFilter, Log, Metadata, Record};
use netnyan::UdpEndpoint;

struct Summaries;

impl Log for Summaries {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        metadata.target().starts_with("netnyan::")
    }

    fn log(&self, record: &Record<'_>) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let fields = record.key_values();
        if let (Some(transport), Some(received)) = (
            fields.get("transport".into()),
            fields.get("received".into()),
        ) {
            eprintln!("{transport} received {received} bytes");
        }
    }

    fn flush(&self) {}
}

fn main() -> io::Result<()> {
    log::set_logger(&Summaries).unwrap();
    log::set_max_level(LevelFilter::Debug);

    let timeout = Duration::from_secs(5);
    let mut receiver = UdpEndpoint::bind("127.0.0.1:0")?
        .timeout(timeout)
        .recv_limit(NonZeroUsize::new(1));
    let sender = UdpEndpoint::connect(receiver.local_addr()?)?.timeout(timeout);
    sender.send(b"hello")?;
    receiver.receive(io::sink())?;
    Ok(())
}
