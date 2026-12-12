//! Keyboard and mouse on one report-protocol HID interface. Each top-level collection is a
//! separate OS input device, but all use one interrupt pipe: a click cannot pass its position,
//! or a key-up its key-down. The absolute pointer never sends a position just by being plugged.

use std::collections::VecDeque;
use std::fmt;
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use crate::usb::{
    AnyDevice, ControlOutcome, DeviceInfo, LinkEvent, Pluggable, SetupPacket, Speed, UsbDevice, VirtualDevice,
};

const EP: u8 = 0x81;
const KEYBOARD: u8 = 1;
const CONSUMER: u8 = 2;
const MOUSE: u8 = 3;
const POINTER: u8 = 4;
const MAX_PENDING: usize = 128;

// No boot subclass: boot keyboards/mice cannot carry these report IDs. The host selects the
// inbox keyboard, consumer control and mouse drivers by the collections, not the interface.
#[rustfmt::skip]
const DESCRIPTOR: &[u8] = &[
    0x05, 1, 0x09, 6, 0xa1, 1, 0x85, KEYBOARD, // Generic Desktop: Keyboard
    0x05, 7, 0x19, 0xe0, 0x29, 0xe7,           // eight modifiers
    0x15, 0, 0x25, 1, 0x75, 1, 0x95, 8, 0x81, 2,
    0x19, 4, 0x29, 0xa3, 0x95, 160, 0x81, 2, // bitmap, no six-key rollover limit
    0x05, 8, 0x19, 1, 0x29, 5, 0x95, 5, 0x91, 2, // Num/Caps/Scroll/Compose/Kana LEDs
    0x95, 3, 0x91, 1, 0xc0,

    0x05, 0x0c, 0x09, 1, 0xa1, 1, 0x85, CONSUMER, // Consumer Control: four 16-bit usages
    0x19, 0, 0x2a, 0x3f, 2, 0x15, 0, 0x26, 0x3f, 2, 0x75, 16, 0x95, 4, 0x81, 0, 0xc0,

    0x05, 1, 0x09, 2, 0xa1, 1, 0x85, MOUSE, 0x09, 1, 0xa1, 0, // Mouse / Pointer
    0x05, 9, 0x19, 1, 0x29, 5, 0x15, 0, 0x25, 1, 0x75, 1, 0x95, 5, 0x81, 2,
    0x95, 3, 0x81, 1, // five buttons, three padding bits
    0x05, 1, 0x09, 0x30, 0x09, 0x31, 0x16, 0, 0x80, 0x26, 0xff, 0x7f,
    0x75, 16, 0x95, 2, 0x81, 6, // signed relative X and Y
    // Each wheel has its own Resolution Multiplier in the same logical collection. The host
    // selects 1 or 120 counts per detent with a feature report (bits 0-1 and 2-3).
    0xa1, 2, 0x09, 0x48, 0x15, 0, 0x25, 1, 0x35, 1, 0x45, 120, 0x75, 2, 0x95, 1, 0xb1, 2,
    0x09, 0x38, 0x35, 0, 0x45, 0, 0x16, 0, 0x80, 0x26, 0xff, 0x7f, 0x75, 16, 0x81, 6, 0xc0, // Wheel
    0xa1, 2, 0x09, 0x48, 0x15, 0, 0x25, 1, 0x35, 1, 0x45, 120, 0x75, 2, 0xb1, 2,
    0x75, 4, 0xb1, 1, // feature padding
    0x05, 0x0c, 0x0a, 0x38, 2, 0x35, 0, 0x45, 0, 0x16, 0, 0x80, 0x26, 0xff, 0x7f,
    0x75, 16, 0x81, 6, 0xc0, 0xc0, 0xc0, // AC Pan

    0x05, 1, 0x09, 2, 0xa1, 1, 0x85, POINTER, 0x09, 1, 0xa1, 0,
    0x05, 9, 0x19, 1, 0x29, 1, 0x15, 0, 0x25, 1, 0x75, 1, 0x95, 1, 0x81, 2,
    0x75, 7, 0x81, 1, // never presses buttons; the relative mouse owns them even while dragging
    0x05, 1, 0x09, 0x30, 0x09, 0x31, 0x26, 0xff, 0x7f, 0x75, 16, 0x95, 2, 0x81, 2, // absolute X/Y
    0xc0, 0xc0,
];

