//! End to end against the real Linux USB stack: the pad is attached through vhci-hcd and
//! enumerated by the kernel.
//!
//! Needs root and `modprobe vhci-hcd`, so the tests are ignored by default:
//!
//! ```sh
//! cargo test -p airhand-dock --test vhci_e2e --no-run   # as yourself; prints the test binary's <path>
//! sudo <path> --ignored --nocapture --test-threads=1
//! ```
//!
//! - `through_the_kernel`: the vhci-hcd backend (socket pair, no TCP), driven through usbfs.
//! - `through_tcp`: the pad exported on a TCP server and attached the way `usbip attach` does
//!   (import handshake, then the connected socket to vhci-hcd): the server path usbip-win2 uses.
//! - `through_xpad`: the kernel's own Xbox 360 driver binds the pad; input arrives as evdev events
//!   and force feedback comes back as rumble. Skipped where the xpad module does not exist.
//! - `through_snd_usb_audio`: the kernel's USB audio driver binds a microphone, ALSA lists it, and
//!   `arecord` (if installed) records the tone fed into it. Skipped where snd-usb-audio does not
//!   exist.
//! - `through_uvcvideo`: bind the camera and, with v4l2-ctl, read its frames through V4L2.

#![cfg(target_os = "linux")]

use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::os::fd::{AsRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use airhand_dock::{
    BackendKind, Buttons, Dock, DockOptions, GamepadState, Microphone, MicrophoneConfig, Plugged, Xbox360,
    Xbox360Output,
};

const VHCI: &str = "/sys/devices/platform/vhci_hcd.0";

/// `_IOR('U', 15, unsigned int)`
const USBDEVFS_CLAIMINTERFACE: libc::c_ulong = 0x8004_550F;
/// `_IOR('U', 16, unsigned int)`
const USBDEVFS_RELEASEINTERFACE: libc::c_ulong = 0x8004_5510;
/// `_IOR('U', 27, struct usbdevfs_disconnect_claim)`: claim, taking it from any bound driver
const USBDEVFS_DISCONNECT_CLAIM: libc::c_ulong = 0x8108_551B;
/// `_IOWR('U', 0, struct usbdevfs_ctrltransfer)`
const USBDEVFS_CONTROL: libc::c_ulong = 0xC018_5500;
/// `_IOWR('U', 2, struct usbdevfs_bulktransfer)`, also used for interrupt endpoints
const USBDEVFS_BULK: libc::c_ulong = 0xC018_5502;
/// `_IOW('E', 0x80, struct ff_effect)`
const EVIOCSFF: libc::c_ulong = 0x4030_4580;

const EV_KEY: u16 = 0x01;
const EV_ABS: u16 = 0x03;
const EV_FF: u16 = 0x15;
const BTN_A: u16 = 0x130;
const ABS_X: u16 = 0x00;
const ABS_Y: u16 = 0x01;
const ABS_RZ: u16 = 0x05;
const FF_RUMBLE: u16 = 0x50;

#[repr(C)]
struct CtrlTransfer {
    request_type: u8,
    request: u8,
    value: u16,
    index: u16,
    length: u16,
    timeout: u32,
    data: *mut libc::c_void,
}

#[repr(C)]
struct BulkTransfer {
    ep: u32,
    len: u32,
    timeout: u32,
    data: *mut libc::c_void,
}

#[repr(C)]
struct DisconnectClaim {
    interface: u32,
    flags: u32,
    driver: [u8; 256],
}

/// Waits for a configured 045E:028E device under vhci-hcd; returns its sysfs directory.
fn wait_for_pad() -> PathBuf {
    wait_for_device("045e", "028e")
}

/// Waits for a configured `vendor`:`product` device under vhci-hcd; returns its sysfs directory.
fn wait_for_device(vendor: &str, product: &str) -> PathBuf {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let found = fs::read_dir("/sys/bus/usb/devices").unwrap().flatten().find_map(|e| {
            let path = fs::canonicalize(e.path()).ok()?;
            let read = |f: &str| fs::read_to_string(path.join(f)).ok().map(|s| s.trim().to_owned());
            let ours = path.to_string_lossy().contains("vhci_hcd")
                && read("idVendor")? == vendor
                && read("idProduct")? == product
                && read("bConfigurationValue")? == "1";
            ours.then_some(path)
        });
        if let Some(found) = found {
            return found;
        }
        assert!(Instant::now() < deadline, "the kernel never enumerated {vendor}:{product}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The driver bound to interface 0 of the pad, if any.
fn interface_driver(sysfs: &Path) -> Option<String> {
    bound_driver(sysfs, 0)
}

/// The driver bound to `interface` of a device, if any.
fn bound_driver(sysfs: &Path, interface: u8) -> Option<String> {
    let name = sysfs.file_name()?.to_string_lossy().into_owned();
    let link = fs::read_link(sysfs.join(format!("{name}:1.{interface}")).join("driver")).ok()?;
    Some(link.file_name()?.to_string_lossy().into_owned())
}

fn gone(sysfs: &Path) -> bool {
    let deadline = Instant::now() + Duration::from_secs(3);
    while sysfs.exists() {
        if Instant::now() > deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    true
}

/// Waits for an output the host sent that matches `want`, skipping others (a kernel driver bound
/// to the pad sends its own LED commands).
fn wait_output(outputs: &mpsc::Receiver<Xbox360Output>, want: impl Fn(&Xbox360Output) -> bool) -> Xbox360Output {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match outputs.recv_timeout(left) {
            Ok(o) if want(&o) => return o,
            Ok(_) => {}
            Err(_) => panic!("the host never sent the expected output"),
        }
    }
}

/// The pad as the kernel sees it, opened through usbfs with interface 0 claimed.
struct Usbfs {
    fd: OwnedFd,
    sysfs: PathBuf,
}

impl Usbfs {
    fn open() -> Self {
        let sysfs = wait_for_pad();
        let read = |f: &str| fs::read_to_string(sysfs.join(f)).unwrap().trim().to_owned();
        let node = format!(
            "/dev/bus/usb/{:03}/{:03}",
            read("busnum").parse::<u32>().unwrap(),
            read("devnum").parse::<u32>().unwrap()
        );
        let file = fs::OpenOptions::new().read(true).write(true).open(&node).unwrap();
        let usbfs = Self { fd: file.into(), sysfs };

        // Kernels with xpad bind the pad on their own: take the interface over, as libusb does.
        let mut claim = DisconnectClaim { interface: 0, flags: 0, driver: [0; 256] };
        // SAFETY: the ioctl reads one usbdevfs_disconnect_claim.
        let mut r = unsafe { libc::ioctl(usbfs.fd.as_raw_fd(), USBDEVFS_DISCONNECT_CLAIM, &mut claim) };
        if r != 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ENOTTY) {
            // Before Linux 3.13.
            let mut interface: libc::c_uint = 0;
            // SAFETY: the ioctl reads one unsigned int.
            r = unsafe { libc::ioctl(usbfs.fd.as_raw_fd(), USBDEVFS_CLAIMINTERFACE, &mut interface) };
        }
        assert_eq!(
            r,
            0,
            "claim interface 0 (bound to {:?}): {}",
            interface_driver(&usbfs.sysfs),
            std::io::Error::last_os_error()
        );
        usbfs
    }

    fn sysfs(&self, file: &str) -> String {
        fs::read_to_string(self.sysfs.join(file)).unwrap().trim().to_owned()
    }

    fn control(&self, setup: [u8; 8], data: &mut [u8]) -> std::io::Result<usize> {
        let mut t = CtrlTransfer {
            request_type: setup[0],
            request: setup[1],
            value: u16::from_le_bytes([setup[2], setup[3]]),
            index: u16::from_le_bytes([setup[4], setup[5]]),
            length: data.len() as u16,
            timeout: 2000,
            data: data.as_mut_ptr().cast(),
        };
        // SAFETY: `t` points at `data`, which outlives the call.
        let r = unsafe { libc::ioctl(self.fd.as_raw_fd(), USBDEVFS_CONTROL, &mut t) };
        if r < 0 { Err(std::io::Error::last_os_error()) } else { Ok(r as usize) }
    }

    fn transfer(&self, ep: u8, data: &mut [u8], timeout_ms: u32) -> std::io::Result<usize> {
        let mut t = BulkTransfer {
            ep: u32::from(ep),
            len: data.len() as u32,
            timeout: timeout_ms,
            data: data.as_mut_ptr().cast(),
        };
        // SAFETY: `t` points at `data`, which outlives the call.
        let r = unsafe { libc::ioctl(self.fd.as_raw_fd(), USBDEVFS_BULK, &mut t) };
        if r < 0 { Err(std::io::Error::last_os_error()) } else { Ok(r as usize) }
    }

    fn read_report(&self) -> [u8; 20] {
        let mut buf = [0u8; 32];
        let n = self.transfer(0x81, &mut buf, 2000).expect("input report");
        assert_eq!(n, 20);
        buf[..20].try_into().unwrap()
    }
}

impl Drop for Usbfs {
    fn drop(&mut self) {
        let mut interface: libc::c_uint = 0;
        // SAFETY: as in `open`.
        unsafe { libc::ioctl(self.fd.as_raw_fd(), USBDEVFS_RELEASEINTERFACE, &mut interface) };
    }
}

/// Everything the pad should do once the kernel has it, driven through usbfs.
fn exercise(pad: &Xbox360, outputs: &mpsc::Receiver<Xbox360Output>, plugged: Plugged) {
    let usb = Usbfs::open();
    assert_eq!(usb.sysfs("product"), "Controller");
    assert_eq!(usb.sysfs("manufacturer"), "\u{a9}Microsoft Corporation");
    assert_eq!(usb.sysfs("speed"), "12");
    assert_eq!(usb.sysfs("bNumInterfaces").trim(), "4");
    assert!(pad.is_connected());
    assert_eq!(pad.device().configuration(), 1);

    let mut caps = [0u8; 20];
    assert_eq!(usb.control([0xC1, 0x01, 0x00, 0x01, 0, 0, 20, 0], &mut caps).unwrap(), 20);
    assert_eq!(&caps[..4], &[0x00, 0x14, 0xFF, 0xFF]);
    assert!(usb.control([0xC1, 0x01, 0x00, 0x05, 0, 0, 8, 0], &mut [0u8; 8]).is_err(), "unknown requests stall");

    // Make the next report differ from anything a kernel driver may have read before us, then
    // read it; then a change made while the kernel waits for one.
    pad.set_state(&GamepadState { left_trigger: 1, ..Default::default() });
    assert_eq!(usb.read_report()[4], 1);
    let feeder = pad.clone();
    let t = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(50));
        feeder.set_state(&GamepadState {
            buttons: Buttons::B | Buttons::START,
            right_trigger: 77,
            right_y: -12345,
            ..Default::default()
        });
    });
    let report = usb.read_report();
    t.join().unwrap();
    assert_eq!(&report[2..6], &[0x10, 0x20, 0, 77]);
    assert_eq!(i16::from_le_bytes([report[12], report[13]]), -12345);
    // Nothing changed: the endpoint NAKs, so the read times out.
    assert!(usb.transfer(0x81, &mut [0u8; 32], 100).is_err());

    // Rumble and LED from the host side.
    usb.transfer(0x01, &mut [0x01, 0x03, 0x07], 1000).unwrap();
    usb.transfer(0x01, &mut [0x00, 0x08, 0x00, 0xFF, 0x10, 0, 0, 0], 1000).unwrap();
    let led = wait_output(outputs, |o| o.led == 0x07);
    assert_eq!(led.player(), Some(2));
    wait_output(outputs, |o| *o == Xbox360Output { large_motor: 0xFF, small_motor: 0x10, led: 0x07 });

    // Latency: a state change until the kernel hands the report to user space.
    let rounds = 2000;
    let start = Instant::now();
    for i in 0..rounds {
        pad.set_state(&GamepadState { left_x: i as i16, ..Default::default() });
        let r = usb.read_report();
        assert_eq!(i16::from_le_bytes([r[6], r[7]]), i as i16);
    }
    let each = start.elapsed() / rounds;
    println!("set_state -> usbfs read: {each:?} per report ({rounds} rounds)");
    assert!(each < Duration::from_millis(2), "{each:?} per report is too slow");

    let sysfs = usb.sysfs.clone();
    drop(usb);
    plugged.unplug();
    assert!(gone(&sysfs), "the kernel still has the pad after unplugging");
    assert!(!pad.is_connected());
    wait_output(outputs, |o| *o == Xbox360Output::default());
}

