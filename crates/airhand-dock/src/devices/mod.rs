//! Built-in virtual devices, one module per device (each behind a Cargo feature).
//!
//! Adding a device: implement [`UsbDevice`](crate::usb::UsbDevice) for it, wrap it in a
//! [`VirtualDevice`](crate::usb::VirtualDevice) behind a small handle type with a typed API (like
//! [`Xbox360`](xbox360::Xbox360)), and implement [`Pluggable`](crate::usb::Pluggable) for the
//! handle. The link, the OS backends and the C ABI need no changes beyond exposing the new type.

#[cfg(feature = "camera")]
pub mod camera;
#[cfg(feature = "hid")]
pub mod hid;
#[cfg(feature = "microphone")]
pub mod microphone;
#[cfg(feature = "xbox360")]
pub mod xbox360;
