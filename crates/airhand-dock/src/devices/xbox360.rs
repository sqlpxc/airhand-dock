//! Wired Xbox 360 controller (045E:028E).
//!
//! Windows binds its built-in `xusb22` driver, so the pad works through XInput, Windows.Gaming.Input,
//! SDL and Steam like the real thing; Linux binds `xpad`. The descriptors and protocol follow the
//! real device: a vendor-class composite with the gamepad on interface 0 (20-byte input reports on
//! EP 0x81, rumble and LED commands on EP 0x01), plus the headset, plug-in module and security
//! interfaces Windows expects to see.
//!
//! Input reports are sent when the state changes (and once when the host connects), straight from
//! the thread that calls [`Xbox360::set_state`]. Endpoints other than 0x81 never have data, like a
//! pad with nothing plugged into it.

use std::fmt;
use std::ops::{BitAnd, BitOr, BitOrAssign, Not};
use std::sync::{Mutex, PoisonError};

use crate::usb::{
    AnyDevice, ControlOutcome, DeviceInfo, LinkEvent, Pluggable, RequestKind, SetupPacket, Speed, UsbDevice,
    VirtualDevice,
};

/// Bit set of pressed buttons, in XInput's `wButtons` layout (`XINPUT_GAMEPAD_*`).
#[derive(Clone, Copy, Default, PartialEq, Eq, Hash)]
#[repr(transparent)]
pub struct Buttons(pub u16);

impl Buttons {
    pub const DPAD_UP: Self = Self(0x0001);
    pub const DPAD_DOWN: Self = Self(0x0002);
    pub const DPAD_LEFT: Self = Self(0x0004);
    pub const DPAD_RIGHT: Self = Self(0x0008);
    pub const START: Self = Self(0x0010);
    pub const BACK: Self = Self(0x0020);
    pub const LEFT_THUMB: Self = Self(0x0040);
    pub const RIGHT_THUMB: Self = Self(0x0080);
    pub const LEFT_SHOULDER: Self = Self(0x0100);
    pub const RIGHT_SHOULDER: Self = Self(0x0200);
    /// The Xbox button. Not reported by `XInputGetState`, only by the undocumented
    /// `XInputGetStateEx` and by the other input APIs.
    pub const GUIDE: Self = Self(0x0400);
    pub const A: Self = Self(0x1000);
    pub const B: Self = Self(0x2000);
    pub const X: Self = Self(0x4000);
    pub const Y: Self = Self(0x8000);
    /// Every button the report can carry (bit 11 is unused).
    pub const ALL: Self = Self(0xF7FF);

    pub const fn empty() -> Self {
        Self(0)
    }

    pub const fn bits(self) -> u16 {
        self.0
    }

    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    pub fn set(&mut self, other: Self, pressed: bool) {
        if pressed {
            self.0 |= other.0;
        } else {
            self.0 &= !other.0;
        }
    }
}

impl BitOr for Buttons {
    type Output = Self;
    fn bitor(self, rhs: Self) -> Self {
        Self(self.0 | rhs.0)
    }
}

impl BitOrAssign for Buttons {
    fn bitor_assign(&mut self, rhs: Self) {
        self.0 |= rhs.0;
    }
}

impl BitAnd for Buttons {
    type Output = Self;
    fn bitand(self, rhs: Self) -> Self {
        Self(self.0 & rhs.0)
    }
}

impl Not for Buttons {
    type Output = Self;
    fn not(self) -> Self {
        Self(!self.0)
    }
}

