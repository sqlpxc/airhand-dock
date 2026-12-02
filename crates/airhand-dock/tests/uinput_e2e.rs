//! End to end through Linux's uinput: the dock drives the pad itself and programs see an evdev
//! device like the one the kernel's xpad driver creates.
//!
//! Needs access to `/dev/uinput` and to the new `/dev/input/event*` node (root, or a udev rule
//! such as Steam's), so the test is ignored by default:
//!
//! ```sh
//! cargo test -p airhand-dock --test uinput_e2e --no-run   # prints the test binary's <path>
//! sudo <path> --ignored --nocapture --test-threads=1
//! ```

#![cfg(target_os = "linux")]

use std::fs;
use std::os::fd::{AsRawFd, OwnedFd};
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use airhand_dock::{BackendKind, Buttons, Dock, DockOptions, GamepadState, Xbox360, Xbox360Output};

/// `_IOW('E', 0x80, struct ff_effect)`
const EVIOCSFF: libc::c_ulong = 0x4030_4580;
/// `_IOR('E', 0x02, struct input_id)`
const EVIOCGID: libc::c_ulong = 0x8008_4502;

const EV_KEY: u16 = 0x01;
const EV_ABS: u16 = 0x03;
const EV_FF: u16 = 0x15;
const BTN_A: u16 = 0x130;
const BTN_MODE: u16 = 0x13C;
const ABS_X: u16 = 0x00;
const ABS_Y: u16 = 0x01;
const ABS_RZ: u16 = 0x05;
const ABS_HAT0X: u16 = 0x10;
const FF_RUMBLE: u16 = 0x50;

/// The uinput device of the pad, opened.
struct Evdev {
    fd: OwnedFd,
    node: PathBuf,
}

impl Evdev {
    /// Waits for the pad's input device (a virtual one: uinput's, not xpad's) and opens it.
    fn open() -> Self {
        let deadline = Instant::now() + Duration::from_secs(5);
        let node = loop {
            let found = fs::read_dir("/sys/class/input").unwrap().flatten().find_map(|e| {
                let name = e.file_name().to_string_lossy().into_owned();
                let path = fs::canonicalize(e.path()).ok()?;
                let ours = name.starts_with("event")
                    && path.to_string_lossy().contains("/virtual/")
                    && fs::read_to_string(e.path().join("device/name")).ok()?.trim() == "Microsoft X-Box 360 pad";
                ours.then(|| PathBuf::from("/dev/input").join(name))
            });
            if let Some(found) = found.filter(|n| n.exists()) {
                break found;
            }
            assert!(Instant::now() < deadline, "no input device for the pad (is evdev loaded?)");
            std::thread::sleep(Duration::from_millis(20));
        };
        let file = fs::OpenOptions::new().read(true).write(true).open(&node).unwrap();
        Self { fd: file.into(), node }
    }

    fn id(&self) -> [u16; 4] {
        let mut id = [0u16; 4];
        // SAFETY: the ioctl writes one struct input_id (four u16).
        let r = unsafe { libc::ioctl(self.fd.as_raw_fd(), EVIOCGID, id.as_mut_ptr()) };
        assert_eq!(r, 0);
        id
    }

    /// Reads events until one has `kind`, `code` and `value`.
    fn wait(&self, kind: u16, code: u16, value: i32) {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let left = deadline.saturating_duration_since(Instant::now()).as_millis() as i32;
            let mut pfd = libc::pollfd { fd: self.fd.as_raw_fd(), events: libc::POLLIN, revents: 0 };
            // SAFETY: one valid pollfd.
            let ready = unsafe { libc::poll(&mut pfd, 1, left) };
            assert!(ready > 0, "no event {kind:#x}/{code:#x} = {value}");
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

    /// Uploads a rumble effect of `length_ms` (0: until stopped); returns its id.
    fn upload(&self, strong: u16, weak: u16, length_ms: u16) -> i16 {
        assert_eq!(size_of::<libc::ff_effect>(), 48, "EVIOCSFF encodes the struct size");
        // SAFETY: ff_effect is plain data; all zero is valid.
        let mut effect: libc::ff_effect = unsafe { std::mem::zeroed() };
        effect.type_ = FF_RUMBLE;
        effect.id = -1;
        effect.replay.length = length_ms;
        // The union's ff_rumble_effect: strong_magnitude, weak_magnitude.
        effect.u[0] = u64::from(strong) | u64::from(weak) << 16;
        // SAFETY: the ioctl reads and updates one ff_effect.
        let r = unsafe { libc::ioctl(self.fd.as_raw_fd(), EVIOCSFF, &mut effect) };
        assert_eq!(r, 0, "upload rumble: {}", std::io::Error::last_os_error());
        effect.id
    }

    /// Plays (`count` > 0) or stops (0) an uploaded effect.
    fn play(&self, id: i16, count: i32) {
        // SAFETY: plain data.
        let mut play: libc::input_event = unsafe { std::mem::zeroed() };
        play.type_ = EV_FF;
        play.code = id as u16;
        play.value = count;
        let size = size_of::<libc::input_event>();
        // SAFETY: `play` is `size` readable bytes.
        let n = unsafe { libc::write(self.fd.as_raw_fd(), (&raw const play).cast(), size) };
        assert_eq!(n, size as isize, "play rumble: {}", std::io::Error::last_os_error());
    }
}

fn wait_output(outputs: &mpsc::Receiver<Xbox360Output>, want: impl Fn(&Xbox360Output) -> bool) -> Xbox360Output {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match outputs.recv_timeout(left) {
            Ok(o) if want(&o) => return o,
            Ok(_) => {}
            Err(_) => panic!("the pad never got the expected output"),
        }
    }
}

