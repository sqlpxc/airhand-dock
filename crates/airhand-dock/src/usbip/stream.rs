//! The byte stream a USB/IP connection runs over: TCP (usbip-win2, manual attach) or, on Linux,
//! one end of a socket pair whose other end belongs to vhci-hcd.

use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpStream};
#[cfg(unix)]
use std::os::unix::net::UnixStream;
use std::time::Duration;

#[derive(Debug)]
pub(crate) enum Stream {
    Tcp(TcpStream),
    #[cfg(unix)]
    Unix(UnixStream),
}

impl Stream {
    pub(crate) fn try_clone(&self) -> io::Result<Self> {
        Ok(match self {
            Self::Tcp(s) => Self::Tcp(s.try_clone()?),
            #[cfg(unix)]
            Self::Unix(s) => Self::Unix(s.try_clone()?),
        })
    }

    /// Ends both directions; a thread blocked reading the stream (through any clone) wakes up.
    pub(crate) fn shutdown(&self) {
        let _ = match self {
            Self::Tcp(s) => s.shutdown(Shutdown::Both),
            #[cfg(unix)]
            Self::Unix(s) => s.shutdown(Shutdown::Both),
        };
    }

    pub(crate) fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        match self {
            Self::Tcp(s) => s.set_read_timeout(timeout),
            #[cfg(unix)]
            Self::Unix(s) => s.set_read_timeout(timeout),
        }
    }

    pub(crate) fn set_write_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        match self {
            Self::Tcp(s) => s.set_write_timeout(timeout),
            #[cfg(unix)]
            Self::Unix(s) => s.set_write_timeout(timeout),
        }
    }

    /// Replies are small and must leave at once: no Nagle delay.
    pub(crate) fn set_nodelay(&self) -> io::Result<()> {
        match self {
            Self::Tcp(s) => s.set_nodelay(true),
            #[cfg(unix)]
            Self::Unix(_) => Ok(()),
        }
    }

    /// Something that interrupts a read blocked on this very stream (not on a clone).
    pub(crate) fn read_waker(&self) -> ReadWaker {
        match self {
            #[cfg(windows)]
            Self::Tcp(s) => ReadWaker(Some(std::os::windows::io::AsRawSocket::as_raw_socket(s))),
            #[cfg(not(windows))]
            Self::Tcp(_) => ReadWaker(None),
            #[cfg(unix)]
            Self::Unix(_) => ReadWaker(None),
        }
    }
}

/// Interrupts a thread blocked reading a stream.
///
/// On Unix, shutting a socket down already wakes its readers. Windows does not: a `recv` blocked
/// on the socket keeps waiting until the peer closes, so the reader's own handle is kept and its
/// pending receive cancelled with `CancelIoEx`.
///
/// The owner must stop using a waker before the stream it came from is closed (the handle value
/// could be reused); the link clears it when the connection is released, before the reader drops
/// its stream.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct ReadWaker(#[cfg_attr(not(windows), allow(dead_code))] Option<u64>);

impl ReadWaker {
    pub(crate) fn wake(self) {
        #[cfg(windows)]
        if let Some(socket) = self.0 {
            // SAFETY: the socket is open (see the type's contract); cancelling I/O has no other effect.
            unsafe {
                windows_sys::Win32::System::IO::CancelIoEx(
                    socket as usize as windows_sys::Win32::Foundation::HANDLE,
                    std::ptr::null(),
                )
            };
        }
    }
}

impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Tcp(s) => s.read(buf),
            #[cfg(unix)]
            Self::Unix(s) => s.read(buf),
        }
    }
}

impl Write for &Stream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match *self {
            Stream::Tcp(s) => (&*s).write(buf),
            #[cfg(unix)]
            Stream::Unix(s) => (&*s).write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
