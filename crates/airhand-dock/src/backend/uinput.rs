//! Linux without root: the dock drives the device itself and exposes it through uinput, the way
//! the kernel's own driver would.
//!
//! vhci-hcd needs root to attach a device. uinput only needs access to `/dev/uinput`, which
//! desktop distributions commonly give the user at the seat (Steam's udev rules do, for one). So
//! when vhci-hcd cannot be used, the dock plays the USB host as well: one end of a socket pair
//! goes to the device's USB/IP link as usual, and a thread on the other end speaks USB/IP to it
//! like vhci-hcd does (configuration, interrupt transfers) and does what the kernel's `xpad`
//! driver would do with the result: input reports become evdev events of a uinput device, and
//! force feedback uploaded to that device becomes the pad's rumble command. Programs see the same
//! input device either way: name, ids, buttons, axes (Y pointing down) and rumble.
//!
//! The device model and the link are the same as with every other backend; only devices this
//! module has a driver for can be plugged (the Xbox 360 controller).

// Elsewhere only the platform-independent parts are built, for their tests.
#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

use std::collections::HashMap;
use std::time::{Duration, Instant};

use crate::usb::{DeviceInfo, EndpointKind};

/// Whether this backend can drive `info`: an Xbox 360 class pad (vendor-specific interface
/// FF/5D/01 with interrupt endpoints IN 1 and OUT 1), which is what xpad binds.
pub(crate) fn is_xbox360(info: &DeviceInfo) -> bool {
    let interrupt = |address| info.endpoint(address).is_some_and(|e| e.kind == EndpointKind::Interrupt);
    info.interface_classes().next() == Some((0xFF, 0x5D, 0x01)) && interrupt(xpad::EP_IN) && interrupt(xpad::EP_OUT)
}

/// What xpad makes of an Xbox 360 pad: evdev capabilities and the events for one input report.
pub(crate) mod xpad {
    pub(crate) const EP_IN: u8 = 0x81;
    pub(crate) const EP_OUT: u8 = 0x01;

    pub(crate) const EV_SYN: u16 = 0x00;
    pub(crate) const EV_KEY: u16 = 0x01;
    pub(crate) const EV_ABS: u16 = 0x03;
    pub(crate) const SYN_REPORT: u16 = 0x00;

    const BTN_A: u16 = 0x130;
    const BTN_B: u16 = 0x131;
    const BTN_X: u16 = 0x133;
    const BTN_Y: u16 = 0x134;
    const BTN_TL: u16 = 0x136;
    const BTN_TR: u16 = 0x137;
    const BTN_SELECT: u16 = 0x13A;
    const BTN_START: u16 = 0x13B;
    const BTN_MODE: u16 = 0x13C;
    const BTN_THUMBL: u16 = 0x13D;
    const BTN_THUMBR: u16 = 0x13E;

    const ABS_X: u16 = 0x00;
    const ABS_Y: u16 = 0x01;
    const ABS_Z: u16 = 0x02;
    const ABS_RX: u16 = 0x03;
    const ABS_RY: u16 = 0x04;
    const ABS_RZ: u16 = 0x05;
    const ABS_HAT0X: u16 = 0x10;
    const ABS_HAT0Y: u16 = 0x11;

    /// Keys and the bit of the report's button field (bytes 2-3, little endian) behind each.
    pub(crate) const KEYS: [(u16, u16); 11] = [
        (BTN_A, 0x1000),
        (BTN_B, 0x2000),
        (BTN_X, 0x4000),
        (BTN_Y, 0x8000),
        (BTN_TL, 0x0100),
        (BTN_TR, 0x0200),
        (BTN_SELECT, 0x0020),
        (BTN_START, 0x0010),
        (BTN_MODE, 0x0400),
        (BTN_THUMBL, 0x0040),
        (BTN_THUMBR, 0x0080),
    ];

    /// An absolute axis: code, minimum, maximum, fuzz, flat (`input_set_abs_params` in xpad).
    #[derive(Clone, Copy, Debug)]
    pub(crate) struct Axis {
        pub(crate) code: u16,
        pub(crate) min: i32,
        pub(crate) max: i32,
        pub(crate) fuzz: i32,
        pub(crate) flat: i32,
    }

    const fn stick(code: u16) -> Axis {
        Axis { code, min: -32768, max: 32767, fuzz: 16, flat: 128 }
    }

    const fn trigger(code: u16) -> Axis {
        Axis { code, min: 0, max: 255, fuzz: 0, flat: 0 }
    }

    const fn hat(code: u16) -> Axis {
        Axis { code, min: -1, max: 1, fuzz: 0, flat: 0 }
    }

