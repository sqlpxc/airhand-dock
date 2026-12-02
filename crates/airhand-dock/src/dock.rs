//! [`Dock`]: plugs virtual devices into the OS through a backend.

use std::collections::HashSet;
use std::fmt;
use std::hash::BuildHasher;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use crate::backend::{self, Attached, Backend, BackendKind, BackendStatus};
use crate::error::{Error, ErrorKind, Result};
use crate::usb::{AnyDevice, Pluggable};
use crate::usbip::DeviceId;

/// How a [`Dock`] is set up. `Default` suits almost every use.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct DockOptions {
    /// Which backend to use; [`BackendKind::Auto`] picks the platform's native one.
    pub backend: BackendKind,
    /// How long attaching one device may take before [`Dock::plug`] gives up.
    pub attach_timeout: Duration,
    /// Address of the USB/IP server. Export backend: defaults to `127.0.0.1:3240`. usbip-win2:
    /// defaults to a loopback port in 47240-47255 (or any free one).
    pub listen: Option<SocketAddr>,
    /// usbip-win2: receive through WSK event callbacks ("low latency") instead of a receive
    /// thread per device ("zero copy"). Lower latency for the small transfers input devices use.
    /// Ignored by releases before 0.9.8.0.
    pub low_latency: bool,
    /// usbip-win2: only the kernel driver's own connection may import devices, so other local
    /// programs cannot connect to the loopback server and read them.
    pub restrict_importers: bool,
    /// Most devices plugged at once (1-255).
    pub max_devices: u8,
}

impl Default for DockOptions {
    fn default() -> Self {
        Self {
            backend: BackendKind::Auto,
            attach_timeout: Duration::from_secs(10),
            listen: None,
            low_latency: true,
            restrict_importers: true,
            max_devices: 16,
        }
    }
}

impl DockOptions {
    pub fn backend(mut self, backend: BackendKind) -> Self {
        self.backend = backend;
        self
    }

    pub fn attach_timeout(mut self, timeout: Duration) -> Self {
        self.attach_timeout = timeout;
        self
    }

    pub fn listen(mut self, addr: SocketAddr) -> Self {
        self.listen = Some(addr);
        self
    }

    pub fn low_latency(mut self, on: bool) -> Self {
        self.low_latency = on;
        self
    }

    pub fn restrict_importers(mut self, on: bool) -> Self {
        self.restrict_importers = on;
        self
    }

    pub fn max_devices(mut self, n: u8) -> Self {
        self.max_devices = n.max(1);
        self
    }
}

/// How long [`Plugged`] waits for the host to let go of an unplugged device.
const UNPLUG_WAIT: Duration = Duration::from_secs(2);

struct Slots {
    used: Vec<bool>,
    /// Devices currently plugged (by address), so one cannot be plugged twice.
    devices: HashSet<usize>,
}

struct Shared {
    backend: Box<dyn Backend>,
    /// USB/IP bus number of this dock, random per dock so that re-attach attempts a USB/IP
    /// client keeps for an earlier dock never match a device of this one.
    bus: u16,
    slots: Mutex<Slots>,
}

impl Shared {
    fn slots(&self) -> std::sync::MutexGuard<'_, Slots> {
        self.slots.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Plugs virtual devices into the OS. Cheap to clone; clones share the backend.
///
/// The backend stays open while the dock or any [`Plugged`] device from it is alive.
#[derive(Clone)]
pub struct Dock {
    shared: Arc<Shared>,
}

impl Dock {
    /// A dock with the platform's native backend and default options.
    pub fn new() -> Result<Self> {
        Self::with_options(DockOptions::default())
    }

    pub fn with_options(options: DockOptions) -> Result<Self> {
        let backend = backend::open(&options)?;
        // 1000-60999: plausible bus numbers, and no clash with a fixed scheme like "1-1".
        let bus = 1000 + (std::collections::hash_map::RandomState::new().hash_one(std::process::id()) % 60000) as u16;
        log::debug!("dock on bus {bus} with the {} backend", backend.kind());
        Ok(Self {
            shared: Arc::new(Shared {
                backend,
                bus,
                slots: Mutex::new(Slots {
                    used: vec![false; usize::from(options.max_devices.max(1))],
                    devices: HashSet::new(),
                }),
            }),
        })
    }

    /// Whether `backend` can be used on this machine right now (no side effects).
    pub fn status(backend: BackendKind) -> BackendStatus {
        backend::probe(backend)
    }

    pub fn backend(&self) -> BackendKind {
        self.shared.backend.kind()
    }

    /// Plugs `device` in. Blocks until the OS has the device (for the export backend: until it
    /// is offered). The device stays plugged until the returned handle is dropped or
    /// [`Plugged::unplug`] is called.
    pub fn plug(&self, device: &impl Pluggable) -> Result<Plugged> {
        let device = device.as_any_device();
        let key = Arc::as_ptr(&device.0).cast::<()>() as usize;
        let slot = {
            let mut slots = self.shared.slots();
            if slots.devices.contains(&key) {
                return Err(Error::new(ErrorKind::InvalidArgument, "the device is already plugged"));
            }
            let slot = slots
                .used
                .iter()
                .position(|used| !used)
                .ok_or_else(|| Error::new(ErrorKind::NoFreeSlot, "every device slot of the dock is in use"))?;
            slots.used[slot] = true;
            slots.devices.insert(key);
            slot
        };
        let id = DeviceId { bus: self.shared.bus, dev: slot as u16 + 1 };
        match self.shared.backend.attach(id, &device) {
            Ok(attached) => {
                log::info!("plugged {device:?} as {id} ({attached:?})");
                Ok(Plugged { shared: self.shared.clone(), id, slot, key, device, attached, unplugged: false })
            }
            Err(e) => {
                let mut slots = self.shared.slots();
                slots.used[slot] = false;
                slots.devices.remove(&key);
                Err(e)
            }
        }
    }
}

impl fmt::Debug for Dock {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Dock").field("backend", &self.backend()).field("bus", &self.shared.bus).finish()
    }
}

/// A plugged device. Dropping it unplugs the device.
pub struct Plugged {
    shared: Arc<Shared>,
    id: DeviceId,
    slot: usize,
    key: usize,
    device: AnyDevice,
    attached: Attached,
    unplugged: bool,
}

impl Plugged {
    /// The USB/IP bus id (`"<bus>-<dev>"`), e.g. for `usbip attach -b` with the export backend.
    pub fn busid(&self) -> String {
        self.id.to_string()
    }

    /// Where the device ended up.
    pub fn attached(&self) -> &Attached {
        &self.attached
    }

    /// Whether a host is connected to the device right now.
    pub fn is_connected(&self) -> bool {
        self.device.is_connected()
    }

    /// Unplugs the device and waits (briefly) until the OS has let go of it.
    pub fn unplug(mut self) {
        self.unplug_inner();
    }

    fn unplug_inner(&mut self) {
        if std::mem::replace(&mut self.unplugged, true) {
            return;
        }
        self.shared.backend.detach(self.id, &self.device, &self.attached);
        let deadline = Instant::now() + UNPLUG_WAIT;
        while self.device.is_connected() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        let mut slots = self.shared.slots();
        slots.used[self.slot] = false;
        slots.devices.remove(&self.key);
        log::info!("unplugged {}", self.id);
    }
}

impl Drop for Plugged {
    fn drop(&mut self) {
        self.unplug_inner();
    }
}

impl fmt::Debug for Plugged {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Plugged")
            .field("busid", &self.busid())
            .field("attached", &self.attached)
            .field("connected", &self.is_connected())
            .finish()
    }
}