fn pad() -> (Xbox360, mpsc::Receiver<Xbox360Output>) {
    let pad = Xbox360::new();
    let (tx, rx) = mpsc::channel();
    pad.on_output(move |o| {
        let _ = tx.send(*o);
    });
    (pad, rx)
}

fn vhci_dock() -> Dock {
    let status = Dock::status(BackendKind::VhciHcd);
    assert!(status.available, "{status:?}");
    Dock::with_options(DockOptions::default().backend(BackendKind::VhciHcd)).unwrap()
}

#[test]
#[ignore = "needs root and vhci-hcd"]
fn through_the_kernel() {
    let dock = vhci_dock();
    let (pad, outputs) = pad();
    let plugged = dock.plug(&pad).unwrap();
    println!("plugged: {plugged:?}");
    exercise(&pad, &outputs, plugged);
}

#[test]
#[ignore = "needs root and vhci-hcd"]
fn through_tcp() {
    let dock =
        Dock::with_options(DockOptions::default().backend(BackendKind::Export).listen("127.0.0.1:0".parse().unwrap()))
            .unwrap();
    let (pad, outputs) = pad();
    let plugged = dock.plug(&pad).unwrap();

    // What `usbip attach -r 127.0.0.1 -b <busid>` does.
    let mut s = TcpStream::connect(plugged.attached().address.unwrap()).unwrap();
    s.set_nodelay(true).unwrap();
    let mut request = vec![0x01, 0x11, 0x80, 0x03, 0, 0, 0, 0];
    let mut busid = [0u8; 32];
    busid[..plugged.busid().len()].copy_from_slice(plugged.busid().as_bytes());
    request.extend_from_slice(&busid);
    s.write_all(&request).unwrap();
    let mut reply = [0u8; 8 + 312];
    s.read_exact(&mut reply).unwrap();
    assert_eq!(&reply[..8], &[0x01, 0x11, 0x00, 0x03, 0, 0, 0, 0]);
    let devid = u32::from_be_bytes(reply[8 + 288..8 + 292].try_into().unwrap()) << 16
        | u32::from_be_bytes(reply[8 + 292..8 + 296].try_into().unwrap());
    let speed = u32::from_be_bytes(reply[8 + 296..8 + 300].try_into().unwrap());

    let status = fs::read_to_string(format!("{VHCI}/status")).unwrap();
    let port = status
        .lines()
        .filter_map(|l| {
            let t: Vec<&str> = l.split_whitespace().collect();
            (t.first() == Some(&"hs") && t.get(2) == Some(&"004")).then(|| t[1].parse::<u32>().unwrap())
        })
        .next()
        .expect("a free vhci-hcd port");
    fs::OpenOptions::new()
        .write(true)
        .open(format!("{VHCI}/attach"))
        .unwrap()
        .write_all(format!("{port} {} {devid} {speed}", s.as_raw_fd()).as_bytes())
        .unwrap();
    drop(s); // the kernel holds its own reference
    exercise(&pad, &outputs, plugged);
}