    pub(crate) const AXES: [Axis; 8] = [
        stick(ABS_X),
        stick(ABS_Y),
        trigger(ABS_Z),
        stick(ABS_RX),
        stick(ABS_RY),
        trigger(ABS_RZ),
        hat(ABS_HAT0X),
        hat(ABS_HAT0Y),
    ];

    /// The name xpad gives the pad: programs and controller databases know pads by it.
    pub(crate) fn name(vendor: u16, product: u16) -> &'static str {
        match (vendor, product) {
            (0x045E, 0x028E) => "Microsoft X-Box 360 pad",
            _ => "Generic X-Box pad",
        }
    }

    /// One report as evdev events (type, code, value), as `xpad360_process_packet` reports it:
    /// sticks with Y inverted (evdev's Y points down), triggers as axes, the D-pad as a hat.
    /// `None` for anything but a 20-byte input report.
    pub(crate) fn events(report: &[u8]) -> Option<[(u16, u16, i32); 19]> {
        if report.len() < 14 || report[0] != 0x00 || report[1] != 0x14 {
            return None;
        }
        let buttons = u16::from_le_bytes([report[2], report[3]]);
        let pressed = |bit: u16| i32::from(buttons & bit != 0);
        let axis = |at: usize| i32::from(i16::from_le_bytes([report[at], report[at + 1]]));
        // `~value`, as xpad does: 32767 (up) becomes -32768, -32768 (down) becomes 32767.
        let inverted = |at: usize| !axis(at);
        let mut out = [(0, 0, 0); 19];
        for (slot, (code, bit)) in out.iter_mut().zip(KEYS) {
            *slot = (EV_KEY, code, pressed(bit));
        }
        out[11..].copy_from_slice(&[
            (EV_ABS, ABS_X, axis(6)),
            (EV_ABS, ABS_Y, inverted(8)),
            (EV_ABS, ABS_RX, axis(10)),
            (EV_ABS, ABS_RY, inverted(12)),
            (EV_ABS, ABS_Z, i32::from(report[4])),
            (EV_ABS, ABS_RZ, i32::from(report[5])),
            (EV_ABS, ABS_HAT0X, pressed(0x0008) - pressed(0x0004)),
            (EV_ABS, ABS_HAT0Y, pressed(0x0002) - pressed(0x0001)),
        ]);
        Some(out)
    }

    /// The pad's rumble command for motor speeds 0-255.
    pub(crate) fn rumble(large: u8, small: u8) -> [u8; 8] {
        [0x00, 0x08, 0x00, large, small, 0x00, 0x00, 0x00]
    }
}

/// How many force feedback effects a program may upload (xpad: ff-memless's 16).
pub(crate) const MAX_EFFECTS: u32 = 16;

/// A rumble effect as uploaded (`ff_effect` with `FF_RUMBLE`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Rumble {
    pub(crate) strong: u16,
    pub(crate) weak: u16,
    /// How long one play lasts; 0: until stopped.
    pub(crate) length: Duration,
    /// How long after the play request it starts.
    pub(crate) delay: Duration,
}

#[derive(Clone, Copy, Debug)]
struct Playing {
    start: Instant,
    end: Option<Instant>,
}

/// Uploaded rumble effects and which of them play, combined into motor speeds the way the
/// kernel's ff-memless does for xpad: magnitudes scaled by the gain and summed, capped.
#[derive(Debug)]
pub(crate) struct Effects {
    uploaded: HashMap<i16, Rumble>,
    playing: HashMap<i16, Playing>,
    gain: u16,
}

impl Default for Effects {
    fn default() -> Self {
        Self { uploaded: HashMap::new(), playing: HashMap::new(), gain: u16::MAX }
    }
}

impl Effects {
    /// A program uploaded (or changed) effect `id`.
    pub(crate) fn upload(&mut self, id: i16, effect: Rumble) {
        self.uploaded.insert(id, effect);
    }

    pub(crate) fn erase(&mut self, id: i16) {
        self.uploaded.remove(&id);
        self.playing.remove(&id);
    }

    /// `EV_FF` for effect `id`: play it `count` times (0 stops it).
    pub(crate) fn play(&mut self, id: i16, count: i32, now: Instant) {
        let Some(effect) = self.uploaded.get(&id).filter(|_| count > 0) else {
            self.playing.remove(&id);
            return;
        };
        let start = now + effect.delay;
        let end = (!effect.length.is_zero()).then(|| start + effect.length * count.unsigned_abs());
        self.playing.insert(id, Playing { start, end });
    }

    /// `EV_FF` / `FF_GAIN`.
    pub(crate) fn set_gain(&mut self, gain: i32) {
        self.gain = gain.clamp(0, i32::from(u16::MAX)) as u16;
    }

