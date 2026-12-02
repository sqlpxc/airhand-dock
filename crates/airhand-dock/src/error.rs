//! Error type shared by the whole crate.

use std::fmt;
use std::io;

/// Result alias used throughout the crate.
pub type Result<T, E = Error> = std::result::Result<T, E>;

/// What went wrong, independent of the message. Stable: the C ABI and the sidecar protocol map
/// these one to one onto numeric codes, so variants are only ever appended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
#[repr(u16)]
pub enum ErrorKind {
    /// An argument or option was rejected (bad bus id, device already plugged, ...).
    InvalidArgument = 1,
    /// The OS side of USB/IP is missing: usbip-win2 is not installed, or vhci-hcd is not loaded.
    BackendUnavailable = 2,
    /// The OS side is there but speaks a request layout this build does not know,
    /// and no fallback (such as `usbip.exe`) could be used either.
    DriverIncompatible = 3,
    /// The OS refused the operation (for example vhci-hcd's sysfs files need root).
    PermissionDenied = 4,
    /// The OS failed to attach the device.
    AttachFailed = 5,
    /// An operation did not finish in time.
    Timeout = 6,
    /// Any other I/O error.
    Io = 7,
    /// Every device slot of the dock is in use.
    NoFreeSlot = 8,
    /// The dock was closed.
    Closed = 9,
    /// The requested backend does not exist on this platform.
    Unsupported = 10,
}

impl ErrorKind {
    /// Numeric code used by the C ABI and the sidecar protocol.
    pub const fn code(self) -> u16 {
        self as u16
    }

    /// Short, stable, lowercase name (`"backend-unavailable"`, ...).
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InvalidArgument => "invalid-argument",
            Self::BackendUnavailable => "backend-unavailable",
            Self::DriverIncompatible => "driver-incompatible",
            Self::PermissionDenied => "permission-denied",
            Self::AttachFailed => "attach-failed",
            Self::Timeout => "timeout",
            Self::Io => "io",
            Self::NoFreeSlot => "no-free-slot",
            Self::Closed => "closed",
            Self::Unsupported => "unsupported",
        }
    }
}

impl fmt::Display for ErrorKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Error returned by the library: a [`ErrorKind`] plus a human readable message (English).
#[derive(Debug)]
pub struct Error {
    kind: ErrorKind,
    message: String,
    source: Option<io::Error>,
}

impl Error {
    pub(crate) fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self { kind, message: message.into(), source: None }
    }

    pub(crate) fn io(context: impl Into<String>, source: io::Error) -> Self {
        let kind = match source.kind() {
            io::ErrorKind::PermissionDenied => ErrorKind::PermissionDenied,
            io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => ErrorKind::Timeout,
            _ => ErrorKind::Io,
        };
        Self { kind, message: context.into(), source: Some(source) }
    }

    pub(crate) fn with_kind(mut self, kind: ErrorKind) -> Self {
        self.kind = kind;
        self
    }

    /// The category of the error.
    pub fn kind(&self) -> ErrorKind {
        self.kind
    }

    /// The message without the underlying OS error.
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)?;
        if let Some(source) = &self.source {
            write!(f, ": {source}")?;
        }
        Ok(())
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.source.as_ref().map(|e| e as &(dyn std::error::Error + 'static))
    }
}

impl From<io::Error> for Error {
    fn from(source: io::Error) -> Self {
        Self::io("I/O error", source)
    }
}