/// The input device xpad creates for the pad.
struct Evdev {
    fd: OwnedFd,
}

impl Evdev {
    /// Waits for xpad's input device under vhci-hcd and opens it.
    fn open() -> Self {
        let deadline = Instant::now() + Duration::from_secs(5);
        let node = loop {
            let found = fs::read_dir("/sys/class/input").unwrap().flatten().find_map(|e| {
                let name = e.file_name().to_string_lossy().into_owned();
                let path = fs::canonicalize(e.path()).ok()?;
                let ours = name.starts_with("event")
                    && path.to_string_lossy().contains("vhci_hcd")
                    && fs::read_to_string(e.path().join("device/name")).ok()?.trim() == "Microsoft X-Box 360 pad";
                ours.then(|| PathBuf::from("/dev/input").join(name))
            });
            if let Some(found) = found.filter(|n| n.exists()) {
                break found;
            }
            assert!(Instant::now() < deadline, "xpad never created an input device for the pad");
            std::thread::sleep(Duration::from_millis(20));
        };
        let file = fs::OpenOptions::new().read(true).write(true).open(&node).unwrap();
        Self { fd: file.into() }
    }

    /// Reads events until one has `kind`, `code` and `value`.
    fn wait(&self, kind: u16, code: u16, value: i32) {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let left = deadline.saturating_duration_since(Instant::now()).as_millis() as i32;
            let mut pfd = libc::pollfd { fd: self.fd.as_raw_fd(), events: libc::POLLIN, revents: 0 };
            // SAFETY: one valid pollfd.
            let ready = unsafe { libc::poll(&mut pfd, 1, left) };
            assert!(ready > 0, "no event {kind:#x}/{code:#x} = {value} from xpad");
            // SAFETY: input_event is plain data; all zero is valid.
            let mut ev: libc::input_event = unsafe { std::mem::zeroed() };
            let size = size_of::<libc::input_event>();
            // SAFETY: `ev` is `size` writable bytes.
            let n = unsafe { libc::read(self.fd.as_raw_fd(), (&raw mut ev).cast(), size) };
            assert_eq!(n, size as isize);
            if (ev.type_, ev.code, ev.value) == (kind, code, value) {
                return;
            }
        }
    }

    /// Uploads a rumble effect and plays it, through the kernel's force feedback interface.
    fn rumble(&self, strong: u16, weak: u16) {
        assert_eq!(size_of::<libc::ff_effect>(), 48, "EVIOCSFF encodes the struct size");
        // SAFETY: ff_effect is plain data; all zero is valid.
        let mut effect: libc::ff_effect = unsafe { std::mem::zeroed() };
        effect.type_ = FF_RUMBLE;
        effect.id = -1;
        effect.replay.length = 2000;
        // The union's ff_rumble_effect: strong_magnitude, weak_magnitude.
        effect.u[0] = u64::from(strong) | u64::from(weak) << 16;
        // SAFETY: the ioctl reads and updates one ff_effect.
        let r = unsafe { libc::ioctl(self.fd.as_raw_fd(), EVIOCSFF, &mut effect) };
        assert_eq!(r, 0, "upload rumble: {}", std::io::Error::last_os_error());
        // SAFETY: as above.
        let mut play: libc::input_event = unsafe { std::mem::zeroed() };
        play.type_ = EV_FF;
        play.code = effect.id as u16;
        play.value = 1;
        let size = size_of::<libc::input_event>();
        // SAFETY: `play` is `size` readable bytes.
        let n = unsafe { libc::write(self.fd.as_raw_fd(), (&raw const play).cast(), size) };
        assert_eq!(n, size as isize, "play rumble: {}", std::io::Error::last_os_error());
    }
}