    /// Motor speeds (large, small) at `now`, and when they may change next.
    pub(crate) fn level(&mut self, now: Instant) -> ((u8, u8), Option<Instant>) {
        self.playing.retain(|_, p| p.end.is_none_or(|end| end > now));
        let (mut strong, mut weak, mut next) = (0u32, 0u32, None::<Instant>);
        let gain = u32::from(self.gain);
        for (id, p) in &self.playing {
            let pending = p.start > now;
            for t in [pending.then_some(p.start), p.end].into_iter().flatten() {
                next = Some(next.map_or(t, |n| n.min(t)));
            }
            if pending {
                continue;
            }
            if let Some(e) = self.uploaded.get(id) {
                strong += u32::from(e.strong) * gain / 0xFFFF;
                weak += u32::from(e.weak) * gain / 0xFFFF;
            }
        }
        let speed = |m: u32| (m.min(0xFFFF) >> 8) as u8;
        ((speed(strong), speed(weak)), next)
    }
}

#[cfg(target_os = "linux")]
pub(crate) use imp::{Uinput, probe};

#[cfg(target_os = "linux")]
mod imp {
    use std::collections::HashMap;
    use std::fs::{File, OpenOptions};
    use std::io::{self, Read, Write};
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::net::UnixStream;
    use std::sync::{Mutex, PoisonError, mpsc};
    use std::thread::{self, JoinHandle};
    use std::time::{Duration, Instant};

    use super::{Effects, MAX_EFFECTS, Rumble, is_xbox360, xpad};
    use crate::backend::{Attached, Backend, BackendKind, BackendStatus};
    use crate::dock::DockOptions;
    use crate::error::{Error, ErrorKind, Result};
    use crate::usb::{AnyDevice, DeviceInfo};
    use crate::usbip::DeviceId;
    use crate::usbip::link;
    use crate::usbip::proto::{self, HEADER_LEN};
    use crate::usbip::stream::Stream;

    const PATHS: [&str; 2] = ["/dev/uinput", "/dev/input/uinput"];

    const EV_FF: u16 = 0x15;
    const EV_UINPUT: u16 = 0x0101;
    const UI_FF_UPLOAD: u16 = 1;
    const UI_FF_ERASE: u16 = 2;
    const FF_RUMBLE: u16 = 0x50;
    const FF_GAIN: u16 = 0x60;
    const BUS_USB: u16 = 0x03;

    /// `_IOC` as on x86, ARM, RISC-V and most other architectures.
    const fn ioc(dir: u32, nr: u32, size: usize) -> libc::Ioctl {
        ((dir << 30) | ((size as u32) << 16) | ((b'U' as u32) << 8) | nr) as libc::Ioctl
    }
    const NONE: u32 = 0;
    const WRITE: u32 = 1;
    const READ: u32 = 2;
    const UI_DEV_CREATE: libc::Ioctl = ioc(NONE, 1, 0);
    const UI_DEV_DESTROY: libc::Ioctl = ioc(NONE, 2, 0);
    const UI_DEV_SETUP: libc::Ioctl = ioc(WRITE, 3, size_of::<libc::uinput_setup>());
    const UI_ABS_SETUP: libc::Ioctl = ioc(WRITE, 4, size_of::<libc::uinput_abs_setup>());
    const UI_SET_EVBIT: libc::Ioctl = ioc(WRITE, 100, size_of::<libc::c_int>());
    const UI_SET_KEYBIT: libc::Ioctl = ioc(WRITE, 101, size_of::<libc::c_int>());
    const UI_SET_ABSBIT: libc::Ioctl = ioc(WRITE, 103, size_of::<libc::c_int>());
    const UI_SET_FFBIT: libc::Ioctl = ioc(WRITE, 107, size_of::<libc::c_int>());
    const UI_BEGIN_FF_UPLOAD: libc::Ioctl = ioc(READ | WRITE, 200, size_of::<libc::uinput_ff_upload>());
    const UI_END_FF_UPLOAD: libc::Ioctl = ioc(WRITE, 201, size_of::<libc::uinput_ff_upload>());
    const UI_BEGIN_FF_ERASE: libc::Ioctl = ioc(READ | WRITE, 202, size_of::<libc::uinput_ff_erase>());
    const UI_END_FF_ERASE: libc::Ioctl = ioc(WRITE, 203, size_of::<libc::uinput_ff_erase>());

    /// How long a write to the device's link may wait for room.
    const WRITE_WAIT: Duration = Duration::from_secs(2);

