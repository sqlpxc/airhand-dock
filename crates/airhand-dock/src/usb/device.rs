//! The trait virtual devices implement, and the handle that connects one to a USB/IP link.

use std::fmt;
use std::sync::Arc;

use crate::usb::{DeviceInfo, SetupPacket};
use crate::usbip::link::Core;

/// What a device did with a control request.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ControlOutcome {
    /// Not handled by the device: the link answers standard requests from the descriptors and
    /// stalls anything else.
    NotHandled,
    /// Accepted, no data to return (OUT requests, or an IN request answered with zero bytes).
    Ack,
    /// Accepted; the reply is the first `n` bytes of the reply buffer.
    Data(usize),
    /// Refused: the host sees a STALL.
    Stall,
}

/// Connection events, in the order they happen for one connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum LinkEvent {
    /// The host imported the device: the USB/IP connection is up.
    Connected,
    /// The host selected a configuration (0 = back to the unconfigured state).
    Configured(u8),
    /// The host selected an alternate setting of an interface.
    AlternateSetting { interface: u8, alternate: u8 },
    /// The host reset the port the device is plugged into.
    Reset,
    /// The connection ended (unplugged, or the host went away).
    Disconnected,
}

/// A virtual USB device.
///
/// Implementations are shared between the thread that serves the USB/IP connection and the
/// threads that feed the device, hence `Send + Sync`; interior mutability is up to the device.
///
/// # Threads and locks
///
/// * [`poll_in`](UsbDevice::poll_in), [`iso_in`](UsbDevice::iso_in) and
///   [`iso_out`](UsbDevice::iso_out) run while the link holds its send lock, so that taking a
///   pending request, producing its data and writing the reply is one step. They must be quick and
///   must not call back into the link (for example [`VirtualDevice::notify_in`] of the same device).
///   The isochronous hooks run on the connection's pacing thread.
/// * The other hooks run on the connection's thread without link locks held, and may call
///   [`VirtualDevice::notify_in`]. While one runs the connection reads nothing else, so they
///   should not block for long either.
///
/// # Isochronous endpoints
///
/// The link plays the bus clock: it numbers frames from the start of the connection (1 ms at low
/// and full speed, 125 µs microframes at high and super speed) and gives each isochronous packet the
/// frame it occupies, one service interval (`2^(bInterval-1)` frames) after the previous one, as a
/// host controller schedules requests submitted "as soon as possible". A request completes when its
/// last frame has passed, and only then are its packets produced or delivered: in real time, with
/// the freshest data. Frames the host left out (it submitted too late) are skipped: the next packet
/// then carries a frame number further ahead.
///
/// A panic in [`iso_in`](UsbDevice::iso_in) or [`iso_out`](UsbDevice::iso_out) closes the
/// connection, as one in a hook on the connection's thread does: the host sees the device go away
/// rather than a stream that stops, and may import it again.
pub trait UsbDevice: Send + Sync + 'static {
    /// Descriptors and the tables derived from them.
    fn info(&self) -> &DeviceInfo;

    /// A control request on endpoint 0. Called first for every request, standard ones included;
    /// return [`ControlOutcome::NotHandled`] to leave a request to the link.
    ///
    /// `data` is the data stage of host-to-device requests (empty otherwise). For device-to-host
    /// requests the reply goes into `reply`, which is exactly `wLength` bytes long.
    fn control(&self, setup: &SetupPacket, data: &[u8], reply: &mut [u8]) -> ControlOutcome {
        let _ = (setup, data, reply);
        ControlOutcome::NotHandled
    }

    /// The host wants data from IN endpoint `endpoint` (direction bit set, e.g. `0x81`).
    ///
    /// Write a report into `buf` (as long as the host's request) and return its length, or return
    /// `None` when there is nothing new: the request then stays pending, the way a real device
    /// NAKs, until the device calls [`VirtualDevice::notify_in`] for that endpoint. Pending
    /// requests are completed in the order they arrived.
    fn poll_in(&self, endpoint: u8, buf: &mut [u8]) -> Option<usize> {
        let _ = (endpoint, buf);
        None
    }

    /// The host sent `data` to OUT endpoint `endpoint`. Return `false` to stall the transfer.
    fn on_out(&self, endpoint: u8, data: &[u8]) -> bool {
        let _ = (endpoint, data);
        true
    }

    /// Isochronous IN endpoint `endpoint` sends its packet for `frame` (see the trait's
    /// documentation). Write at most `buf.len()` bytes (the host's packet length) and return how
    /// many; 0 is an empty packet. Called once per packet, in frame order.
    fn iso_in(&self, endpoint: u8, frame: u64, buf: &mut [u8]) -> usize {
        let _ = (endpoint, frame, buf);
        0
    }

    /// The host's packet for `frame` on isochronous OUT endpoint `endpoint`, delivered when that
    /// frame has passed. Called once per packet, in frame order.
    fn iso_out(&self, endpoint: u8, frame: u64, data: &[u8]) {
        let _ = (endpoint, frame, data);
    }

    /// Connection events.
    fn on_link(&self, event: LinkEvent) {
        let _ = event;
    }
}