#[test]
#[ignore = "needs root and vhci-hcd"]
fn through_xpad() {
    if !Command::new("modprobe").arg("xpad").status().is_ok_and(|s| s.success()) {
        println!("skipped: this kernel has no xpad driver");
        return;
    }
    let dock = vhci_dock();
    let (pad, outputs) = pad();
    let plugged = dock.plug(&pad).unwrap();
    let sysfs = wait_for_pad();
    let input = Evdev::open();
    assert_eq!(interface_driver(&sysfs).as_deref(), Some("xpad"));

    // xpad sets the LED ring to its player number when it binds.
    let led = wait_output(&outputs, |o| o.player().is_some());
    println!("xpad bound the pad as player {:?}", led.player());

    // Buttons, sticks (Linux's Y axis points down: xpad inverts it) and triggers as evdev events.
    pad.set_state(&GamepadState { buttons: Buttons::A, ..Default::default() });
    input.wait(EV_KEY, BTN_A, 1);
    // A stays held: its release is checked last, and xpad reports buttons before axes.
    pad.set_state(&GamepadState {
        buttons: Buttons::A,
        left_x: 12345,
        left_y: 1000,
        right_trigger: 200,
        ..Default::default()
    });
    input.wait(EV_ABS, ABS_X, 12345);
    input.wait(EV_ABS, ABS_Y, -1001);
    input.wait(EV_ABS, ABS_RZ, 200);
    pad.set_state(&GamepadState::default());
    input.wait(EV_KEY, BTN_A, 0);

    // Force feedback from a game becomes rumble at the pad.
    input.rumble(0x8000, 0x4000);
    wait_output(&outputs, |o| (o.large_motor, o.small_motor) == (0x80, 0x40));

    drop(input);
    plugged.unplug();
    assert!(gone(&sysfs), "the kernel still has the pad after unplugging");
}

