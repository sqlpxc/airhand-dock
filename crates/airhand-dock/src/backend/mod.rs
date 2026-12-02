//! OS backends: how a served device gets attached to the local USB stack.
//!
//! | Backend | Platform | How |
//! |---|---|---|
//! | [`UsbipWin2`](BackendKind::UsbipWin2) | Windows | loopback USB/IP server + usbip-win2's kernel driver |
//! | [`VhciHcd`](BackendKind::VhciHcd) | Linux | socket pair handed to the kernel's vhci-hcd (root) |
//! | [`Export`](BackendKind::Export) | any | USB/IP server only; attach with `usbip attach` yourself |

mod export;
pub(crate) mod usbip_win2;
#[cfg(target_os = "linux")]
mod vhci_hcd;

use std::fmt;
use std::net::SocketAddr;

use crate::dock::DockOptions;
use crate::error::{Error, ErrorKind, Result};
use crate::usb::AnyDevice;
use crate::usbip::DeviceId;

/// Which backend a [`Dock`](crate::Dock) uses.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum BackendKind {
    /// The platform's native backend: [`UsbipWin2`](Self::UsbipWin2) on Windows,
    /// [`VhciHcd`](Self::VhciHcd) on Linux, [`Export`](Self::Export) elsewhere.
    #[default]
    Auto,
    UsbipWin2,
    VhciHcd,
    Export,
}

impl BackendKind {
    /// What [`Auto`](Self::Auto) means on this platform.
    pub fn resolve(self) -> Self {
        match self {
            Self::Auto if cfg!(windows) => Self::UsbipWin2,
            Self::Auto if cfg!(target_os = "linux") => Self::VhciHcd,
            Self::Auto => Self::Export,
            other => other,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::UsbipWin2 => "usbip-win2",
            Self::VhciHcd => "vhci-hcd",
            Self::Export => "export",
        }
    }
}

impl fmt::Display for BackendKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for BackendKind {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        Ok(match s {
            "auto" => Self::Auto,
            "usbip-win2" => Self::UsbipWin2,
            "vhci-hcd" => Self::VhciHcd,
            "export" => Self::Export,
            _ => return Err(Error::new(ErrorKind::InvalidArgument, format!("unknown backend {s:?}"))),
        })
    }
}

/// Result of [`Dock::status`](crate::Dock::status): whether a backend can be used right now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BackendStatus {
    pub kind: BackendKind,
    /// A dock with this backend can be opened and devices plugged.
    pub available: bool,
    /// What was found (e.g. `usbip-win2 (0.9.8.1 request layout)`).
    pub driver: Option<String>,
    /// Why it is not available, or what may fail, as a hint for the user.
    pub problem: Option<String>,
}

/// Where a plugged device ended up.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Attached {
    /// Port on the OS's virtual host controller (usbip-win2's hub port, vhci-hcd's port).
    pub port: Option<u32>,
    /// Address of the USB/IP server exporting the device, for backends that use one.
    pub address: Option<SocketAddr>,
}

/// An OS backend. `attach` must leave the device fully served (its link connected, or exported
/// and waiting for a client) or undo everything it did.
pub(crate) trait Backend: Send + Sync {
    fn kind(&self) -> BackendKind;
    fn attach(&self, id: DeviceId, device: &AnyDevice) -> Result<Attached>;
    /// Detaches and closes the device's connection. Never fails: what cannot be undone is logged.
    fn detach(&self, id: DeviceId, device: &AnyDevice, attached: &Attached);
}

pub(crate) fn open(options: &DockOptions) -> Result<Box<dyn Backend>> {
    match options.backend.resolve() {
        BackendKind::Export => Ok(Box::new(export::Export::new(options)?)),
        #[cfg(windows)]
        BackendKind::UsbipWin2 => Ok(Box::new(usbip_win2::UsbipWin2::new(options)?)),
        #[cfg(target_os = "linux")]
        BackendKind::VhciHcd => Ok(Box::new(vhci_hcd::VhciHcd::new()?)),
        other => {
            Err(Error::new(ErrorKind::Unsupported, format!("the {other} backend is not available on this platform")))
        }
    }
}

pub(crate) fn probe(kind: BackendKind) -> BackendStatus {
    let kind = kind.resolve();
    match kind {
        #[cfg(windows)]
        BackendKind::UsbipWin2 => usbip_win2::probe(),
        #[cfg(target_os = "linux")]
        BackendKind::VhciHcd => vhci_hcd::probe(),
        BackendKind::Export => BackendStatus { kind, available: true, driver: None, problem: None },
        _ => BackendStatus {
            kind,
            available: false,
            driver: None,
            problem: Some(format!("the {kind} backend is not available on this platform")),
        },
    }
}