/// A [`UsbDevice`] together with its USB/IP link: the handle a device implementation keeps to
/// tell the link that new IN data is ready. Cloning is cheap and shares the device.
pub struct VirtualDevice<D: UsbDevice> {
    core: Arc<Core<D>>,
}

impl<D: UsbDevice> VirtualDevice<D> {
    pub fn new(device: D) -> Self {
        Self { core: Arc::new(Core::new(device)) }
    }

    /// The device implementation.
    pub fn device(&self) -> &D {
        &self.core.dev
    }

    /// New data may be available on IN endpoint `endpoint`: if the host has requests pending
    /// there, [`UsbDevice::poll_in`] is asked for data and the requests are completed right away,
    /// on the calling thread. Cheap when nothing is pending.
    pub fn notify_in(&self, endpoint: u8) {
        self.core.link.notify_in(&self.core.dev, endpoint);
    }

    /// Whether a host is connected to the device right now.
    pub fn is_connected(&self) -> bool {
        self.core.link.is_connected()
    }

    /// Snapshot of whether the host has a pending bulk or interrupt IN request on any endpoint.
    /// Useful to detect demand even when a producer has not submitted its first frame yet.
    pub fn has_pending_in(&self) -> bool {
        self.core.link.has_pending_in()
    }

    /// The configuration the host selected (0 while unconfigured or disconnected).
    pub fn configuration(&self) -> u8 {
        self.core.link.configuration()
    }
}

impl<D: UsbDevice> Clone for VirtualDevice<D> {
    fn clone(&self) -> Self {
        Self { core: Arc::clone(&self.core) }
    }
}

impl<D: UsbDevice + fmt::Debug> fmt::Debug for VirtualDevice<D> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VirtualDevice")
            .field("device", &self.core.dev)
            .field("connected", &self.is_connected())
            .finish()
    }
}

/// A type-erased [`VirtualDevice`], as the dock and the OS backends see it.
#[derive(Clone)]
pub struct AnyDevice(pub(crate) Arc<Core<dyn UsbDevice>>);

impl AnyDevice {
    pub fn info(&self) -> &DeviceInfo {
        self.0.dev.info()
    }

    pub fn is_connected(&self) -> bool {
        self.0.link.is_connected()
    }
}

impl fmt::Debug for AnyDevice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let info = self.info();
        write!(f, "AnyDevice({:04x}:{:04x})", info.vendor_id(), info.product_id())
    }
}

/// Anything that can be plugged into a [`Dock`](crate::Dock).
pub trait Pluggable {
    fn as_any_device(&self) -> AnyDevice;
}

impl<D: UsbDevice> Pluggable for VirtualDevice<D> {
    fn as_any_device(&self) -> AnyDevice {
        AnyDevice(self.core.clone())
    }
}

impl Pluggable for AnyDevice {
    fn as_any_device(&self) -> AnyDevice {
        self.clone()
    }
}

impl<T: Pluggable + ?Sized> Pluggable for &T {
    fn as_any_device(&self) -> AnyDevice {
        (**self).as_any_device()
    }
}
