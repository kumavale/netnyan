use std::fmt::Display;
use std::io::{self, BufWriter, Write};
use std::time::Instant;

use netnyan::{BroadcastPeer, Direction, TraceEvent};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Text,
    Hex,
}

#[derive(Clone, Copy)]
pub struct Trace {
    start: Instant,
    format: Format,
}

impl Trace {
    pub fn new(format: Format) -> Self {
        Self {
            start: Instant::now(),
            format,
        }
    }

    pub fn status(self, message: impl Display) {
        let mut log = io::stderr().lock();
        let _ = writeln!(
            log,
            "[+{:.3}s] {message}",
            self.start.elapsed().as_secs_f64()
        );
    }

    pub fn record(self, event: TraceEvent<'_>) {
        self.record_for(None, event);
    }

    pub fn record_for(self, peer: Option<&BroadcastPeer>, event: TraceEvent<'_>) {
        // Keep concurrent TX/RX records intact, even for multi-line hex dumps.
        // A closed diagnostics pipe should not interrupt the transfer.
        let mut log = BufWriter::new(io::stderr().lock());
        let _ = self.write_event(&mut log, peer, event);
    }

    fn write_event(
        self,
        out: &mut impl Write,
        peer: Option<&BroadcastPeer>,
        event: TraceEvent<'_>,
    ) -> io::Result<()> {
        let direction = match event.direction {
            Direction::Send => "→ TX",
            Direction::Receive => "← RX",
        };
        let elapsed = self.start.elapsed().as_secs_f64();
        write!(out, "[+{elapsed:.3}s] ")?;
        if let Some(peer) = peer {
            write!(out, "[{peer}] ")?;
        }
        write!(out, "{direction} {:>5} B", event.bytes.len())?;
        if let Some(peer) = event.udp_peer {
            write!(out, "  {peer}")?;
        }
        match self.format {
            Format::Text => write_text(out, event.bytes),
            Format::Hex => write_hex(out, event.bytes),
        }
    }
}

fn write_text(out: &mut impl Write, bytes: &[u8]) -> io::Result<()> {
    write!(out, "  \"")?;
    for chunk in bytes.utf8_chunks() {
        for ch in chunk.valid().chars() {
            write!(out, "{}", ch.escape_debug())?;
        }
        for byte in chunk.invalid() {
            write!(out, "\\x{byte:02x}")?;
        }
    }
    writeln!(out, "\"")
}

fn write_hex(out: &mut impl Write, bytes: &[u8]) -> io::Result<()> {
    writeln!(out)?;
    for (row, chunk) in bytes.chunks(16).enumerate() {
        write!(out, "  {:08x}  ", row * 16)?;
        for byte in chunk {
            write!(out, "{byte:02x} ")?;
        }
        write!(out, "{:width$} |", "", width = (16 - chunk.len()) * 3)?;
        for &byte in chunk {
            let ch = if byte.is_ascii_graphic() || byte == b' ' {
                char::from(byte)
            } else {
                '.'
            };
            write!(out, "{ch}")?;
        }
        writeln!(out, "|")?;
    }
    Ok(())
}
