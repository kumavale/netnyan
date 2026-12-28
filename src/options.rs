use std::io;
use std::time::Duration;

/// Settings shared by TCP and UDP. Defaults leave bytes unchanged and set no
/// deadlines. Copy these settings to multiple connections or endpoints.
///
/// ```
/// use netnyan::{Client, Listener, TransferOptions};
/// use std::time::Duration;
///
/// # fn main() -> std::io::Result<()> {
/// let options = TransferOptions::new().timeout(Duration::from_secs(5));
/// let listener = Listener::bind(("127.0.0.1", 0))?.with_options(options);
/// let client = Client::new().with_options(options).shutdown_on_eof(true);
/// let connection = client.connect(listener.local_addr()?)?;
/// assert_eq!(listener.accept()?.peer_addr()?, connection.local_addr()?);
/// # Ok(())
/// # }
/// ```
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
#[must_use]
pub struct TransferOptions {
    pub(crate) timeout: Option<Duration>,
    pub(crate) quit_after_eof: Option<Duration>,
    pub(crate) crlf: bool,
}

impl TransferOptions {
    /// Create the default settings.
    pub fn new() -> Self {
        Self::default()
    }

    /// Limit inactivity during transfers, each TCP connection attempt and
    /// individual UDP socket operations. Pass `None` to remove the limit.
    /// A timeout must be positive. DNS and TCP accept are outside this limit.
    pub fn timeout(mut self, timeout: impl Into<Option<Duration>>) -> Self {
        self.timeout = timeout.into();
        self
    }

    /// Limit how long to receive after input EOF, even if replies keep arriving.
    /// For TCP this also closes the write half at EOF. Zero ends the transfer
    /// immediately at EOF. Pass `None` to remove this deadline.
    pub fn quit_after_eof(mut self, delay: impl Into<Option<Duration>>) -> Self {
        self.quit_after_eof = delay.into();
        self
    }

    /// Convert outgoing LF to CRLF in stream transfers, preserving existing
    /// CRLF pairs. Individual UDP datagrams are unchanged.
    pub fn crlf(mut self, enabled: bool) -> Self {
        self.crlf = enabled;
        self
    }

    /// Check the settings without performing I/O. Operations also check them
    /// automatically and report a zero timeout as [`io::ErrorKind::InvalidInput`].
    pub fn validate(&self) -> io::Result<()> {
        if self.timeout == Some(Duration::ZERO) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "timeout must be positive",
            ));
        }
        Ok(())
    }
}
