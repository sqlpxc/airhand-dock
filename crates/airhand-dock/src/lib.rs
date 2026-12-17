//! # airhand-dock
//!
//! Virtual USB devices for remote control: a program feeds a virtual device and the OS sees real
//! hardware. A wired Xbox 360 controller is read by games through XInput, DirectInput,
//! Windows.Gaming.Input, SDL or evdev like any other pad; a USB microphone is a recording device
//! for every program. A USB camera makes a video stream available to OBS and other capture
//! programs through the OS's own video class driver.
//!
//! Devices are served over USB/IP and attached by the OS's virtual host controller:
//! [usbip-win2](https://github.com/vadimgrn/usbip-win2) on Windows (a signed kernel driver, no
//! driver of our own), the kernel's `vhci-hcd` on Linux. Without root on Linux, devices the dock has
//! a driver for (the Xbox 360 controller) are exposed through `uinput` instead, with the dock playing
//! the USB host. All device logic runs in user space.
//!
//! ```no_run
//! # #[cfg(feature = "xbox360")]
//! # {
//! use airhand_dock::{Buttons, Dock, GamepadState, Xbox360};
//!
//! let dock = Dock::new()?;
//! let pad = Xbox360::new();
//! let plugged = dock.plug(&pad)?;
//! pad.on_output(|out| println!("rumble {} / {}", out.large_motor, out.small_motor));
//! pad.set_state(&GamepadState { buttons: Buttons::A, ..Default::default() });
//! drop(plugged); // unplugs the pad
//! # }
//! # Ok::<(), airhand_dock::Error>(())
//! ```
//!
//! ## Layers
//!
//! * [`usb`]: a device model ([`UsbDevice`]) independent of how the device is transported.
//! * [`usbip`]: the USB/IP protocol and a link that serves one device's URBs.
//! * backends (chosen through [`DockOptions`]): attach served devices to the OS.
//! * [`devices`]: built-in devices. New kinds are new [`UsbDevice`]
//!   implementations; nothing below them changes.

#![warn(missing_debug_implementations)]

mod backend;
pub mod devices;
mod dock;
mod error;
pub mod usb;
pub mod usbip;

pub use backend::{Attached, BackendKind, BackendStatus};
#[cfg(feature = "camera")]
pub use devices::camera::{Camera, CameraConfig, VideoFormat};
#[cfg(feature = "hid")]
pub use devices::hid::{HidKey, KeyboardMouse};
#[cfg(feature = "microphone")]
pub use devices::microphone::{Microphone, MicrophoneConfig, MicrophoneControls};
#[cfg(feature = "xbox360")]
pub use devices::xbox360::{Buttons, GamepadState, Xbox360, Xbox360Output};
pub use dock::{Dock, DockOptions, Plugged};
pub use error::{Error, ErrorKind, Result};
pub use usb::{Pluggable, UsbDevice, VirtualDevice};

/// Version of this library (`CARGO_PKG_VERSION`).
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