impl fmt::Debug for Buttons {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        const NAMES: [(Buttons, &str); 15] = [
            (Buttons::DPAD_UP, "DPAD_UP"),
            (Buttons::DPAD_DOWN, "DPAD_DOWN"),
            (Buttons::DPAD_LEFT, "DPAD_LEFT"),
            (Buttons::DPAD_RIGHT, "DPAD_RIGHT"),
            (Buttons::START, "START"),
            (Buttons::BACK, "BACK"),
            (Buttons::LEFT_THUMB, "LEFT_THUMB"),
            (Buttons::RIGHT_THUMB, "RIGHT_THUMB"),
            (Buttons::LEFT_SHOULDER, "LEFT_SHOULDER"),
            (Buttons::RIGHT_SHOULDER, "RIGHT_SHOULDER"),
            (Buttons::GUIDE, "GUIDE"),
            (Buttons::A, "A"),
            (Buttons::B, "B"),
            (Buttons::X, "X"),
            (Buttons::Y, "Y"),
        ];
        let mut set = f.debug_set();
        for (b, name) in NAMES {
            if self.contains(b) {
                set.entry(&format_args!("{name}"));
            }
        }
        set.finish()
    }
}

/// The state of every control, laid out exactly like `XINPUT_GAMEPAD` (12 bytes), so XInput
/// state can be copied in as is. Stick Y axes are positive up, as in XInput.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[repr(C)]
pub struct GamepadState {
    pub buttons: Buttons,
    pub left_trigger: u8,
    pub right_trigger: u8,
    pub left_x: i16,
    pub left_y: i16,
    pub right_x: i16,
    pub right_y: i16,
}

impl GamepadState {
    /// The 20-byte input report the pad sends on EP 0x81.
    pub fn to_report(&self) -> [u8; REPORT_LEN] {
        let mut r = [0u8; REPORT_LEN];
        r[0] = 0x00; // message type: input report
        r[1] = REPORT_LEN as u8;
        r[2..4].copy_from_slice(&(self.buttons.0 & Buttons::ALL.0).to_le_bytes());
        r[4] = self.left_trigger;
        r[5] = self.right_trigger;
        r[6..8].copy_from_slice(&self.left_x.to_le_bytes());
        r[8..10].copy_from_slice(&self.left_y.to_le_bytes());
        r[10..12].copy_from_slice(&self.right_x.to_le_bytes());
        r[12..14].copy_from_slice(&self.right_y.to_le_bytes());
        r
    }
}

/// What the host last told the pad: rumble motor speeds and the LED ring.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[repr(C)]
pub struct Xbox360Output {
    /// Left, low-frequency motor (0-255).
    pub large_motor: u8,
    /// Right, high-frequency motor (0-255).
    pub small_motor: u8,
    /// LED ring animation (0x00 off, 0x02-0x05 flash then player 1-4, 0x06-0x09 player 1-4, ...).
    pub led: u8,
}

impl Xbox360Output {
    /// The player number (1-4) the LED ring shows. Windows assigns it when the pad connects, so
    /// it matches the XInput user index plus one.
    pub fn player(&self) -> Option<u8> {
        match self.led {
            0x02..=0x05 => Some(self.led - 0x01),
            0x06..=0x09 => Some(self.led - 0x05),
            _ => None,
        }
    }
}

/// Called on the USB/IP connection's thread when the host changes rumble or the LED.
pub type OutputCallback = dyn Fn(&Xbox360Output) + Send;

const REPORT_LEN: usize = 20;
const EP_IN: u8 = 0x81;
const EP_OUT: u8 = 0x01;

const DEVICE_DESCRIPTOR: [u8; 18] = [
    18, 0x01, // bLength, DEVICE
    0x00, 0x02, // bcdUSB 2.00
    0xFF, 0xFF, 0xFF, // vendor class, subclass, protocol
    8,    // bMaxPacketSize0
    0x5E, 0x04, // idVendor 045E (Microsoft)
    0x8E, 0x02, // idProduct 028E (Xbox 360 Controller)
    0x14, 0x01, // bcdDevice 1.14
    1, 2, 0, // iManufacturer, iProduct, iSerialNumber (set by `with_serial`)
    1, // bNumConfigurations
];

