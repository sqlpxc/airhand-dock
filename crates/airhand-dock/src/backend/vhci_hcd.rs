//! Linux: devices are handed straight to the kernel's `vhci-hcd` virtual host controller.
//!
//! No TCP and no import handshake: a socket pair connects the device's link to the kernel, whose
//! end is passed through `/sys/devices/platform/vhci_hcd.0/attach` (what `usbip attach` does after
//! its handshake). Attaching needs root; unplugging only closes our end of the socket, which the
//! kernel treats as the device going away.

use std::fs;
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::thread;

use crate::backend::{Attached, Backend, BackendKind, BackendStatus};
use crate::error::{Error, ErrorKind, Result};
use crate::usb::{AnyDevice, Speed};
use crate::usbip::DeviceId;
use crate::usbip::link;
use crate::usbip::stream::Stream;

/// `VDEV_ST_NULL`: the port is free.
const PORT_FREE: u32 = 4;
const ROOTS: [&str; 2] = ["/sys/devices/platform/vhci_hcd.0", "/sys/bus/platform/devices/vhci_hcd.0"];
/// A port can be taken by someone else between reading the status and attaching.
const ATTACH_TRIES: usize = 4;

pub(crate) struct VhciHcd {
    root: PathBuf,
}

/// A port line of a vhci `status` file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PortStatus {
    super_speed: bool,
    port: u32,
    state: u32,
}

/// Parses `status` files: `hub port sta spd dev sockfd local_busid` (Linux 4.13+) or
/// `prt sta spd dev sockfd local_busid` (older, high-speed ports only).
fn parse_status(text: &str) -> Vec<PortStatus> {
    text.lines()
        .filter_map(|line| {
            let mut t = line.split_whitespace();
            let first = t.next()?;
            let (super_speed, port) = match first {
                "hs" => (false, t.next()?),
                "ss" => (true, t.next()?),
                port => (false, port),
            };
            Some(PortStatus { super_speed, port: port.parse().ok()?, state: t.next()?.parse().ok()? })
        })
        .collect()
}

fn root() -> Option<PathBuf> {
    ROOTS.iter().map(PathBuf::from).find(|p| p.join("attach").exists())
}

fn writable(path: &Path) -> bool {
    let Ok(c) = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()) else { return false };
    // SAFETY: `c` is a valid NUL-terminated path.
    unsafe { libc::access(c.as_ptr(), libc::W_OK) == 0 }
}

pub(crate) fn probe() -> BackendStatus {
    let kind = BackendKind::VhciHcd;
    let Some(root) = root() else {
        return BackendStatus::unavailable(
            kind,
            ErrorKind::BackendUnavailable,
            "vhci-hcd is not loaded; run `sudo modprobe vhci-hcd`",
        );
    };
    let ports = VhciHcd { root: root.clone() }.ports().unwrap_or_default();
    let free = ports.iter().filter(|p| p.state == PORT_FREE).count();
    let driver = format!("vhci-hcd ({free} of {} ports free)", ports.len());
    if writable(&root.join("attach")) {
        BackendStatus::available(kind, driver)
    } else {
        BackendStatus::unavailable(kind, ErrorKind::PermissionDenied, "attaching through vhci-hcd needs root")
            .with_driver(driver)
    }
}

impl VhciHcd {
    pub(crate) fn new() -> Result<Self> {
        let root = root().ok_or_else(|| {
            Error::new(ErrorKind::BackendUnavailable, "vhci-hcd is not loaded; run `sudo modprobe vhci-hcd`")
        })?;
        Ok(Self { root })
    }

    fn ports(&self) -> io::Result<Vec<PortStatus>> {
        let mut ports = Vec::new();
        for entry in fs::read_dir(&self.root)? {
            let entry = entry?;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name == "status" || name.starts_with("status.") {
                ports.extend(parse_status(&fs::read_to_string(entry.path())?));
            }
        }
        ports.sort_by_key(|p| p.port);
        Ok(ports)
    }

