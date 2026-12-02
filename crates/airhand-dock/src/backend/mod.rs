//! OS backends: how a served device gets attached to the local USB stack.
//!
//! | Backend | Platform | How |
//! |---|---|---|
//! | [`UsbipWin2`](BackendKind::UsbipWin2) | Windows | loopback USB/IP server + usbip-win2's kernel driver |
//! | [`VhciHcd`](BackendKind::VhciHcd) | Linux | socket pair handed to the kernel's vhci-hcd (root) |
//! | [`Uinput`](BackendKind::Uinput) | Linux | a USB host in this process, exposing the device through uinput (no root) |
//! | [`Export`](BackendKind::Export) | any | USB/IP server only; attach with `usbip attach` yourself |

mod export;
// Platform-independent parts are tested everywhere.
#[cfg(any(target_os = "linux", test))]
pub(crate) mod uinput;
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
    /// The platform's native backend: [`UsbipWin2`](Self::UsbipWin2) on Windows; on Linux
    /// [`VhciHcd`](Self::VhciHcd) when it can be used (root), otherwise [`Uinput`](Self::Uinput);
    /// [`Export`](Self::Export) elsewhere.
    #[default]
    Auto,
    UsbipWin2,
    VhciHcd,
    /// Linux without root: the dock drives the device itself and exposes it through uinput
    /// (`/dev/uinput` must be writable). Only devices it has a driver for: the Xbox 360 controller.
    Uinput,
    Export,
}

impl BackendKind {
    /// What [`Auto`](Self::Auto) means on this machine right now (on Linux it depends on which
    /// backend can be used, see [`Auto`](Self::Auto)).
    pub fn resolve(self) -> Self {
        match self {
            Self::Auto if cfg!(windows) => Self::UsbipWin2,
            #[cfg(target_os = "linux")]
            Self::Auto => linux_auto().0,
            #[cfg(not(target_os = "linux"))]
            Self::Auto => Self::Export,
            other => other,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::UsbipWin2 => "usbip-win2",
            Self::VhciHcd => "vhci-hcd",
            Self::Uinput => "uinput",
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
            "uinput" => Self::Uinput,
            "export" => Self::Export,
            _ => return Err(Error::new(ErrorKind::InvalidArgument, format!("unknown backend {s:?}"))),
        })
    }
}

/// Result of [`Dock::status`](crate::Dock::status): whether a backend can be used right now.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct BackendStatus {
    pub kind: BackendKind,
    /// A dock with this backend can be opened and devices plugged.
    pub available: bool,
    /// What was found (e.g. `usbip-win2 (0.9.8.1 request layout)`).
    pub driver: Option<String>,
    /// Why it is not available, or what may fail, as a hint for the user (English).
    pub problem: Option<String>,
    /// Why it is not available, as a category a program can act on (for example offer to install
    /// usbip-win2 for [`ErrorKind::BackendUnavailable`], explain permissions for
    /// [`ErrorKind::PermissionDenied`]). `None` when it is available.
    pub reason: Option<ErrorKind>,
}

impl BackendStatus {
    pub(crate) fn available(kind: BackendKind, driver: impl Into<String>) -> Self {
        Self { kind, available: true, driver: Some(driver.into()), problem: None, reason: None }
    }

    pub(crate) fn unavailable(kind: BackendKind, reason: ErrorKind, problem: impl Into<String>) -> Self {
        Self { kind, available: false, driver: None, problem: Some(problem.into()), reason: Some(reason) }
    }

    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(crate) fn with_driver(mut self, driver: impl Into<String>) -> Self {
        self.driver = Some(driver.into());
        self
    }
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
        #[cfg(target_os = "linux")]
        BackendKind::Uinput => Ok(Box::new(uinput::Uinput::new(options)?)),
        other => {
            Err(Error::new(ErrorKind::Unsupported, format!("the {other} backend is not available on this platform")))
        }
    }
}

pub(crate) fn probe(kind: BackendKind) -> BackendStatus {
    #[cfg(target_os = "linux")]
    if kind == BackendKind::Auto {
        return linux_auto().1;
    }
    let kind = kind.resolve();
    match kind {
        #[cfg(windows)]
        BackendKind::UsbipWin2 => usbip_win2::probe(),
        #[cfg(target_os = "linux")]
        BackendKind::VhciHcd => vhci_hcd::probe(),
        #[cfg(target_os = "linux")]
        BackendKind::Uinput => uinput::probe(),
        BackendKind::Export => BackendStatus { kind, available: true, driver: None, problem: None, reason: None },
        _ => BackendStatus::unavailable(
            kind,
            ErrorKind::Unsupported,
            format!("the {kind} backend is not available on this platform"),
        ),
    }
}

/// Linux's [`BackendKind::Auto`]: vhci-hcd when it can be used (the kernel's own driver binds the
/// device), otherwise uinput. When neither can, the status explains both, under uinput: a user
/// can get write access to `/dev/uinput` without running as root.
#[cfg(target_os = "linux")]
fn linux_auto() -> (BackendKind, BackendStatus) {
    let vhci = vhci_hcd::probe();
    if vhci.available {
        return (BackendKind::VhciHcd, vhci);
    }
    let uinput = uinput::probe();
    if uinput.available {
        return (BackendKind::Uinput, uinput);
    }
    let reason = [vhci.reason, uinput.reason]
        .into_iter()
        .flatten()
        .find(|r| *r == ErrorKind::PermissionDenied)
        .or(uinput.reason)
        .unwrap_or(ErrorKind::BackendUnavailable);
    let problem = format!(
        "{}; {}",
        uinput.problem.as_deref().unwrap_or("uinput cannot be used"),
        vhci.problem.as_deref().unwrap_or("vhci-hcd cannot be used")
    );
    let mut status = BackendStatus::unavailable(BackendKind::Uinput, reason, problem);
    status.driver = uinput.driver.or(vhci.driver);
    (BackendKind::Uinput, status)
}