#[test]
#[ignore = "needs root and vhci-hcd"]
fn through_snd_usb_audio() {
    if !Command::new("modprobe").arg("snd-usb-audio").status().is_ok_and(|s| s.success()) {
        println!("skipped: this kernel has no snd-usb-audio driver");
        return;
    }
    let dock = vhci_dock();
    let mic = Microphone::with_config(MicrophoneConfig::default().product("airhand-dock E2E Microphone")).unwrap();
    let plugged = dock.plug(&mic).unwrap();
    let sysfs = wait_for_device("1d6b", "0101");
    assert_eq!(fs::read_to_string(sysfs.join("product")).unwrap().trim(), "airhand-dock E2E Microphone");

    // snd-usb-audio binds both audio interfaces and registers an ALSA card.
    let name = sysfs.file_name().unwrap().to_string_lossy().into_owned();
    let deadline = Instant::now() + Duration::from_secs(5);
    let card = loop {
        let card = fs::read_dir(sysfs.join(format!("{name}:1.0")).join("sound")).ok().and_then(|d| {
            d.flatten().find_map(|e| e.file_name().to_string_lossy().strip_prefix("card")?.parse::<u32>().ok())
        });
        if let Some(card) = card {
            break card;
        }
        assert!(Instant::now() < deadline, "no ALSA card for the microphone");
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(bound_driver(&sysfs, 0).as_deref(), Some("snd-usb-audio"));
    assert_eq!(bound_driver(&sysfs, 1).as_deref(), Some("snd-usb-audio"));
    println!("ALSA card {card}");

    // A 1 kHz tone, recorded through ALSA.
    let feeding = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
    let feeder = {
        let (mic, feeding) = (mic.clone(), feeding.clone());
        std::thread::spawn(move || {
            let mut n = 0usize;
            let mut chunk = [0i16; 480];
            while feeding.load(std::sync::atomic::Ordering::Relaxed) {
                while mic.queued() < 1920 {
                    for s in &mut chunk {
                        *s = ((n as f64 * 1000.0 * std::f64::consts::TAU / 48_000.0).sin() * 16_000.0) as i16;
                        n += 1;
                    }
                    mic.write(&chunk);
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        })
    };
    let device = format!("hw:{card},0");
    let recorded = Command::new("arecord")
        .args(["-q", "-D", &device, "-f", "S16_LE", "-r", "48000", "-c", "1", "-d", "2", "-t", "raw"])
        .output();
    feeding.store(false, std::sync::atomic::Ordering::Relaxed);
    feeder.join().unwrap();
    match recorded {
        Ok(out) if out.status.success() => {
            let samples: Vec<i16> = out.stdout.chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]])).collect();
            println!("recorded {} samples", samples.len());
            assert!(samples.len() >= 90_000, "too little audio: {}", samples.len());
            // Past the first 100 ms: the tone at full level, repeating every 48 samples (1 kHz).
            let voice = &samples[4800..];
            let peak = voice.iter().map(|v| v.unsigned_abs()).max().unwrap();
            assert!((15_000..=16_500).contains(&peak), "the tone came out at {peak}");
            let drift = voice.windows(49).map(|w| (i32::from(w[0]) - i32::from(w[48])).abs()).max().unwrap();
            assert!(drift < 200, "not a clean 1 kHz tone (period mismatch {drift})");
        }
        Ok(out) => panic!("arecord failed: {}", String::from_utf8_lossy(&out.stderr)),
        Err(e) => println!("skipped recording: arecord is not available ({e})"),
    }

    plugged.unplug();
    assert!(gone(&sysfs), "the kernel still has the microphone after unplugging");
}

