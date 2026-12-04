//! A small, generic USB device model.
//!
//! A virtual device is a [`UsbDevice`]: its descriptors ([`DeviceInfo`]) plus a handful of hooks the
//! USB/IP link calls (class / vendor control requests, IN reports, OUT data, isochronous packets,
//! connection events).
//! Standard requests (descriptors, configuration, status, ...) are answered by the link from the
//! descriptors, so a device only implements what is specific to it.
//!
//! Built-in devices (such as [`Xbox360`](crate::Xbox360)) are written this way too; the same trait
//! is how keyboards, mice or cameras get added later, without touching the link or the OS backends. Wrap a custom device in a [`VirtualDevice`] to plug it into a [`Dock`](crate::Dock).

mod descriptor;
mod device;
mod setup;

pub(crate) use descriptor::endpoint_slot;
pub use descriptor::{DeviceInfo, EndpointInfo, EndpointKind, Speed};
pub use device::{AnyDevice, ControlOutcome, LinkEvent, Pluggable, UsbDevice, VirtualDevice};
pub use setup::{Recipient, RequestKind, SetupPacket, descriptor_type, request};