#[test]
#[ignore = "needs access to /dev/uinput and /dev/input"]
fn through_uinput() {
    let status = Dock::status(BackendKind::Uinput);
    assert!(status.available, "{status:?}");
    let dock = Dock::with_options(DockOptions::default().backend(BackendKind::Uinput)).unwrap();
    let pad = Xbox360::new();
    let (tx, outputs) = mpsc::channel();
    pad.on_output(move |o| {
        let _ = tx.send(*o);
    });
    let plugged = dock.plug(&pad).unwrap();
    let input = Evdev::open();
    println!("plugged {plugged:?} as {}", input.node.display());
    assert_eq!(input.id(), [0x03, 0x045E, 0x028E, 0x0114], "bus, vendor, product, version as xpad reports them");
    assert!(pad.is_connected());
    assert_eq!(pad.device().configuration(), 1, "the host configured the pad");

    // Buttons, sticks (Y inverted, as xpad does), triggers and the D-pad as a hat.
    pad.set_state(&GamepadState { buttons: Buttons::A | Buttons::GUIDE, ..Default::default() });
    input.wait(EV_KEY, BTN_A, 1);
    pad.set_state(&GamepadState {
        buttons: Buttons::A | Buttons::DPAD_RIGHT,
        left_x: 12345,
        left_y: 1000,
        right_trigger: 200,
        ..Default::default()
    });
    input.wait(EV_KEY, BTN_MODE, 0);
    input.wait(EV_ABS, ABS_X, 12345);
    input.wait(EV_ABS, ABS_Y, -1001);
    input.wait(EV_ABS, ABS_RZ, 200);
    input.wait(EV_ABS, ABS_HAT0X, 1);
    pad.set_state(&GamepadState::default());
    input.wait(EV_KEY, BTN_A, 0);

    // Force feedback from a program becomes rumble at the pad, and stops when the effect does.
    let id = input.upload(0x8000, 0x4000, 0);
    input.play(id, 1);
    wait_output(&outputs, |o| (o.large_motor, o.small_motor) == (0x80, 0x40));
    input.play(id, 0);
    wait_output(&outputs, |o| (o.large_motor, o.small_motor) == (0, 0));
    let short = input.upload(0xFFFF, 0, 100);
    input.play(short, 1);
    wait_output(&outputs, |o| o.large_motor == 0xFF);
    let started = Instant::now();
    wait_output(&outputs, |o| o.large_motor == 0);
    assert!(started.elapsed() >= Duration::from_millis(50), "a timed effect ends on its own");

    // Latency: a state change until a reader of the evdev node has it. Steps are larger than the
    // axis' fuzz (16, as xpad sets it): the input core drops smaller changes.
    let rounds = 2000;
    let start = Instant::now();
    for i in 0..rounds {
        let x = (i % 300 + 1) * 100;
        pad.set_state(&GamepadState { left_x: x as i16, ..Default::default() });
        input.wait(EV_ABS, ABS_X, x);
    }
    let each = start.elapsed() / rounds as u32;
    println!("set_state -> evdev read: {each:?} per report ({rounds} rounds)");
    assert!(each < Duration::from_millis(2), "{each:?} per report is too slow");

    let node = input.node.clone();
    drop(input);
    plugged.unplug();
    let deadline = Instant::now() + Duration::from_secs(2);
    while node.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(!node.exists(), "the input device is removed with the pad");
    assert!(!pad.is_connected());
}