#[cfg(feature = "camera")]
#[test]
#[ignore = "needs root and vhci-hcd"]
fn through_uvcvideo() {
    use airhand_dock::{Camera, CameraConfig, VideoFormat};

    if !Command::new("modprobe").arg("uvcvideo").status().is_ok_and(|s| s.success()) {
        println!("skipped: this kernel has no uvcvideo driver");
        return;
    }
    let camera = Camera::with_config(CameraConfig::default().format(VideoFormat::Nv12)).unwrap();
    let plugged = vhci_dock().plug(&camera).unwrap();
    let sysfs = wait_for_device("1d6b", "0102");
    let name = sysfs.file_name().unwrap().to_string_lossy();
    let nodes = sysfs.join(format!("{name}:1.0/video4linux"));
    let deadline = Instant::now() + Duration::from_secs(5);
    let video = loop {
        let node = fs::read_dir(&nodes).ok().and_then(|d| {
            d.flatten().find(|e| fs::read_to_string(e.path().join("index")).is_ok_and(|i| i.trim() == "0"))
        });
        if let Some(node) = node {
            break Path::new("/dev").join(node.file_name());
        }
        assert!(Instant::now() < deadline, "no V4L2 capture node for the camera");
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(bound_driver(&sysfs, 0).as_deref(), Some("uvcvideo"));
    assert_eq!(bound_driver(&sysfs, 1).as_deref(), Some("uvcvideo"));
    println!("camera: {}", video.display());
    if Command::new("v4l2-ctl").arg("--version").output().is_ok() {
        // Many UVC payloads, each split over several URBs. The same frame must repeat intact.
        let pixels: Vec<_> = (0..camera.config().max_frame_bytes()).map(|i| (i % 251) as u8).collect();
        camera.write(&pixels).unwrap();
        let out = Command::new("timeout")
            .args(["10", "v4l2-ctl", "--silent", "-d"])
            .arg(video)
            .args(["--stream-mmap=4", "--stream-count=4", "--stream-to=-"])
            .output()
            .unwrap();
        assert!(out.status.success(), "v4l2-ctl {}: {}", out.status, String::from_utf8_lossy(&out.stderr));
        assert_eq!(out.stdout.len(), 4 * pixels.len());
        assert!(out.stdout.chunks_exact(pixels.len()).all(|frame| frame == pixels), "corrupt capture");
    } else {
        println!("skipped capture: v4l2-ctl not available");
    }
    plugged.unplug();
    assert!(gone(&sysfs), "the kernel still has the camera after unplugging");
}