    fn write(&self, file: &str, line: &str) -> io::Result<()> {
        // One write call: sysfs parses exactly what one write delivers.
        fs::OpenOptions::new().write(true).open(self.root.join(file))?.write_all(line.as_bytes())
    }
}

impl Backend for VhciHcd {
    fn kind(&self) -> BackendKind {
        BackendKind::VhciHcd
    }

    fn attach(&self, id: DeviceId, device: &AnyDevice) -> Result<Attached> {
        let speed = device.info().speed();
        let (ours, theirs) = UnixStream::pair().map_err(|e| Error::io("cannot create a socket pair", e))?;
        let stream = Stream::Unix(ours);
        let generation = device
            .0
            .link
            .claim(&stream)?
            .ok_or_else(|| Error::new(ErrorKind::InvalidArgument, "the device is already connected to a host"))?;
        let core = device.0.clone();
        let spawned = thread::Builder::new().name(format!("ahd-vhci-{id}")).stack_size(256 * 1024).spawn(move || {
            // Linux's class drivers do not look at isochronous start frames.
            if let Err(e) = link::serve(&*core, stream, generation, None) {
                log::debug!("vhci-hcd connection ended: {e}");
            }
        });
        if let Err(e) = spawned {
            device.0.link.release(generation);
            return Err(Error::io("cannot start the device thread", e));
        }

        let result = (|| {
            let mut last = None;
            for _ in 0..ATTACH_TRIES {
                let free = self
                    .ports()
                    .map_err(|e| Error::io("cannot read vhci-hcd's port status", e))?
                    .into_iter()
                    .find(|p| p.state == PORT_FREE && p.super_speed == (speed == Speed::Super))
                    .ok_or_else(|| Error::new(ErrorKind::NoFreeSlot, "every vhci-hcd port is in use"))?;
                let line = format!("{} {} {} {}", free.port, theirs.as_raw_fd(), id.devid(), speed as u32);
                match self.write("attach", &line) {
                    Ok(()) => return Ok(free.port),
                    // Taken in the meantime.
                    Err(e) if e.raw_os_error() == Some(libc::EBUSY) => last = Some(e),
                    Err(e) => {
                        let hint = if e.kind() == io::ErrorKind::PermissionDenied {
                            " (attaching through vhci-hcd needs root)"
                        } else {
                            ""
                        };
                        return Err(Error::io(format!("vhci-hcd refused the device{hint}"), e).with_kind(
                            if hint.is_empty() { ErrorKind::AttachFailed } else { ErrorKind::PermissionDenied },
                        ));
                    }
                }
            }
            Err(Error::io("vhci-hcd ports kept being taken", last.unwrap_or_else(|| io::Error::other("busy")))
                .with_kind(ErrorKind::NoFreeSlot))
        })();
        // The kernel holds its own reference to its end now.
        drop(theirs);
        match result {
            Ok(port) => Ok(Attached { port: Some(port), address: None }),
            Err(e) => {
                device.0.link.kick();
                Err(e)
            }
        }
    }

    fn detach(&self, _id: DeviceId, device: &AnyDevice, attached: &Attached) {
        if let Some(port) = attached.port {
            // Without root this fails; closing the socket below detaches the device anyway.
            if let Err(e) = self.write("detach", &port.to_string()) {
                log::debug!("vhci-hcd detach of port {port}: {e}");
            }
        }
        device.0.link.kick();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_both_status_formats() {
        let new = "hub port sta spd dev      sockfd local_busid\n\
                   hs  0000 006 002 00010002 000003 1-2\n\
                   hs  0001 004 000 00000000 000000 0-0\n\
                   ss  0008 004 000 00000000 000000 0-0\n";
        assert_eq!(
            parse_status(new),
            [
                PortStatus { super_speed: false, port: 0, state: 6 },
                PortStatus { super_speed: false, port: 1, state: 4 },
                PortStatus { super_speed: true, port: 8, state: 4 },
            ]
        );
        let old = "prt sta spd dev      sockfd local_busid\n0000 004 000 00000000 000000 0-0\n";
        assert_eq!(parse_status(old), [PortStatus { super_speed: false, port: 0, state: 4 }]);
    }
}