    fn find() -> Option<&'static str> {
        PATHS.into_iter().find(|p| std::path::Path::new(p).exists())
    }

    fn accessible(path: &str) -> bool {
        let Ok(c) = std::ffi::CString::new(path) else { return false };
        // SAFETY: `c` is a valid NUL-terminated path.
        unsafe { libc::access(c.as_ptr(), libc::R_OK | libc::W_OK) == 0 }
    }

    pub(crate) fn probe() -> BackendStatus {
        let kind = BackendKind::Uinput;
        let Some(path) = find() else {
            return BackendStatus::unavailable(
                kind,
                ErrorKind::BackendUnavailable,
                "uinput is not available; run `sudo modprobe uinput`",
            );
        };
        let driver = format!("uinput ({path})");
        if accessible(path) {
            BackendStatus::available(kind, driver)
        } else {
            BackendStatus::unavailable(
                kind,
                ErrorKind::PermissionDenied,
                format!("{path} is not accessible to this user; allow it with a udev rule (see the README)"),
            )
            .with_driver(driver)
        }
    }

    pub(crate) struct Uinput {
        path: &'static str,
        attach_timeout: Duration,
        /// The host thread of each plugged device; joined when it is unplugged.
        hosts: Mutex<HashMap<DeviceId, JoinHandle<()>>>,
    }

    impl Uinput {
        pub(crate) fn new(options: &DockOptions) -> Result<Self> {
            let path = find().ok_or_else(|| {
                Error::new(ErrorKind::BackendUnavailable, "uinput is not available; run `sudo modprobe uinput`")
            })?;
            Ok(Self { path, attach_timeout: options.attach_timeout, hosts: Mutex::new(HashMap::new()) })
        }
    }

    impl Backend for Uinput {
        fn kind(&self) -> BackendKind {
            BackendKind::Uinput
        }

        fn attach(&self, id: DeviceId, device: &AnyDevice) -> Result<Attached> {
            if !is_xbox360(device.info()) {
                return Err(Error::new(ErrorKind::Unsupported, "the uinput backend only drives Xbox 360 controllers"));
            }
            let input = InputDevice::create(self.path, device.info())?;
            let (ours, theirs) = UnixStream::pair().map_err(|e| Error::io("cannot create a socket pair", e))?;
            let stream = Stream::Unix(ours);
            let generation =
                device.0.link.claim(&stream)?.ok_or_else(|| {
                    Error::new(ErrorKind::InvalidArgument, "the device is already connected to a host")
                })?;
            let core = device.0.clone();
            let served =
                thread::Builder::new().name(format!("ahd-link-{id}")).stack_size(256 * 1024).spawn(move || {
                    if let Err(e) = link::serve(&*core, stream, generation, None) {
                        log::debug!("uinput device connection ended: {e}");
                    }
                });
            if let Err(e) = served {
                device.0.link.release(generation);
                return Err(Error::io("cannot start the device thread", e));
            }
            let devid = id.devid();
            let (ready_tx, ready) = mpsc::channel();
            let host =
                thread::Builder::new().name(format!("ahd-uinput-{id}")).stack_size(256 * 1024).spawn(move || {
                    let mut host = Host::new(theirs, input, devid, ready_tx);
                    if let Err(e) = host.run() {
                        log::debug!("uinput host of {devid:#x} ended: {e}");
                    }
                });
            let host = match host {
                Ok(host) => host,
                Err(e) => {
                    device.0.link.kick();
                    return Err(Error::io("cannot start the uinput host thread", e));
                }
            };
            // Like the kernel, return once the device is configured (its first report follows).
            if ready.recv_timeout(self.attach_timeout).is_err() {
                device.0.link.kick();
                let _ = host.join();
                return Err(Error::new(ErrorKind::AttachFailed, "the device did not accept its configuration"));
            }
            self.hosts.lock().unwrap_or_else(PoisonError::into_inner).insert(id, host);
            Ok(Attached::default())
        }

        fn detach(&self, id: DeviceId, device: &AnyDevice, _attached: &Attached) {
            // The link closes its end; the host thread sees the connection end and removes the
            // input device before it exits.
            device.0.link.kick();
            let host = self.hosts.lock().unwrap_or_else(PoisonError::into_inner).remove(&id);
            if host.is_some_and(|h| h.join().is_err()) {
                log::warn!("the uinput host thread of {id} panicked");
            }
        }
    }

    fn ioctl_value(file: &File, request: libc::Ioctl, value: u16) -> io::Result<()> {
        // SAFETY: these requests take an int by value.
        let r = unsafe { libc::ioctl(file.as_raw_fd(), request, libc::c_int::from(value)) };
        if r < 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
    }

    fn ioctl_ptr<T>(file: &File, request: libc::Ioctl, arg: &mut T) -> io::Result<()> {
        // SAFETY: `request` reads (and, for _IOWR, writes) exactly one `T`, the size encoded in it.
        let r = unsafe { libc::ioctl(file.as_raw_fd(), request, std::ptr::from_mut(arg)) };
        if r < 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
    }

    /// The evdev device, created through uinput. Removed when dropped.
    struct InputDevice {
        file: File,
    }

    impl InputDevice {
        fn create(path: &str, info: &DeviceInfo) -> Result<Self> {
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(path)
                .map_err(|e| Error::io(format!("cannot open {path}"), e))?;
            let setup = || -> io::Result<()> {
                for ev in [xpad::EV_KEY, xpad::EV_ABS, EV_FF] {
                    ioctl_value(&file, UI_SET_EVBIT, ev)?;
                }
                for (code, _) in xpad::KEYS {
                    ioctl_value(&file, UI_SET_KEYBIT, code)?;
                }
                for a in xpad::AXES {
                    ioctl_value(&file, UI_SET_ABSBIT, a.code)?;
                    // SAFETY: plain data; all zero is valid.
                    let mut abs: libc::uinput_abs_setup = unsafe { std::mem::zeroed() };
                    abs.code = a.code;
                    abs.absinfo.minimum = a.min;
                    abs.absinfo.maximum = a.max;
                    abs.absinfo.fuzz = a.fuzz;
                    abs.absinfo.flat = a.flat;
                    ioctl_ptr(&file, UI_ABS_SETUP, &mut abs)?;
                }
                for ff in [FF_RUMBLE, FF_GAIN] {
                    ioctl_value(&file, UI_SET_FFBIT, ff)?;
                }
                // SAFETY: plain data; all zero is valid.
                let mut dev: libc::uinput_setup = unsafe { std::mem::zeroed() };
                dev.id = libc::input_id {
                    bustype: BUS_USB,
                    vendor: info.vendor_id(),
                    product: info.product_id(),
                    version: info.bcd_device(),
                };
                let name = xpad::name(info.vendor_id(), info.product_id());
                for (d, s) in dev.name.iter_mut().zip(name.bytes()) {
                    *d = s as libc::c_char;
                }
                dev.ff_effects_max = MAX_EFFECTS;
                ioctl_ptr(&file, UI_DEV_SETUP, &mut dev)?;
                // SAFETY: takes no argument.
                if unsafe { libc::ioctl(file.as_raw_fd(), UI_DEV_CREATE) } < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            };
            setup().map_err(|e| Error::io("cannot create the uinput device (Linux 4.5 or later is needed)", e))?;
            Ok(Self { file })
        }

        /// Writes events followed by a SYN_REPORT, in one write.
        fn emit(&self, events: &[(u16, u16, i32)]) -> io::Result<()> {
            let size = size_of::<libc::input_event>();
            let mut buf = Vec::with_capacity((events.len() + 1) * size);
            for &(type_, code, value) in events.iter().chain([&(xpad::EV_SYN, xpad::SYN_REPORT, 0)]) {
                // SAFETY: plain data; all zero is valid (uinput stamps the time).
                let mut ev: libc::input_event = unsafe { std::mem::zeroed() };
                ev.type_ = type_;
                ev.code = code;
                ev.value = value;
                // SAFETY: `ev` is `size` initialized bytes of plain data.
                buf.extend_from_slice(unsafe { std::slice::from_raw_parts((&raw const ev).cast::<u8>(), size) });
            }
            (&self.file).write_all(&buf)
        }

        /// The next event a program sent the device (force feedback), if any.
        fn next_event(&self) -> io::Result<Option<libc::input_event>> {
            // SAFETY: plain data; all zero is valid.
            let mut ev: libc::input_event = unsafe { std::mem::zeroed() };
            let size = size_of::<libc::input_event>();
            // SAFETY: `ev` is `size` writable bytes.
            let buf = unsafe { std::slice::from_raw_parts_mut((&raw mut ev).cast::<u8>(), size) };
            match (&self.file).read(buf) {
                Ok(n) if n == size => Ok(Some(ev)),
                Ok(n) => Err(io::Error::other(format!("short read of {n} bytes from uinput"))),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(None),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => Ok(None),
                Err(e) => Err(e),
            }
        }
    }

    impl Drop for InputDevice {
        fn drop(&mut self) {
            // SAFETY: takes no argument. Closing the file would remove the device as well.
            unsafe { libc::ioctl(self.file.as_raw_fd(), UI_DEV_DESTROY) };
        }
    }

    /// The USB host of one device: a USB/IP client on one end of the socket pair, plus what xpad
    /// does with the device. Runs on its own thread until the connection ends.
    struct Host {
        sock: UnixStream,
        input: InputDevice,
        devid: u32,
        seq: u32,
        /// The interrupt IN request waiting for a report.
        pending_in: Option<u32>,
        /// SET_CONFIGURATION, and who waits for it to succeed.
        configure: Option<(u32, mpsc::Sender<()>)>,
        rx: Vec<u8>,
        effects: Effects,
        /// Motor speeds last sent to the device.
        rumble: (u8, u8),
    }

    impl Host {
        fn new(sock: UnixStream, input: InputDevice, devid: u32, ready: mpsc::Sender<()>) -> Self {
            Self {
                sock,
                input,
                devid,
                seq: 0,
                pending_in: None,
                configure: Some((0, ready)),
                rx: Vec::with_capacity(4096),
                effects: Effects::default(),
                rumble: (0, 0),
            }
        }

        fn run(&mut self) -> io::Result<()> {
            self.sock.set_nonblocking(true)?;
            // SET_CONFIGURATION(1), then wait for reports.
            let seq = self.submit(0, false, [0x00, 0x09, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00], &[])?;
            if let Some(c) = &mut self.configure {
                c.0 = seq;
            }
            self.submit_in()?;
            loop {
                let now = Instant::now();
                let (level, next) = self.effects.level(now);
                if level != self.rumble {
                    self.rumble = level;
                    let command = xpad::rumble(level.0, level.1);
                    self.submit(u32::from(xpad::EP_OUT), false, [0; 8], &command)?;
                }
                let timeout = next.map_or(-1, |t| {
                    let ms = t.saturating_duration_since(now).as_micros().div_ceil(1000);
                    ms.min(i32::MAX as u128) as i32
                });
                let mut fds = [
                    libc::pollfd { fd: self.sock.as_raw_fd(), events: libc::POLLIN, revents: 0 },
                    libc::pollfd { fd: self.input.file.as_raw_fd(), events: libc::POLLIN, revents: 0 },
                ];
                // SAFETY: two valid pollfds.
                if unsafe { libc::poll(fds.as_mut_ptr(), 2, timeout) } < 0 {
                    let e = io::Error::last_os_error();
                    if e.kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    return Err(e);
                }
                if fds[0].revents != 0 && !self.read_link()? {
                    return Ok(());
                }
                if fds[1].revents & libc::POLLIN != 0 {
                    self.read_input()?;
                } else if fds[1].revents & (libc::POLLERR | libc::POLLHUP) != 0 {
                    return Err(io::Error::other("the uinput device failed"));
                }
            }
        }

        fn submit_in(&mut self) -> io::Result<()> {
            let seq = self.submit(u32::from(xpad::EP_IN & 0x0F), true, [0; 8], &[])?;
            self.pending_in = Some(seq);
            Ok(())
        }

        /// Sends a CMD_SUBMIT; IN transfers ask for 32 bytes. Returns its sequence number.
        fn submit(&mut self, ep: u32, dir_in: bool, setup: [u8; 8], out: &[u8]) -> io::Result<u32> {
            self.seq = self.seq.wrapping_add(1).max(1);
            let len = if dir_in { 32 } else { out.len() as u32 };
            let mut msg = [0u8; HEADER_LEN + 8];
            let put = |b: &mut [u8], at: usize, v: u32| b[at..at + 4].copy_from_slice(&v.to_be_bytes());
            put(&mut msg, 0, proto::CMD_SUBMIT);
            put(&mut msg, 4, self.seq);
            put(&mut msg, 8, self.devid);
            put(&mut msg, 12, u32::from(dir_in));
            put(&mut msg, 16, ep);
            put(&mut msg, 24, len);
            put(&mut msg, 36, if ep == 0 { 0 } else { 4 });
            msg[40..48].copy_from_slice(&setup);
            let n = out.len().min(8);
            msg[HEADER_LEN..HEADER_LEN + n].copy_from_slice(&out[..n]);
            self.write(&msg[..HEADER_LEN + n])?;
            Ok(self.seq)
        }

        /// Writes the whole message, waiting (briefly) for room if the link is behind.
        fn write(&mut self, mut bytes: &[u8]) -> io::Result<()> {
            let deadline = Instant::now() + WRITE_WAIT;
            while !bytes.is_empty() {
                match (&self.sock).write(bytes) {
                    Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                    Ok(n) => bytes = &bytes[n..],
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        let left = deadline.saturating_duration_since(Instant::now());
                        if left.is_zero() {
                            return Err(io::ErrorKind::TimedOut.into());
                        }
                        let mut fd = libc::pollfd { fd: self.sock.as_raw_fd(), events: libc::POLLOUT, revents: 0 };
                        // SAFETY: one valid pollfd.
                        unsafe { libc::poll(&mut fd, 1, left.as_millis().clamp(1, 1000) as i32) };
                    }
                    Err(e) => return Err(e),
                }
            }
            Ok(())
        }

        /// Reads what the link sent and handles every complete reply. `false`: the link closed.
        fn read_link(&mut self) -> io::Result<bool> {
            let mut chunk = [0u8; 4096];
            loop {
                match (&self.sock).read(&mut chunk) {
                    Ok(0) => return Ok(false),
                    Ok(n) => self.rx.extend_from_slice(&chunk[..n]),
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    Err(e) => return Err(e),
                }
            }
            let mut at = 0;
            while self.rx.len() - at >= HEADER_LEN {
                let h = &self.rx[at..at + HEADER_LEN];
                let be32 = |i: usize| u32::from_be_bytes([h[i], h[i + 1], h[i + 2], h[i + 3]]);
                let (command, seq, status, actual) = (be32(0), be32(4), be32(20) as i32, be32(24) as usize);
                let is_in = command == proto::RET_SUBMIT && self.pending_in == Some(seq);
                let len = if is_in { actual } else { 0 };
                if self.rx.len() - at < HEADER_LEN + len {
                    break;
                }
                if is_in {
                    self.pending_in = None;
                    if status != 0 {
                        return Err(io::Error::other(format!("the input endpoint failed with status {status}")));
                    }
                    let start = at + HEADER_LEN;
                    if let Some(events) = xpad::events(&self.rx[start..start + len]) {
                        self.input.emit(&events)?;
                    }
                    self.submit_in()?;
                } else if command == proto::RET_SUBMIT && self.configure.as_ref().is_some_and(|c| c.0 == seq) {
                    let (_, ready) = self.configure.take().expect("checked above");
                    if status != 0 {
                        return Err(io::Error::other(format!("SET_CONFIGURATION failed with status {status}")));
                    }
                    let _ = ready.send(());
                } else if command == proto::RET_SUBMIT && status != 0 {
                    log::debug!("uinput host: request {seq} failed with status {status}");
                }
                at += HEADER_LEN + len;
            }
            self.rx.drain(..at);
            Ok(true)
        }

        /// Handles what programs sent the input device: force feedback uploads, erasures, plays.
        fn read_input(&mut self) -> io::Result<()> {
            while let Some(ev) = self.input.next_event()? {
                match (ev.type_, ev.code) {
                    (EV_UINPUT, UI_FF_UPLOAD) => self.upload(ev.value as u32)?,
                    (EV_UINPUT, UI_FF_ERASE) => self.erase(ev.value as u32)?,
                    (EV_FF, FF_GAIN) => self.effects.set_gain(ev.value),
                    (EV_FF, id) => self.effects.play(id as i16, ev.value, Instant::now()),
                    _ => {}
                }
            }
            Ok(())
        }

        fn upload(&mut self, request_id: u32) -> io::Result<()> {
            // SAFETY: plain data; all zero is valid.
            let mut up: libc::uinput_ff_upload = unsafe { std::mem::zeroed() };
            up.request_id = request_id;
            ioctl_ptr(&self.input.file, UI_BEGIN_FF_UPLOAD, &mut up)?;
            let e = &up.effect;
            up.retval = if e.type_ == FF_RUMBLE {
                // The union starts with ff_rumble_effect: strong_magnitude, weak_magnitude.
                // SAFETY: `u` is at least 4 bytes and suitably aligned for u16.
                let [strong, weak]: [u16; 2] = unsafe { std::ptr::read((&raw const e.u).cast()) };
                self.effects.upload(
                    e.id,
                    Rumble {
                        strong,
                        weak,
                        length: Duration::from_millis(u64::from(e.replay.length)),
                        delay: Duration::from_millis(u64::from(e.replay.delay)),
                    },
                );
                0
            } else {
                -libc::EINVAL
            };
            ioctl_ptr(&self.input.file, UI_END_FF_UPLOAD, &mut up)
        }

        fn erase(&mut self, request_id: u32) -> io::Result<()> {
            // SAFETY: plain data; all zero is valid.
            let mut er: libc::uinput_ff_erase = unsafe { std::mem::zeroed() };
            er.request_id = request_id;
            ioctl_ptr(&self.input.file, UI_BEGIN_FF_ERASE, &mut er)?;
            self.effects.erase(er.effect_id as i16);
            er.retval = 0;
            ioctl_ptr(&self.input.file, UI_END_FF_ERASE, &mut er)
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        /// The request codes of linux/uinput.h on 64-bit targets.
        #[test]
        #[cfg(target_pointer_width = "64")]
        fn ioctl_numbers_match_the_header() {
            assert_eq!(UI_DEV_CREATE as u32, 0x5501);
            assert_eq!(UI_DEV_DESTROY as u32, 0x5502);
            assert_eq!(UI_DEV_SETUP as u32, 0x405C_5503);
            assert_eq!(UI_ABS_SETUP as u32, 0x401C_5504);
            assert_eq!(UI_SET_EVBIT as u32, 0x4004_5564);
            assert_eq!(UI_SET_FFBIT as u32, 0x4004_556B);
            assert_eq!(UI_BEGIN_FF_UPLOAD as u32, 0xC068_55C8);
            assert_eq!(UI_END_FF_UPLOAD as u32, 0x4068_55C9);
            assert_eq!(UI_BEGIN_FF_ERASE as u32, 0xC00C_55CA);
            assert_eq!(UI_END_FF_ERASE as u32, 0x400C_55CB);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_become_xpad_events() {
        let report = [
            0x00, 0x14, // input report, 20 bytes
            0x09, 0x14, // D-pad up + right, A, guide
            0x10, 0xFF, // triggers
            0x00, 0x80, // left x -32768
            0xFF, 0x7F, // left y 32767 (up)
            0x34, 0x12, // right x
            0x00, 0x80, // right y -32768 (down)
            0, 0, 0, 0, 0, 0,
        ];
        let events = xpad::events(&report).unwrap();
        let value = |kind: u16, code: u16| events.iter().find(|e| (e.0, e.1) == (kind, code)).unwrap().2;
        assert_eq!(value(xpad::EV_KEY, 0x130), 1, "A");
        assert_eq!(value(xpad::EV_KEY, 0x131), 0, "B");
        assert_eq!(value(xpad::EV_KEY, 0x13C), 1, "mode");
        assert_eq!(value(xpad::EV_ABS, 0x00), -32768);
        assert_eq!(value(xpad::EV_ABS, 0x01), -32768, "up is negative in evdev");
        assert_eq!(value(xpad::EV_ABS, 0x03), 0x1234);
        assert_eq!(value(xpad::EV_ABS, 0x04), 32767);
        assert_eq!((value(xpad::EV_ABS, 0x02), value(xpad::EV_ABS, 0x05)), (0x10, 0xFF));
        assert_eq!((value(xpad::EV_ABS, 0x10), value(xpad::EV_ABS, 0x11)), (1, -1));
        // Every capability is reported, each once.
        let mut codes: Vec<_> = events.iter().map(|e| (e.0, e.1)).collect();
        codes.sort_unstable();
        codes.dedup();
        assert_eq!(codes.len(), xpad::KEYS.len() + xpad::AXES.len());
        assert!(xpad::events(&[0x01, 0x03, 0x06]).is_none(), "not an input report");
        assert_eq!(xpad::rumble(0x80, 0x40), [0x00, 0x08, 0x00, 0x80, 0x40, 0, 0, 0]);
        assert_eq!(xpad::name(0x045E, 0x028E), "Microsoft X-Box 360 pad");
    }

    #[test]
    #[cfg(feature = "xbox360")]
    fn the_xbox_360_pad_is_driven() {
        use crate::usb::UsbDevice;
        let pad = crate::Xbox360::new();
        assert!(is_xbox360(pad.device().device().info()));
    }

    #[test]
    fn effects_combine_like_ff_memless() {
        let t0 = Instant::now();
        let ms = Duration::from_millis;
        let mut fx = Effects::default();
        assert_eq!(fx.level(t0), ((0, 0), None));
        fx.upload(0, Rumble { strong: 0x8000, weak: 0x4000, length: ms(100), delay: Duration::ZERO });
        fx.upload(1, Rumble { strong: 0x9000, weak: 0, length: Duration::ZERO, delay: ms(50) });
        fx.play(0, 1, t0);
        assert_eq!(fx.level(t0), ((0x80, 0x40), Some(t0 + ms(100))));
        fx.play(1, 1, t0);
        // Effect 1 starts 50 ms later; together they saturate the large motor.
        assert_eq!(fx.level(t0), ((0x80, 0x40), Some(t0 + ms(50))));
        assert_eq!(fx.level(t0 + ms(60)), ((0xFF, 0x40), Some(t0 + ms(100))));
        // Effect 0 ends; effect 1 plays until stopped.
        assert_eq!(fx.level(t0 + ms(100)), ((0x90, 0), None));
        fx.set_gain(0x8000);
        assert_eq!(fx.level(t0 + ms(200)), ((0x48, 0), None));
        fx.play(1, 0, t0 + ms(300));
        assert_eq!(fx.level(t0 + ms(300)), ((0, 0), None));
        // Repeats lengthen a play; erasing stops it.
        fx.set_gain(0xFFFF);
        fx.play(0, 3, t0);
        assert_eq!(fx.level(t0 + ms(250)).0, (0x80, 0x40));
        fx.erase(0);
        assert_eq!(fx.level(t0 + ms(250)), ((0, 0), None));
        fx.play(7, 1, t0);
        assert_eq!(fx.level(t0), ((0, 0), None), "unknown effects do nothing");
    }
}