#[rustfmt::skip]
const CONFIG_DESCRIPTOR: [u8; 153] = [
    // Configuration: 153 bytes, 4 interfaces, value 1, bus powered + remote wakeup, 500 mA
    9, 0x02, 0x99, 0x00, 4, 1, 0, 0xA0, 0xFA,
    // Interface 0: the gamepad (FF/5D/01)
    9, 0x04, 0, 0, 2, 0xFF, 0x5D, 0x01, 0,
    17, 0x21, 0x00, 0x01, 0x01, 0x25, 0x81, 0x14, 0x00, 0x00, 0x00, 0x00, 0x13, 0x01, 0x08, 0x00, 0x00,
    7, 0x05, 0x81, 0x03, 0x20, 0x00, 4, // EP 0x81 IN interrupt, 32 bytes, 4 ms
    7, 0x05, 0x01, 0x03, 0x20, 0x00, 8, // EP 0x01 OUT interrupt, 32 bytes, 8 ms
    // Interface 1: headset audio (FF/5D/03)
    9, 0x04, 1, 0, 4, 0xFF, 0x5D, 0x03, 0,
    27, 0x21, 0x00, 0x01, 0x01, 0x01, 0x82, 0x40, 0x01, 0x02, 0x20, 0x16, 0x83, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x16, 0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    7, 0x05, 0x82, 0x03, 0x20, 0x00, 2,
    7, 0x05, 0x02, 0x03, 0x20, 0x00, 4,
    7, 0x05, 0x83, 0x03, 0x20, 0x00, 64,
    7, 0x05, 0x03, 0x03, 0x20, 0x00, 16,
    // Interface 2: plug-in module (FF/5D/02)
    9, 0x04, 2, 0, 1, 0xFF, 0x5D, 0x02, 0,
    9, 0x21, 0x00, 0x01, 0x01, 0x22, 0x84, 0x07, 0x00,
    7, 0x05, 0x84, 0x03, 0x20, 0x00, 16,
    // Interface 3: security method (FF/FD/13), described by string 4
    9, 0x04, 3, 0, 0, 0xFF, 0xFD, 0x13, 4,
    6, 0x41, 0x00, 0x01, 0x01, 0x03,
];

/// Reply to `GET_CAPABILITIES(input)`: every button, trigger and stick bit is supported.
const INPUT_CAPABILITIES: [u8; 20] = [
    0x00, 0x14, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x7F, 0xFF, 0x7F, 0xFF, 0x7F, 0xFF, 0x7F, 0xFF, 0xFF, 0xFF, 0xFF, 0x00,
    0x00,
];
/// Reply to `GET_CAPABILITIES(output)`: both rumble motors.
const OUTPUT_CAPABILITIES: [u8; 8] = [0x00, 0x08, 0x00, 0xFF, 0xFF, 0x00, 0x00, 0x00];

struct PadState {
    report: [u8; REPORT_LEN],
    /// The report changed since the host last read it.
    dirty: bool,
    output: Xbox360Output,
}

/// The device behind [`Xbox360`].
pub struct Pad {
    info: DeviceInfo,
    state: Mutex<PadState>,
    /// Held while the callback runs, so replacing it waits for a call in progress.
    callback: Mutex<Option<Box<OutputCallback>>>,
}

impl fmt::Debug for Pad {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Pad").field("output", &self.state().output).finish_non_exhaustive()
    }
}