fn info() -> DeviceInfo {
    // 1209:0002 (test PID), no serial: more than one can be plugged.
    let device = [18, 1, 0, 2, 0, 0, 0, 64, 9, 0x12, 2, 0, 0, 1, 1, 2, 0, 1];
    let [lo, hi] = (DESCRIPTOR.len() as u16).to_le_bytes();
    #[rustfmt::skip]
    let config = [
        9, 2, 34, 0, 1, 1, 0, 0x80, 50,
        9, 4, 0, 0, 1, 3, 0, 0, 0,
        9, 0x21, 0x11, 1, 0, 1, 0x22, lo, hi,
        7, 5, EP, 3, 32, 0, 1,
    ];
    DeviceInfo::new(Speed::Full, device, config)
        .expect("built-in HID descriptors are valid")
        .with_string(1, "Airhand")
        .with_string(2, "Airhand Keyboard and Mouse")
}

/// A physical key, identified by its USB HID usage page and usage ID.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HidKey {
    /// Keyboard/Keypad page (0x07): 0x04..=0xa3 and the modifiers 0xe0..=0xe7.
    Keyboard(u8),
    /// Consumer page (0x0c): 1..=0x23f, up to four held simultaneously.
    Consumer(u16),
}

#[derive(Clone, Copy)]
enum Report {
    Keyboard([u8; 21]),
    Consumer([u16; 4]),
    Mouse { buttons: u8, dx: i16, dy: i16, wheel: i16, pan: i16 },
    Pointer(u16, u16),
}

fn copy(to: &mut [u8], from: &[u8]) -> usize {
    let n = to.len().min(from.len());
    to[..n].copy_from_slice(&from[..n]);
    n
}

impl Report {
    fn write(self, buf: &mut [u8]) -> usize {
        let mut data = [0; 22];
        let len = match self {
            Self::Keyboard(bits) => {
                data[0] = KEYBOARD;
                data[1..].copy_from_slice(&bits);
                22
            }
            Self::Consumer(usages) => {
                data[0] = CONSUMER;
                for (i, usage) in usages.into_iter().enumerate() {
                    let at = 1 + 2 * i;
                    data[at..at + 2].copy_from_slice(&usage.to_le_bytes());
                }
                9
            }
            Self::Mouse { buttons, dx, dy, wheel, pan } => {
                data[0] = MOUSE;
                data[1] = buttons;
                for (i, value) in [dx, dy, wheel, pan].into_iter().enumerate() {
                    let at = 2 + 2 * i;
                    data[at..at + 2].copy_from_slice(&value.to_le_bytes());
                }
                10
            }
            Self::Pointer(x, y) => {
                data[0] = POINTER;
                data[2..4].copy_from_slice(&(x >> 1).to_le_bytes());
                data[4..6].copy_from_slice(&(y >> 1).to_le_bytes());
                6
            }
        };
        copy(buf, &data[..len])
    }
}

#[derive(Default)]
struct State {
    ready: bool,
    keys: [u8; 21],
    consumer: [u16; 4],
    buttons: u8,
    position: (u16, u16),
    leds: u8,
    resolution: u8,
    remainder: [i32; 2],
    pending: VecDeque<Report>,
}

impl State {
    fn mouse(&self, dx: i16, dy: i16, wheel: i16, pan: i16) -> Report {
        Report::Mouse { buttons: self.buttons, dx, dy, wheel, pan }
    }

    fn current(&self, id: u8) -> Option<Report> {
        Some(match id {
            KEYBOARD => Report::Keyboard(self.keys),
            CONSUMER => Report::Consumer(self.consumer),
            MOUSE => self.mouse(0, 0, 0, 0), // never replay relative motion on GET_REPORT
            POINTER => Report::Pointer(self.position.0, self.position.1),
            _ => return None,
        })
    }

    fn enqueue(&mut self, report: Report) {
        // A stopped reader must not grow the queue indefinitely. On overflow discard old input
        // but reassert every held control, including releases the host may not have read yet.
        if self.pending.len() >= MAX_PENDING {
            self.pending.clear();
            self.pending.push_back(Report::Keyboard(self.keys));
            self.pending.push_back(Report::Consumer(self.consumer));
            self.pending.push_back(self.mouse(0, 0, 0, 0));
        }
        if matches!(report, Report::Pointer(..)) && matches!(self.pending.back(), Some(Report::Pointer(..))) {
            self.pending.pop_back();
        }
        self.pending.push_back(report);
    }

    fn scroll(&mut self, axis: usize, delta: i16) -> i16 {
        if self.resolution & (1 << (2 * axis)) != 0 {
            return delta;
        }
        let total = self.remainder[axis] + i32::from(delta);
        self.remainder[axis] = total % 120;
        (total / 120) as i16
    }
}

struct Hid {
    info: DeviceInfo,
    state: Mutex<State>,
    drained: Condvar,
}

impl Hid {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl UsbDevice for Hid {
    fn info(&self) -> &DeviceInfo {
        &self.info
    }

