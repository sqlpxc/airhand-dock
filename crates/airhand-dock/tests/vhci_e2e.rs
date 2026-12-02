//! End to end against the real Linux USB stack: the pad is attached through vhci-hcd, enumerated
//! by the kernel, and driven from user space through usbfs (`/dev/bus/usb`).
//!
//! Needs root and `modprobe vhci-hcd`, so the tests are ignored by default:
//!
//! ```sh
//! cargo test -p airhand-dock --test vhci_e2e --no-run   # as yourself; prints the test binary's <path>
//! sudo <path> --ignored --nocapture --test-threads=1
//! ```
//!
//! `through_the_kernel` uses the vhci-hcd backend (socket pair, no TCP). `through_tcp` exports
//! the pad on a TCP server and attaches it the way `usbip attach` does (import handshake, then the
//! connected socket to vhci-hcd), which is the server path usbip-win2 uses on Windows.

#![cfg(target_os = "linux")]

use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::os::fd::{AsRawFd, OwnedFd};
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use airhand_dock::{BackendKind, Buttons, Dock, DockOptions, GamepadState, Plugged, Xbox360, Xbox360Output};

const VHCI: &str = "/sys/devices/platform/vhci_hcd.0";

/// `_IOR('U', 15, unsigned int)`
const USBDEVFS_CLAIMINTERFACE: libc::c_ulong = 0x8004_550F;
/// `_IOR('U', 16, unsigned int)`
const USBDEVFS_RELEASEINTERFACE: libc::c_ulong = 0x8004_5510;
/// `_IOWR('U', 0, struct usbdevfs_ctrltransfer)`
const USBDEVFS_CONTROL: libc::c_ulong = 0xC018_5500;
/// `_IOWR('U', 2, struct usbdevfs_bulktransfer)`, also used for interrupt endpoints
const USBDEVFS_BULK: libc::c_ulong = 0xC018_5502;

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

/// The pad as the kernel sees it, opened through usbfs with interface 0 claimed.
struct Usbfs {
    fd: OwnedFd,
    sysfs: PathBuf,
}

impl Usbfs {
    /// Waits for a 045E:028E device under vhci-hcd to be enumerated and configured, then opens it.
    fn open() -> Self {
        let deadline = Instant::now() + Duration::from_secs(5);
        let sysfs = loop {
            let found = fs::read_dir("/sys/bus/usb/devices").unwrap().flatten().find_map(|e| {
                let path = fs::canonicalize(e.path()).ok()?;
                let read = |f: &str| fs::read_to_string(path.join(f)).ok().map(|s| s.trim().to_owned());
                let ours = path.to_string_lossy().contains("vhci_hcd")
                    && read("idVendor")? == "045e"
                    && read("idProduct")? == "028e"
                    && read("bConfigurationValue")? == "1";
                ours.then_some(path)
            });
            if let Some(found) = found {
                break found;
            }
            assert!(Instant::now() < deadline, "the kernel never enumerated the pad");
            std::thread::sleep(Duration::from_millis(20));
        };
        let read = |f: &str| fs::read_to_string(sysfs.join(f)).unwrap().trim().to_owned();
        let node = format!(
            "/dev/bus/usb/{:03}/{:03}",
            read("busnum").parse::<u32>().unwrap(),
            read("devnum").parse::<u32>().unwrap()
        );
        let file = fs::OpenOptions::new().read(true).write(true).open(&node).unwrap();
        let usbfs = Self { fd: file.into(), sysfs };
        let mut interface: libc::c_uint = 0;
        // SAFETY: the ioctl reads one unsigned int.
        let r = unsafe { libc::ioctl(usbfs.fd.as_raw_fd(), USBDEVFS_CLAIMINTERFACE, &mut interface) };
        assert_eq!(r, 0, "claim interface 0: {}", std::io::Error::last_os_error());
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

fn gone(sysfs: &std::path::Path) -> bool {
    let deadline = Instant::now() + Duration::from_secs(3);
    while sysfs.exists() {
        if Instant::now() > deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    true
}

/// Everything the pad should do once the kernel has it.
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

    // The initial state, then a change made while the kernel waits for one.
    let first = usb.read_report();
    assert_eq!(&first[..2], &[0x00, 0x14]);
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
    let led = outputs.recv_timeout(Duration::from_secs(2)).unwrap();
    assert_eq!(led.player(), Some(2));
    assert_eq!(
        outputs.recv_timeout(Duration::from_secs(2)).unwrap(),
        Xbox360Output { large_motor: 0xFF, small_motor: 0x10, led: 0x07 }
    );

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
    assert_eq!(outputs.recv_timeout(Duration::from_secs(2)).unwrap(), Xbox360Output::default());
}

fn pad() -> (Xbox360, mpsc::Receiver<Xbox360Output>) {
    let pad = Xbox360::new();
    let (tx, rx) = mpsc::channel();
    pad.on_output(move |o| {
        let _ = tx.send(*o);
    });
    (pad, rx)
}

#[test]
#[ignore = "needs root and vhci-hcd"]
fn through_the_kernel() {
    let status = Dock::status(BackendKind::VhciHcd);
    assert!(status.available, "{status:?}");
    let dock = Dock::with_options(DockOptions::default().backend(BackendKind::VhciHcd)).unwrap();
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