impl Pad {
    fn new(serial: Option<&str>) -> Self {
        let mut device = DEVICE_DESCRIPTOR;
        if serial.is_some() {
            device[16] = 3;
        }
        let mut info = DeviceInfo::new(Speed::Full, device, CONFIG_DESCRIPTOR)
            .expect("built-in descriptors are valid")
            .with_string(1, "\u{a9}Microsoft Corporation")
            .with_string(2, "Controller")
            .with_string(
                4,
                "Xbox Security Method 3, Version 1.00, \u{a9} 2005 Microsoft Corporation. All rights reserved.",
            );
        if let Some(serial) = serial {
            info = info.with_string(3, serial);
        }
        Self {
            info,
            state: Mutex::new(PadState {
                report: GamepadState::default().to_report(),
                dirty: true,
                output: Xbox360Output::default(),
            }),
            callback: Mutex::new(None),
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, PadState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn callback(&self) -> std::sync::MutexGuard<'_, Option<Box<OutputCallback>>> {
        self.callback.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn set_output(&self, change: impl FnOnce(&mut Xbox360Output)) {
        let output = {
            let mut s = self.state();
            let before = s.output;
            change(&mut s.output);
            if s.output == before {
                return;
            }
            s.output
        };
        if let Some(callback) = self.callback().as_ref() {
            callback(&output);
        }
    }
}

impl UsbDevice for Pad {
    fn info(&self) -> &DeviceInfo {
        &self.info
    }

    fn control(&self, setup: &SetupPacket, _data: &[u8], reply: &mut [u8]) -> ControlOutcome {
        // GET_CAPABILITIES, sent by xusb22 to interface 0 when the pad arrives.
        if setup.kind() == RequestKind::Vendor && setup.request_type == 0xC1 && setup.request == 0x01 {
            let caps: &[u8] = match setup.value {
                0x0100 => &INPUT_CAPABILITIES,
                0x0000 => &OUTPUT_CAPABILITIES,
                _ => return ControlOutcome::Stall,
            };
            let n = caps.len().min(reply.len());
            reply[..n].copy_from_slice(&caps[..n]);
            return ControlOutcome::Data(n);
        }
        ControlOutcome::NotHandled
    }

    fn poll_in(&self, endpoint: u8, buf: &mut [u8]) -> Option<usize> {
        if endpoint != EP_IN {
            return None;
        }
        let mut s = self.state();
        if !s.dirty {
            return None;
        }
        s.dirty = false;
        let n = REPORT_LEN.min(buf.len());
        buf[..n].copy_from_slice(&s.report[..n]);
        Some(n)
    }

    fn on_out(&self, endpoint: u8, data: &[u8]) -> bool {
        if endpoint != EP_OUT {
            return true;
        }
        match data {
            // Rumble: 00 08 00 <large> <small> 00 00 00
            [0x00, 0x08, _, large, small, ..] => self.set_output(|o| {
                o.large_motor = *large;
                o.small_motor = *small;
            }),
            // LED: 01 03 <animation>
            [0x01, 0x03, led, ..] => self.set_output(|o| o.led = *led),
            _ => log::trace!("Xbox 360 pad: ignoring output {data:02x?}"),
        }
        true
    }

    fn on_link(&self, event: LinkEvent) {
        match event {
            // A new host (or a reset one) gets the current state first.
            LinkEvent::Connected | LinkEvent::Reset | LinkEvent::Configured(_) => self.state().dirty = true,
            // Nobody is driving the motors any more.
            LinkEvent::Disconnected => self.set_output(|o| *o = Xbox360Output::default()),
            _ => {}
        }
    }
}

/// A virtual wired Xbox 360 controller. Cheap to clone; clones control the same pad.
///
/// ```no_run
/// use airhand_dock::{Buttons, Dock, GamepadState, Xbox360};
///
/// let dock = Dock::new()?;
/// let pad = Xbox360::new();
/// let _plugged = dock.plug(&pad)?; // unplugged again when dropped
/// pad.set_state(&GamepadState { buttons: Buttons::A, left_x: i16::MAX, ..Default::default() });
/// # Ok::<(), airhand_dock::Error>(())
/// ```
#[derive(Clone)]
pub struct Xbox360 {
    device: VirtualDevice<Pad>,
}

impl Xbox360 {
    /// A pad without a serial number: Windows tells pads apart by the port they are plugged
    /// into, so any number of them can be plugged at once.
    pub fn new() -> Self {
        Self { device: VirtualDevice::new(Pad::new(None)) }
    }

    /// A pad with a USB serial number, so Windows recognizes it as the same device wherever it
    /// is plugged. Pads plugged at the same time need different serials.
    pub fn with_serial(serial: &str) -> Self {
        Self { device: VirtualDevice::new(Pad::new(Some(serial))) }
    }

    /// Sets the state of every control. The host gets a report right away if it changed.
    pub fn set_state(&self, state: &GamepadState) {
        let report = state.to_report();
        {
            let mut s = self.device.device().state();
            if s.report == report {
                return;
            }
            s.report = report;
            s.dirty = true;
        }
        self.device.notify_in(EP_IN);
    }

    /// The state last set.
    pub fn state(&self) -> GamepadState {
        let r = self.device.device().state().report;
        let i16_at = |at: usize| i16::from_le_bytes([r[at], r[at + 1]]);
        GamepadState {
            buttons: Buttons(u16::from_le_bytes([r[2], r[3]])),
            left_trigger: r[4],
            right_trigger: r[5],
            left_x: i16_at(6),
            left_y: i16_at(8),
            right_x: i16_at(10),
            right_y: i16_at(12),
        }
    }

    /// Rumble and LED as the host last set them (all zero while disconnected).
    pub fn output(&self) -> Xbox360Output {
        self.device.device().state().output
    }

    /// Calls `callback` whenever the host changes rumble or the LED, and with all zeros when the
    /// host goes away. Replaces any earlier callback.
    ///
    /// It runs on the connection's thread, which reads nothing else meanwhile: keep it short.
    /// It may call [`Xbox360::set_state`], but not [`on_output`](Self::on_output) or
    /// [`clear_on_output`](Self::clear_on_output) (they wait for the callback to return).
    pub fn on_output(&self, callback: impl Fn(&Xbox360Output) + Send + 'static) {
        *self.device.device().callback() = Some(Box::new(callback));
    }

    /// Removes the callback set by [`Xbox360::on_output`]. When this returns, the old callback
    /// has finished and will not be called again.
    pub fn clear_on_output(&self) {
        *self.device.device().callback() = None;
    }

    /// Whether a host has imported the pad.
    pub fn is_connected(&self) -> bool {
        self.device.is_connected()
    }

    /// The generic device, for code that works with any [`UsbDevice`].
    pub fn device(&self) -> &VirtualDevice<Pad> {
        &self.device
    }
}

impl Default for Xbox360 {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for Xbox360 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Xbox360")
            .field("connected", &self.is_connected())
            .field("state", &self.state())
            .field("output", &self.output())
            .finish()
    }
}

impl Pluggable for Xbox360 {
    fn as_any_device(&self) -> AnyDevice {
        self.device.as_any_device()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn descriptors_describe_a_wired_360_pad() {
        let pad = Xbox360::new();
        let info = pad.device().device().info();
        assert_eq!((info.vendor_id(), info.product_id(), info.bcd_device()), (0x045E, 0x028E, 0x0114));
        assert_eq!(info.class(), (0xFF, 0xFF, 0xFF));
        assert_eq!((info.num_interfaces(), info.config_value()), (4, 1));
        assert_eq!(
            info.interface_classes().collect::<Vec<_>>(),
            [(0xFF, 0x5D, 0x01), (0xFF, 0x5D, 0x03), (0xFF, 0x5D, 0x02), (0xFF, 0xFD, 0x13)]
        );
        for (address, interface) in [(0x81, 0), (0x01, 0), (0x82, 1), (0x02, 1), (0x83, 1), (0x03, 1), (0x84, 2)] {
            let ep = info.endpoint(address).unwrap();
            assert_eq!((ep.interface, ep.max_packet_size), (interface, 32), "{address:#04x}");
        }
        assert_eq!(info.device_descriptor()[16], 0, "no serial unless asked");
        assert!(info.string(3).is_none() && info.string(4).is_some());
        let serial = Xbox360::with_serial("AHD0001");
        assert_eq!(serial.device().device().info().device_descriptor()[16], 3);
    }

    #[test]
    fn report_matches_the_wire_format() {
        let s = GamepadState {
            buttons: Buttons::A | Buttons::DPAD_LEFT | Buttons::GUIDE | Buttons(0x0800),
            left_trigger: 0x10,
            right_trigger: 0xFF,
            left_x: -32768,
            left_y: 32767,
            right_x: 0x1234,
            right_y: -2,
        };
        assert_eq!(
            s.to_report(),
            [0x00, 0x14, 0x04, 0x14, 0x10, 0xFF, 0x00, 0x80, 0xFF, 0x7F, 0x34, 0x12, 0xFE, 0xFF, 0, 0, 0, 0, 0, 0]
        );
        let pad = Xbox360::new();
        pad.set_state(&s);
        let mut back = s;
        back.buttons = Buttons(s.buttons.0 & Buttons::ALL.0);
        assert_eq!(pad.state(), back);
        assert_eq!(std::mem::size_of::<GamepadState>(), 12, "XINPUT_GAMEPAD layout");
    }

    #[test]
    fn sends_changes_once() {
        let pad = Xbox360::new();
        let dev = pad.device().device();
        let mut buf = [0u8; 32];
        assert_eq!(dev.poll_in(EP_IN, &mut buf), Some(20), "initial state");
        assert_eq!(dev.poll_in(EP_IN, &mut buf), None);
        pad.set_state(&GamepadState::default());
        assert_eq!(dev.poll_in(EP_IN, &mut buf), None, "unchanged state is not resent");
        pad.set_state(&GamepadState { right_trigger: 9, ..Default::default() });
        assert_eq!(dev.poll_in(EP_IN, &mut buf), Some(20));
        assert_eq!(buf[5], 9);
        assert_eq!(dev.poll_in(0x82, &mut buf), None, "headset endpoint never has data");
        dev.on_link(LinkEvent::Connected);
        assert_eq!(dev.poll_in(EP_IN, &mut buf[..8]), Some(8), "short reads are truncated");
    }

    #[test]
    fn decodes_rumble_and_led_and_resets_on_disconnect() {
        let pad = Xbox360::new();
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = calls.clone();
        pad.on_output(move |_| {
            seen.fetch_add(1, Ordering::SeqCst);
        });
        let dev = pad.device().device();
        assert!(dev.on_out(EP_OUT, &[0x01, 0x03, 0x06]));
        assert_eq!(pad.output().player(), Some(1));
        assert!(dev.on_out(EP_OUT, &[0x00, 0x08, 0x00, 0xC0, 0x20, 0, 0, 0]));
        assert_eq!(pad.output(), Xbox360Output { large_motor: 0xC0, small_motor: 0x20, led: 0x06 });
        assert!(dev.on_out(EP_OUT, &[0x00, 0x08, 0x00, 0xC0, 0x20, 0, 0, 0]));
        assert_eq!(calls.load(Ordering::SeqCst), 2, "repeats are not reported");
        dev.on_link(LinkEvent::Disconnected);
        assert_eq!(pad.output(), Xbox360Output::default());
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        assert_eq!(Xbox360Output { led: 0x03, ..Default::default() }.player(), Some(2));
        assert_eq!(Xbox360Output { led: 0x0A, ..Default::default() }.player(), None);
    }

    #[test]
    fn answers_capability_requests() {
        let pad = Xbox360::new();
        let dev = pad.device().device();
        let mut reply = [0u8; 20];
        let input = SetupPacket::from_bytes([0xC1, 0x01, 0x00, 0x01, 0x00, 0x00, 20, 0]);
        assert_eq!(dev.control(&input, &[], &mut reply), ControlOutcome::Data(20));
        assert_eq!(reply, INPUT_CAPABILITIES);
        let output = SetupPacket::from_bytes([0xC1, 0x01, 0x00, 0x00, 0x00, 0x00, 8, 0]);
        assert_eq!(dev.control(&output, &[], &mut reply[..8]), ControlOutcome::Data(8));
        let other = SetupPacket::from_bytes([0xC1, 0x01, 0x00, 0x02, 0x00, 0x00, 8, 0]);
        assert_eq!(dev.control(&other, &[], &mut reply[..8]), ControlOutcome::Stall);
        let standard = SetupPacket::from_bytes([0x80, 0x06, 0x00, 0x01, 0, 0, 18, 0]);
        assert_eq!(dev.control(&standard, &[], &mut reply[..18]), ControlOutcome::NotHandled);
    }
}