    fn control(&self, setup: &SetupPacket, data: &[u8], reply: &mut [u8]) -> ControlOutcome {
        use ControlOutcome::{Ack, Data, NotHandled, Stall};
        if setup.index != 0 {
            return NotHandled;
        }
        let id = setup.value_low();
        match (setup.request_type, setup.request, setup.value_high()) {
            (0x81, 6, 0x22) if id == 0 => Data(copy(reply, DESCRIPTOR)),
            (0xa1, 1, 1) => self.state().current(id).map_or(Stall, |r| Data(r.write(reply))),
            (0xa1, 1, 2) if id == KEYBOARD => Data(copy(reply, &[id, self.state().leds])),
            (0xa1, 1, 3) if id == MOUSE => Data(copy(reply, &[id, self.state().resolution])),
            (0x21, 9, kind) => match (kind, id, data) {
                (2, KEYBOARD, [KEYBOARD, leds]) => {
                    self.state().leds = leds & 0x1f;
                    Ack
                }
                (3, MOUSE, [MOUSE, value]) if value & !5 == 0 => {
                    let mut s = self.state();
                    s.resolution = *value;
                    s.remainder = [0; 2];
                    Ack
                }
                _ => Stall,
            },
            // Event-driven only: idle rate zero. No SET_PROTOCOL: this isn't a boot interface.
            (0x21, 10, 0) if id <= POINTER => Ack,
            (0xa1, 2, 0) if id <= POINTER => Data(copy(reply, &[0])),
            _ => NotHandled,
        }
    }

    fn poll_in(&self, endpoint: u8, buf: &mut [u8]) -> Option<usize> {
        if endpoint != EP || buf.is_empty() {
            return None;
        }
        let mut state = self.state();
        state.ready = true;
        let report = state.pending.pop_front()?;
        let n = report.write(buf);
        if state.pending.is_empty() {
            self.drained.notify_all();
        }
        Some(n)
    }

    fn on_link(&self, event: LinkEvent) {
        if matches!(event, LinkEvent::Reset | LinkEvent::Disconnected | LinkEvent::Configured(0)) {
            *self.state() = State::default(); // never replay keystrokes to another import
            self.drained.notify_all();
        }
    }
}

/// A USB keyboard and five-button mouse. Clones share one device. Input methods return `false`
/// before the host starts reading, for unsupported controls, or on release of a control that
/// isn't down (e.g. after a USB reset). Input is never saved for delivery to a different host.
/// Repeated key-downs are ignored: the OS does typematic repeat.
#[derive(Clone)]
pub struct KeyboardMouse {
    device: VirtualDevice<Hid>,
}

impl KeyboardMouse {
    pub fn new() -> Self {
        Self { device: VirtualDevice::new(Hid { info: info(), state: Mutex::default(), drained: Condvar::new() }) }
    }

    /// The generic device, for code that works with any [`UsbDevice`].
    pub fn device(&self) -> &VirtualDevice<impl UsbDevice> {
        &self.device
    }

    /// The host has submitted its first interrupt read since the last reset.
    pub fn is_ready(&self) -> bool {
        self.device.device().state().ready
    }

    /// Waits at most `timeout` for queued reports to be taken by the USB/IP link, e.g. before
    /// unplugging. Does not wait for an application on the host to process the input.
    pub fn wait_idle(&self, timeout: Duration) -> bool {
        let hid = self.device.device();
        let (s, _) = hid
            .drained
            .wait_timeout_while(hid.state(), timeout, |s| !s.pending.is_empty())
            .unwrap_or_else(PoisonError::into_inner);
        s.pending.is_empty()
    }

    fn update(&self, change: impl FnOnce(&mut State) -> bool) -> bool {
        {
            let mut s = self.device.device().state();
            if !s.ready || !change(&mut s) {
                return false;
            }
        }
        self.device.notify_in(EP); // never take the link lock under the state lock
        true
    }

    pub fn key(&self, key: HidKey, down: bool) -> bool {
        self.update(|s| {
            match key {
                HidKey::Keyboard(usage) => {
                    let bit = match usage {
                        0xe0..=0xe7 => usage - 0xe0,
                        4..=0xa3 => usage + 4,
                        _ => return false,
                    };
                    let byte = &mut s.keys[usize::from(bit / 8)];
                    if !set_bit(byte, bit % 8, down) {
                        return down;
                    }
                    s.enqueue(Report::Keyboard(s.keys));
                }
                HidKey::Consumer(usage @ 1..=0x23f) => {
                    if s.consumer.contains(&usage) == down {
                        return down;
                    }
                    let target = if down { 0 } else { usage };
                    let Some(slot) = s.consumer.iter_mut().find(|v| **v == target) else { return false };
                    *slot = if down { usage } else { 0 };
                    s.enqueue(Report::Consumer(s.consumer));
                }
                _ => return false,
            }
            true
        })
    }

    /// HID button numbers 1..=5: left, right, middle, back, forward.
    pub fn button(&self, button: u8, down: bool) -> bool {
        self.update(|s| {
            if !(1..=5).contains(&button) {
                return false;
            }
            if !set_bit(&mut s.buttons, button - 1, down) {
                return down;
            }
            s.enqueue(s.mouse(0, 0, 0, 0));
            true
        })
    }

    pub fn move_relative(&self, dx: i16, dy: i16) -> bool {
        self.update(|s| {
            s.enqueue(s.mouse(dx, dy, 0, 0));
            true
        })
    }

    /// Normalized 0..=65535 per axis, mapped to the HID pointer's 15-bit range.
    pub fn move_absolute(&self, x: u16, y: u16) -> bool {
        self.update(|s| {
            s.position = (x, y);
            s.enqueue(Report::Pointer(x, y));
            true
        })
    }

    /// Positive right/up, 120 per detent. Fractions accumulate on hosts without high-resolution scrolling.
    pub fn scroll(&self, dx: i16, dy: i16) -> bool {
        self.update(|s| {
            let wheel = s.scroll(0, dy);
            let pan = s.scroll(1, dx);
            if wheel != 0 {
                s.enqueue(s.mouse(0, 0, wheel, 0));
            }
            if pan != 0 {
                s.enqueue(s.mouse(0, 0, 0, pan));
            }
            true
        })
    }

    /// Release every key and button, and forget any partial wheel detents.
    pub fn release_all(&self) {
        self.update(|s| {
            if s.keys != [0; 21] {
                s.keys.fill(0);
                s.enqueue(Report::Keyboard(s.keys));
            }
            if s.consumer != [0; 4] {
                s.consumer.fill(0);
                s.enqueue(Report::Consumer(s.consumer));
            }
            if s.buttons != 0 {
                s.buttons = 0;
                s.enqueue(s.mouse(0, 0, 0, 0));
            }
            s.remainder = [0; 2];
            true
        });
    }
}

fn set_bit(byte: &mut u8, bit: u8, down: bool) -> bool {
    let before = *byte;
    *byte = (before & !(1 << bit)) | (u8::from(down) << bit);
    *byte != before
}

impl Default for KeyboardMouse {
    fn default() -> Self {
        Self::new()
    }
}

impl Pluggable for KeyboardMouse {
    fn as_any_device(&self) -> AnyDevice {
        self.device().as_any_device()
    }
}

impl fmt::Debug for KeyboardMouse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("KeyboardMouse").field("ready", &self.is_ready()).finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn poll(hid: &KeyboardMouse) -> Option<Vec<u8>> {
        let mut buf = [0; 32];
        hid.device().device().poll_in(EP, &mut buf).map(|n| buf[..n].to_vec())
    }

    #[test]
    fn fractions_accumulate_per_axis_and_clear_on_release() {
        let hid = KeyboardMouse::new();
        assert_eq!(poll(&hid), None);
        hid.scroll(50, -60);
        assert_eq!(poll(&hid), None);
        hid.scroll(0, -60);
        assert_eq!(&poll(&hid).unwrap()[6..], &[255, 255, 0, 0]);
        hid.scroll(70, 60);
        assert_eq!(&poll(&hid).unwrap()[6..], &[0, 0, 1, 0]);
        hid.release_all();
        hid.scroll(0, 60);
        assert_eq!(poll(&hid), None);
    }

    #[test]
    fn rollover_reset_and_a_stalled_host() {
        let hid = KeyboardMouse::new();
        assert_eq!(poll(&hid), None);
        assert!(!hid.key(HidKey::Keyboard(0), true));
        assert!(!hid.button(6, true));
        for usage in 4..12 {
            assert!(hid.key(HidKey::Keyboard(usage), true));
            assert_eq!(poll(&hid).unwrap()[2], ((1u16 << (usage - 3)) - 1) as u8);
        }
        hid.button(1, true);
        for _ in 0..MAX_PENDING {
            hid.move_relative(1, 2);
        }
        assert!(!hid.wait_idle(Duration::ZERO));
        assert_eq!(&poll(&hid).unwrap()[..3], &[KEYBOARD, 0, 255]);
        assert_eq!(poll(&hid).unwrap()[0], CONSUMER);
        assert_eq!(&poll(&hid).unwrap()[..2], &[MOUSE, 1]);
        hid.device().device().on_link(LinkEvent::Reset);
        assert!(!hid.is_ready());
        assert_eq!(poll(&hid), None);
        assert!(!hid.button(1, false));
        assert!(!hid.key(HidKey::Keyboard(4), false));
    }
}
