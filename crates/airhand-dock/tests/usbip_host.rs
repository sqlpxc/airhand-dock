//! Plays the USB/IP client (what usbip-win2's driver or Linux `usbip attach` does) against a dock
//! with the export backend, over real loopback TCP: device list, import, enumeration, input
//! reports, rumble, isochronous streams, unlink and unplug.
//!
//! The link's own behavior is tested with a small device defined here ([`Frames`]); each built-in
//! device's tests need its Cargo feature.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(feature = "xbox360")]
use std::sync::mpsc;
use std::time::{Duration, Instant};

use airhand_dock::usb::{ControlOutcome, DeviceInfo, RequestKind, SetupPacket, Speed, UsbDevice, VirtualDevice};
use airhand_dock::usbip::proto::{self, HEADER_LEN, ISO_DESCRIPTOR_LEN, IsoPacket};
use airhand_dock::{BackendKind, Dock, DockOptions, Plugged};
#[cfg(feature = "xbox360")]
use airhand_dock::{Buttons, GamepadState, Xbox360, Xbox360Output};
#[cfg(feature = "microphone")]
use airhand_dock::{Microphone, MicrophoneConfig, MicrophoneControls};

const EPIPE: i32 = -32;
const ECONNRESET: i32 = -104;

fn dock() -> Dock {
    Dock::with_options(DockOptions::default().backend(BackendKind::Export).listen("127.0.0.1:0".parse().unwrap()))
        .unwrap()
}

fn connect(addr: SocketAddr) -> TcpStream {
    let s = TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    s.set_nodelay(true).unwrap();
    s
}

fn op(code: u16) -> [u8; 8] {
    let mut b = [0u8; 8];
    b[0..2].copy_from_slice(&proto::VERSION.to_be_bytes());
    b[2..4].copy_from_slice(&code.to_be_bytes());
    b
}

fn read_n(s: &mut TcpStream, n: usize) -> Vec<u8> {
    let mut b = vec![0u8; n];
    s.read_exact(&mut b).unwrap();
    b
}

fn be32(b: &[u8], at: usize) -> u32 {
    u32::from_be_bytes(b[at..at + 4].try_into().unwrap())
}

/// Sends OP_REQ_IMPORT; returns the reply status and, when OK, the device record.
fn import(s: &mut TcpStream, busid: &str) -> (u32, Vec<u8>) {
    let mut req = op(proto::OP_REQ_IMPORT).to_vec();
    let mut id = [0u8; 32];
    id[..busid.len()].copy_from_slice(busid.as_bytes());
    req.extend_from_slice(&id);
    s.write_all(&req).unwrap();
    let head = read_n(s, 8);
    assert_eq!(u16::from_be_bytes([head[2], head[3]]), proto::OP_REP_IMPORT);
    let status = be32(&head, 4);
    let record = if status == proto::ST_OK { read_n(s, proto::DEVICE_RECORD_LEN) } else { Vec::new() };
    (status, record)
}

#[derive(Debug)]
struct Reply {
    command: u32,
    seqnum: u32,
    status: i32,
    data: Vec<u8>,
}

/// The client side of an imported device.
struct Host {
    s: TcpStream,
    seq: u32,
}

impl Host {
    fn submit(&mut self, ep: u32, dir_in: bool, len: u32, setup: [u8; 8], out: &[u8]) -> u32 {
        self.seq += 2;
        let mut h = [0u8; HEADER_LEN];
        h[0..4].copy_from_slice(&proto::CMD_SUBMIT.to_be_bytes());
        h[4..8].copy_from_slice(&self.seq.to_be_bytes());
        h[8..12].copy_from_slice(&0x0001_0001u32.to_be_bytes());
        h[12..16].copy_from_slice(&u32::from(dir_in).to_be_bytes());
        h[16..20].copy_from_slice(&ep.to_be_bytes());
        h[24..28].copy_from_slice(&len.to_be_bytes());
        h[32..36].copy_from_slice(&(-1i32).to_be_bytes()); // usbip-win2's "not isochronous"
        h[40..48].copy_from_slice(&setup);
        let mut packet = h.to_vec();
        packet.extend_from_slice(out);
        self.s.write_all(&packet).unwrap();
        self.seq
    }

    fn unlink(&mut self, victim: u32) -> u32 {
        self.seq += 2;
        let mut h = [0u8; HEADER_LEN];
        h[0..4].copy_from_slice(&proto::CMD_UNLINK.to_be_bytes());
        h[4..8].copy_from_slice(&self.seq.to_be_bytes());
        h[20..24].copy_from_slice(&victim.to_be_bytes());
        self.s.write_all(&h).unwrap();
        self.seq
    }

    /// Reads one reply. `with_data`: a RET_SUBMIT of an IN transfer, followed by its data.
    fn reply(&mut self, with_data: bool) -> Reply {
        let h = read_n(&mut self.s, HEADER_LEN);
        let command = be32(&h, 0);
        assert_eq!(&h[8..20], &[0; 12], "devid, direction and ep are zero in replies");
        let data = if command == proto::RET_SUBMIT && with_data {
            read_n(&mut self.s, be32(&h, 24) as usize)
        } else {
            Vec::new()
        };
        Reply { command, seqnum: be32(&h, 4), status: be32(&h, 20) as i32, data }
    }

    /// A control transfer on EP 0: (status, data).
    fn control(&mut self, setup: [u8; 8], out: &[u8]) -> (i32, Vec<u8>) {
        let dir_in = setup[0] & 0x80 != 0;
        let len = if dir_in { u32::from(u16::from_le_bytes([setup[6], setup[7]])) } else { out.len() as u32 };
        let seq = self.submit(0, dir_in, len, setup, out);
        let r = self.reply(dir_in);
        assert_eq!((r.command, r.seqnum), (proto::RET_SUBMIT, seq));
        (r.status, r.data)
    }

    /// An isochronous IN request of `packets` packets of `len` bytes each, "as soon as possible".
    fn submit_iso_in(&mut self, ep: u32, packets: usize, len: u32) -> u32 {
        let layout: Vec<(u32, u32)> = (0..packets as u32).map(|i| (i * len, len)).collect();
        self.submit_iso(ep, packets as u32 * len, &layout)
    }

    /// An isochronous IN request with a `buffer`-byte transfer buffer and these packets (offset,
    /// length), "as soon as possible".
    fn submit_iso(&mut self, ep: u32, buffer: u32, packets: &[(u32, u32)]) -> u32 {
        self.seq += 2;
        let mut h = [0u8; HEADER_LEN];
        h[0..4].copy_from_slice(&proto::CMD_SUBMIT.to_be_bytes());
        h[4..8].copy_from_slice(&self.seq.to_be_bytes());
        h[8..12].copy_from_slice(&0x0001_0001u32.to_be_bytes());
        h[12..16].copy_from_slice(&1u32.to_be_bytes());
        h[16..20].copy_from_slice(&ep.to_be_bytes());
        h[20..24].copy_from_slice(&2u32.to_be_bytes()); // URB_ISO_ASAP
        h[24..28].copy_from_slice(&buffer.to_be_bytes());
        h[32..36].copy_from_slice(&(packets.len() as u32).to_be_bytes());
        h[36..40].copy_from_slice(&1u32.to_be_bytes());
        let mut packet = h.to_vec();
        for &(offset, length) in packets {
            let mut d = [0u8; ISO_DESCRIPTOR_LEN];
            IsoPacket { offset, length, actual_length: 0, status: 0 }.write(&mut d);
            packet.extend_from_slice(&d);
        }
        self.s.write_all(&packet).unwrap();
        self.seq
    }

    /// Reads the reply to an isochronous request: (header, packed data, descriptors).
    fn iso_reply(&mut self) -> (Vec<u8>, Vec<u8>, Vec<IsoPacket>) {
        let h = read_n(&mut self.s, HEADER_LEN);
        assert_eq!(be32(&h, 0), proto::RET_SUBMIT);
        let data = read_n(&mut self.s, be32(&h, 24) as usize);
        let packets = (0..be32(&h, 32))
            .map(|_| IsoPacket::parse(read_n(&mut self.s, ISO_DESCRIPTOR_LEN).as_slice().try_into().unwrap()))
            .collect();
        (h, data, packets)
    }
}

/// A device for the link's own tests: full speed, one isochronous IN endpoint (0x81, a packet of
/// up to 8 bytes every frame) whose packets carry their frame number. A vendor request panics, and
/// so do packets once `panic_in_iso` is set.
struct Frames {
    info: DeviceInfo,
    panic_in_iso: AtomicBool,
}

impl Frames {
    fn new() -> VirtualDevice<Self> {
        let device = [18, 1, 0x00, 0x02, 0, 0, 0, 64, 0x09, 0x12, 0x01, 0x00, 0x00, 0x01, 0, 0, 0, 1];
        #[rustfmt::skip]
        let config = [
            9, 2, 25, 0, 1, 1, 0, 0x80, 50,
            9, 4, 0, 0, 1, 0xFF, 0, 0, 0,
            7, 5, 0x81, 0x01, 8, 0, 1,
        ];
        let info = DeviceInfo::new(Speed::Full, device, config).unwrap();
        VirtualDevice::new(Self { info, panic_in_iso: AtomicBool::new(false) })
    }
}

impl UsbDevice for Frames {
    fn info(&self) -> &DeviceInfo {
        &self.info
    }

    fn control(&self, setup: &SetupPacket, _: &[u8], _: &mut [u8]) -> ControlOutcome {
        assert_ne!(setup.kind(), RequestKind::Vendor, "a vendor request (this panic is part of the test)");
        ControlOutcome::NotHandled
    }

    fn iso_in(&self, _: u8, frame: u64, buf: &mut [u8]) -> usize {
        assert!(!self.panic_in_iso.load(Ordering::Relaxed), "an isochronous packet (this panic is part of the test)");
        let n = buf.len().min(8);
        buf[..n].copy_from_slice(&frame.to_le_bytes()[..n]);
        n
    }
}

/// A [`Frames`] device plugged into `dock` and imported, configured.
fn import_frames(dock: &Dock) -> (VirtualDevice<Frames>, Plugged, Host) {
    let dev = Frames::new();
    let plugged = dock.plug(&dev).unwrap();
    let mut s = connect(plugged.attached().address.unwrap());
    assert_eq!(import(&mut s, &plugged.busid()).0, proto::ST_OK);
    let mut host = Host { s, seq: 0 };
    assert_eq!(host.control([0x00, 0x09, 1, 0, 0, 0, 0, 0], &[]).0, 0);
    (dev, plugged, host)
}

#[test]
fn isochronous_requests_follow_the_frame_clock() {
    let dock = dock();
    let (_dev, _plugged, mut host) = import_frames(&dock);

    // Two requests of four 1 ms packets in flight: consecutive frames, each request answered once
    // its last frame has passed.
    let start = Instant::now();
    let requests = [host.submit_iso_in(1, 4, 8), host.submit_iso_in(1, 4, 8)];
    let mut frames = Vec::new();
    for (i, seq) in requests.into_iter().enumerate() {
        let (h, data, packets) = host.iso_reply();
        let elapsed = start.elapsed();
        assert_eq!((be32(&h, 4), be32(&h, 20), be32(&h, 24), be32(&h, 32), be32(&h, 36)), (seq, 0, 32, 4, 0));
        assert!(packets.iter().all(|p| p.actual_length == 8 && p.status == 0), "{packets:?}");
        frames.extend(data.chunks_exact(8).map(|c| u64::from_le_bytes(c.try_into().unwrap())));
        let due = Duration::from_millis(4 * (i as u64 + 1));
        assert!(elapsed + Duration::from_millis(2) >= due, "request {i} after {elapsed:?}");
    }
    assert!(frames.windows(2).all(|w| w[1] == w[0] + 1), "{frames:?}");

    // A scheduled request can be unlinked: it is never answered.
    let doomed = host.submit_iso_in(1, 10, 8);
    let unlink = host.unlink(doomed);
    let r = host.reply(false);
    assert_eq!((r.command, r.seqnum, r.status), (proto::RET_UNLINK, unlink, ECONNRESET));

    // Packets outside the buffer, or adding up to more than it (here by overlapping), are refused
    // packet by packet, and the stream stays in sync.
    for (buffer, layout) in [(16, &[(0, 8), (12, 8)][..]), (16, &[(0, 16), (0, 16)][..])] {
        let refused = host.submit_iso(1, buffer, layout);
        let (h, data, packets) = host.iso_reply();
        assert_eq!((be32(&h, 4), be32(&h, 20) as i32, be32(&h, 36), data.len()), (refused, EPIPE, 2, 0));
        assert!(packets.iter().all(|p| p.status == EPIPE && p.actual_length == 0));
    }
    let next = host.submit_iso_in(1, 2, 8);
    let (h, data, _) = host.iso_reply();
    assert_eq!((be32(&h, 4), data.len()), (next, 16));
}

#[test]
fn a_panicking_device_hook_closes_an_isochronous_connection() {
    let dock = dock();
    // A hook on the reader (a control request), then one on the pacing thread (a packet).
    for on_pacing_thread in [false, true] {
        let (dev, plugged, mut host) = import_frames(&dock);
        if on_pacing_thread {
            dev.device().panic_in_iso.store(true, Ordering::Relaxed);
            host.submit_iso_in(1, 1, 8);
        } else {
            host.submit(0, false, 0, [0x40, 0x01, 0, 0, 0, 0, 0, 0], &[]);
        }
        // The host sees the device go away (no hang), and it is free for the next import.
        let mut rest = Vec::new();
        assert_eq!(host.s.read_to_end(&mut rest).unwrap(), 0, "panic on the pacing thread: {on_pacing_thread}");
        let deadline = Instant::now() + Duration::from_secs(2);
        while plugged.is_connected() {
            assert!(Instant::now() < deadline, "the device stayed connected");
            std::thread::sleep(Duration::from_millis(5));
        }
        dev.device().panic_in_iso.store(false, Ordering::Relaxed);
        let mut s = connect(plugged.attached().address.unwrap());
        assert_eq!(import(&mut s, &plugged.busid()).0, proto::ST_OK, "re-import");
    }
}

#[cfg(feature = "camera")]
#[test]
fn a_usbip_client_captures_complete_frames_without_a_backlog() {
    use airhand_dock::{Camera, CameraConfig, VideoFormat};

    let camera = Camera::with_config(CameraConfig::default().format(VideoFormat::Nv12).size(640, 480)).unwrap();
    let plugged = dock().plug(&camera).unwrap();
    let mut s = connect(plugged.attached().address.unwrap());
    let (status, record) = import(&mut s, &plugged.busid());
    assert_eq!(status, proto::ST_OK);
    assert_eq!(&record[306..], &[0xef, 2, 1, 1, 1, 2]);
    let mut host = Host { s, seq: 0 };
    assert_eq!(host.control([0, 9, 1, 0, 0, 0, 0, 0], &[]).0, 0);
    let (status, mode) = host.control([0xa1, 0x87, 0, 1, 1, 0, 34, 0], &[]);
    assert_eq!((status, mode.len()), (0, 34));
    let mut requested = mode.clone();
    requested[4..8].fill(0);
    requested[18..26].fill(0xff);
    assert_eq!(host.control([0x21, 1, 0, 1, 1, 0, 34, 0], &requested).0, 0);
    assert_eq!(host.control([0xa1, 0x81, 0, 1, 1, 0, 34, 0], &[]).1, mode);
    assert_eq!(host.control([0x21, 1, 0, 2, 1, 0, 34, 0], &mode).0, 0);
    let payload = u32::from_le_bytes(mode[22..26].try_into().unwrap());

    // A read before any image is submitted waits. Unlink it and fence the next read with a
    // control request, ensuring the first write has to wake the link.
    let read = host.submit(1, true, payload, [0; 8], &[]);
    let unlink = host.unlink(read);
    let r = host.reply(false);
    assert_eq!((r.seqnum, r.status), (unlink, ECONNRESET));
    let first = host.submit(1, true, payload, [0; 8], &[]);
    assert_eq!(host.control([0xa1, 0x86, 0, 1, 1, 0, 1, 0], &[]), (0, vec![3]));
    assert!(camera.is_streaming());
    let mut pixels = vec![1; camera.config().max_frame_bytes()];
    camera.write(&pixels).unwrap();
    let mut fid = 0;
    for expected in [1, 4, 4] {
        let mut got = 0;
        fid ^= 1;
        while got < pixels.len() {
            let seq = if expected == 1 && got == 0 { first } else { host.submit(1, true, payload, [0; 8], &[]) };
            let r = host.reply(true);
            assert_eq!((r.seqnum, r.status), (seq, 0));
            assert!(r.data.len() > 2 && r.data.len() <= payload as usize);
            got += r.data.len() - 2;
            let eof = if got == pixels.len() { 2 } else { 0 };
            assert_eq!(&r.data[..2], &[2, 0x80 | fid | eof]);
            assert!(r.data[2..].iter().all(|&p| p == expected));
            if seq == first {
                // Slow reader: frame 1 must finish intact, frames 2 and 3 must never appear.
                for i in 2..=4 {
                    pixels.fill(i);
                    camera.write(&pixels).unwrap();
                }
            }
        }
        assert_eq!(got, pixels.len());
    }
    assert_eq!(host.control([2, 1, 0, 0, 0x81, 0, 0, 0], &[]).0, 0);
    assert!(!camera.is_streaming());
}

#[cfg(feature = "hid")]
#[test]
fn a_usbip_client_sees_ordered_keyboard_and_mouse_input() {
    use airhand_dock::{HidKey, KeyboardMouse};

    let hid = KeyboardMouse::new();
    let plugged = dock().plug(&hid).unwrap();
    let mut s = connect(plugged.attached().address.unwrap());
    let (status, record) = import(&mut s, &plugged.busid());
    assert_eq!(status, proto::ST_OK);
    assert_eq!(&record[306..], &[0, 0, 0, 1, 1, 1]);
    let mut host = Host { s, seq: 0 };
    let (_, config) = host.control([0x80, 6, 0, 2, 0, 0, 255, 0], &[]);
    assert_eq!(&config[14..18], &[3, 0, 0, 0]);
    assert_eq!(&config[27..], &[7, 5, 0x81, 3, 32, 0, 1]);
    assert_eq!(host.control([0, 9, 1, 0, 0, 0, 0, 0], &[]).0, 0);
    let (_, class) = host.control([0x81, 6, 0, 0x21, 0, 0, 9, 0], &[]);
    assert_eq!(class, config[18..27]);
    let (_, descriptor) = host.control([0x81, 6, 0, 0x22, 0, 0, class[7], class[8]], &[]);
    assert_eq!(descriptor.len(), usize::from(u16::from_le_bytes([class[7], class[8]])));
    assert_eq!(&descriptor[..6], &[5, 1, 9, 6, 0xa1, 1]);
    assert_eq!(host.control([0x21, 10, 0, 0, 0, 0, 0, 0], &[]).0, 0);
    assert_eq!(host.control([0x21, 9, 1, 2, 0, 0, 2, 0], &[1, 2]).0, 0);
    assert_eq!(host.control([0xa1, 1, 1, 2, 0, 0, 2, 0], &[]), (0, vec![1, 2]));
    assert_eq!(host.control([0x21, 9, 3, 3, 0, 0, 2, 0], &[3, 5]).0, 0);
    assert_eq!(host.control([0xa1, 1, 3, 3, 0, 0, 2, 0], &[]), (0, vec![3, 5]));
    assert_eq!(host.control([0x21, 9, 3, 3, 0, 0, 1, 0], &[3]).0, EPIPE);

    // No input before the first interrupt read. A control round trip fences that read.
    let a = HidKey::Keyboard(4);
    assert!(!hid.key(a, true));
    let first = host.submit(1, true, 32, [0; 8], &[]);
    assert_eq!(host.control([0xa1, 2, 1, 0, 0, 0, 1, 0], &[]), (0, vec![0]));
    assert!(hid.is_ready());
    assert!(hid.key(HidKey::Keyboard(0xe1), true));
    let r = host.reply(true);
    assert_eq!((r.seqnum, r.status, r.data.len(), &r.data[..2]), (first, 0, 22, &[1, 2][..]));
    // A whole burst before the next interrupt URB. Down/up must not collapse to the latest state.
    assert!(hid.key(a, true));
    assert!(hid.key(a, true));
    assert!(hid.key(a, false));
    assert!(hid.key(HidKey::Consumer(0x224), true));
    assert!(hid.move_absolute(65535, 32768));
    assert!(hid.button(5, true));
    assert!(hid.move_relative(-257, 300));
    assert!(hid.scroll(-60, 20));
    hid.release_all();
    let mut next = || {
        let seq = host.submit(1, true, 32, [0; 8], &[]);
        let r = host.reply(true);
        assert_eq!((r.seqnum, r.status), (seq, 0));
        r.data
    };
    assert_eq!(&next()[..3], &[1, 2, 1]);
    assert_eq!(&next()[..3], &[1, 2, 0]);
    assert_eq!(&next()[..3], &[2, 0x24, 2]);
    assert_eq!(next(), [4, 0, 255, 127, 0, 64]);
    assert_eq!(next(), [3, 16, 0, 0, 0, 0, 0, 0, 0, 0]);
    assert_eq!(next(), [3, 16, 255, 254, 44, 1, 0, 0, 0, 0]);
    assert_eq!(next(), [3, 16, 0, 0, 0, 0, 20, 0, 0, 0]);
    assert_eq!(next(), [3, 16, 0, 0, 0, 0, 0, 0, 196, 255]);
    for id in [1, 2, 3] {
        let up = next();
        assert_eq!(up[0], id);
        assert!(up[1..].iter().all(|b| *b == 0));
    }
    assert!(hid.wait_idle(Duration::ZERO));
    hid.key(a, true);
    plugged.unplug();
    assert!(!hid.is_ready());
    assert!(hid.wait_idle(Duration::ZERO));
}

#[cfg(all(windows, feature = "hid"))]
#[test]
#[ignore = "plugs an idle HID device through usbip-win2; sends no input"]
fn windows_polls_the_keyboard_and_mouse() {
    let hid = airhand_dock::KeyboardMouse::new();
    let start = Instant::now();
    let plugged = Dock::new().unwrap().plug(&hid).unwrap();
    while !hid.is_ready() {
        assert!(start.elapsed() < Duration::from_secs(15), "no HID interrupt reads");
        std::thread::sleep(Duration::from_millis(10));
    }
    println!("Windows started polling after {:?}: {plugged:?}", start.elapsed());
    plugged.unplug();
    assert!(!hid.is_ready());
}

#[cfg(all(windows, feature = "camera"))]
#[test]
#[ignore = "needs usbip-win2 and ffmpeg; reads only the virtual camera through DirectShow"]
fn windows_captures_the_camera() {
    use airhand_dock::{Camera, CameraConfig, VideoFormat};
    use std::process::{Command, Stdio};

    let camera = Camera::with_config(
        CameraConfig::default().format(VideoFormat::Nv12).product("airhand-dock E2E Camera").serial("AHDUVC1"),
    )
    .unwrap();
    let plugged = Dock::new().unwrap().plug(&camera).unwrap();
    let pixels: Vec<_> = (0..camera.config().max_frame_bytes()).map(|i| (i % 251) as u8).collect();
    camera.write(&pixels).unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    // PnP publishes the camera asynchronously; retry until DirectShow can open it.
    loop {
        std::thread::sleep(Duration::from_millis(500));
        let mut capture = Command::new("ffmpeg")
            .args(["-nostdin", "-v", "error", "-f", "dshow", "-pixel_format", "nv12"])
            .args(["-i", "video=airhand-dock E2E Camera", "-frames:v", "4", "-c:v", "copy", "-f", "rawvideo", "-"])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdout = capture.stdout.take().unwrap();
        let reader = std::thread::spawn(move || {
            let mut bytes = Vec::new();
            stdout.read_to_end(&mut bytes).unwrap();
            bytes
        });
        while capture.try_wait().unwrap().is_none() {
            if Instant::now() >= deadline {
                let _ = capture.kill();
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let status = capture.wait().unwrap();
        let bytes = reader.join().unwrap();
        if status.success() {
            assert_eq!(bytes.len(), pixels.len() * 4);
            assert!(bytes.chunks_exact(pixels.len()).all(|frame| frame == pixels), "corrupt DirectShow capture");
            break;
        }
        assert!(Instant::now() < deadline, "DirectShow did not capture the camera");
    }
    plugged.unplug();
}

#[cfg(feature = "xbox360")]
#[test]
fn a_usbip_client_sees_a_working_xbox_360_pad() {
    let dock = dock();
    let pad = Xbox360::new();
    let (tx, outputs) = mpsc::channel::<Xbox360Output>();
    pad.on_output(move |o| tx.send(*o).unwrap());
    let plugged = dock.plug(&pad).unwrap();
    let addr = plugged.attached().address.unwrap();
    let busid = plugged.busid();
    assert!(!pad.is_connected());

    // Device list: one device with four vendor-class interfaces.
    let mut s = connect(addr);
    s.write_all(&op(proto::OP_REQ_DEVLIST)).unwrap();
    let head = read_n(&mut s, 12);
    assert_eq!((be32(&head, 4), be32(&head, 8)), (proto::ST_OK, 1));
    let record = read_n(&mut s, proto::DEVICE_RECORD_LEN + 4 * 4);
    assert_eq!(proto::read_cstr(&record[256..288]), busid.as_bytes());
    assert_eq!(&record[300..304], &[0x04, 0x5E, 0x02, 0x8E]);
    assert_eq!(&record[312..], &[0xFF, 0x5D, 0x01, 0, 0xFF, 0x5D, 0x03, 0, 0xFF, 0x5D, 0x02, 0, 0xFF, 0xFD, 0x13, 0]);

    // Unknown bus ids and a second import of the same device are refused.
    let mut other = connect(addr);
    assert_eq!(import(&mut other, "1-1").0, proto::ST_NODEV);
    let mut s = connect(addr);
    let (status, record) = import(&mut s, &busid);
    assert_eq!(status, proto::ST_OK);
    assert_eq!(be32(&record, 296), 2, "full speed");
    assert_eq!(&record[300..312], &[0x04, 0x5E, 0x02, 0x8E, 0x01, 0x14, 0xFF, 0xFF, 0xFF, 1, 1, 4]);
    let mut busy = connect(addr);
    assert_eq!(import(&mut busy, &busid).0, proto::ST_DEV_BUSY);

    let mut host = Host { s, seq: 0 };
    // Enumeration, the way Windows does it.
    let (st, device) = host.control([0x80, 0x06, 0x00, 0x01, 0, 0, 64, 0], &[]);
    assert_eq!((st, device.len(), &device[8..12]), (0, 18, &[0x5E, 0x04, 0x8E, 0x02][..]));
    let (_, head) = host.control([0x80, 0x06, 0x00, 0x02, 0, 0, 9, 0], &[]);
    assert_eq!(head[..4], [9, 2, 0x99, 0]);
    let (_, config) = host.control([0x80, 0x06, 0x00, 0x02, 0, 0, 0xFF, 0], &[]);
    assert_eq!(config.len(), 0x99);
    let (_, langs) = host.control([0x80, 0x06, 0x00, 0x03, 0, 0, 0xFF, 0], &[]);
    assert_eq!(langs, [4, 3, 0x09, 0x04]);
    let (_, product) = host.control([0x80, 0x06, 0x02, 0x03, 0x09, 0x04, 0xFF, 0], &[]);
    assert_eq!(product[2..].chunks(2).map(|c| c[0] as char).collect::<String>(), "Controller");
    assert_eq!(host.control([0x80, 0x06, 0x03, 0x03, 0x09, 0x04, 0xFF, 0], &[]).0, EPIPE, "no serial");
    assert_eq!(host.control([0x80, 0x06, 0x00, 0x06, 0, 0, 10, 0], &[]).0, EPIPE, "full speed only");
    assert_eq!(host.control([0x80, 0x00, 0, 0, 0, 0, 2, 0], &[]), (0, vec![0, 0]), "bus powered");
    assert_eq!(host.control([0x00, 0x09, 1, 0, 0, 0, 0, 0], &[]).0, 0);
    assert_eq!(host.control([0x00, 0x09, 2, 0, 0, 0, 0, 0], &[]).0, EPIPE, "no configuration 2");
    assert_eq!(host.control([0x80, 0x08, 0, 0, 0, 0, 1, 0], &[]), (0, vec![1]));
    assert_eq!(host.control([0x01, 0x0B, 0, 0, 1, 0, 0, 0], &[]).0, 0, "SET_INTERFACE 1/0");
    assert_eq!(host.control([0x01, 0x0B, 1, 0, 1, 0, 0, 0], &[]).0, EPIPE, "no alternate 1");
    let (st, caps) = host.control([0xC1, 0x01, 0x00, 0x01, 0, 0, 20, 0], &[]);
    assert_eq!((st, &caps[..4]), (0, &[0x00, 0x14, 0xFF, 0xFF][..]));
    assert!(pad.is_connected());

    // Interrupt IN: the initial state right away, then a request that waits for a change.
    let first = host.submit(1, true, 32, [0; 8], &[]);
    let r = host.reply(true);
    assert_eq!((r.seqnum, r.status, &r.data[..2]), (first, 0, &[0x00, 0x14][..]));
    let waiting = host.submit(1, true, 32, [0; 8], &[]);
    pad.set_state(&GamepadState {
        buttons: Buttons::A | Buttons::DPAD_UP,
        left_trigger: 200,
        left_x: -1000,
        ..Default::default()
    });
    let r = host.reply(true);
    assert_eq!((r.seqnum, r.status), (waiting, 0));
    assert_eq!(&r.data[..8], &[0x00, 0x14, 0x01, 0x10, 200, 0, 0x18, 0xFC]);

    // Interrupt OUT: LED then rumble, decoded and reported.
    let led = host.submit(1, false, 3, [0; 8], &[0x01, 0x03, 0x06]);
    assert_eq!(host.reply(false).seqnum, led);
    let rumble = host.submit(1, false, 8, [0; 8], &[0x00, 0x08, 0x00, 0x80, 0x40, 0, 0, 0]);
    let r = host.reply(false);
    assert_eq!((r.seqnum, r.status), (rumble, 0));
    assert_eq!(outputs.recv_timeout(Duration::from_secs(2)).unwrap().player(), Some(1));
    assert_eq!(
        outputs.recv_timeout(Duration::from_secs(2)).unwrap(),
        Xbox360Output { large_motor: 0x80, small_motor: 0x40, led: 0x06 }
    );

    // Undeclared endpoints stall; a pending request can be unlinked once, then it is gone.
    host.submit(5, true, 32, [0; 8], &[]);
    assert_eq!(host.reply(false).status, EPIPE);
    let pending = host.submit(1, true, 32, [0; 8], &[]);
    let unlink = host.unlink(pending);
    let r = host.reply(false);
    assert_eq!((r.command, r.seqnum, r.status), (proto::RET_UNLINK, unlink, ECONNRESET));
    let again = host.unlink(pending);
    let r = host.reply(false);
    assert_eq!((r.command, r.seqnum, r.status), (proto::RET_UNLINK, again, 0));
    // The unlinked request is never answered: the next report goes to a new one.
    let next = host.submit(1, true, 32, [0; 8], &[]);
    pad.set_state(&GamepadState::default());
    assert_eq!(host.reply(true).seqnum, next);

    // Unplugging closes the connection, and the motors are reported stopped.
    plugged.unplug();
    let mut rest = Vec::new();
    assert_eq!(host.s.read_to_end(&mut rest).unwrap(), 0);
    assert!(!pad.is_connected());
    assert_eq!(outputs.recv_timeout(Duration::from_secs(2)).unwrap(), Xbox360Output::default());
    // The bus id is gone with it.
    assert_eq!(import(&mut connect(addr), &busid).0, proto::ST_NODEV);
}

#[cfg(feature = "xbox360")]
#[test]
fn the_host_disconnecting_frees_the_device_for_a_new_import() {
    let dock = dock();
    let pad = Xbox360::new();
    let plugged = dock.plug(&pad).unwrap();
    let addr = plugged.attached().address.unwrap();
    assert!(dock.plug(&pad).is_err(), "one device cannot be plugged twice");

    let mut s = connect(addr);
    assert_eq!(import(&mut s, &plugged.busid()).0, proto::ST_OK);
    let mut host = Host { s, seq: 0 };
    host.control([0x00, 0x09, 1, 0, 0, 0, 0, 0], &[]);
    assert!(plugged.is_connected());
    drop(host);
    for _ in 0..200 {
        if !plugged.is_connected() {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(!plugged.is_connected());
    let mut s = connect(addr);
    assert_eq!(import(&mut s, &plugged.busid()).0, proto::ST_OK, "re-import after a dropped connection");
}

#[cfg(feature = "xbox360")]
#[test]
fn many_pads_share_one_dock() {
    let dock = Dock::with_options(
        DockOptions::default().backend(BackendKind::Export).listen("127.0.0.1:0".parse().unwrap()).max_devices(4),
    )
    .unwrap();
    let pads: Vec<Xbox360> = (0..5).map(|_| Xbox360::new()).collect();
    let plugged: Vec<_> = pads[..4].iter().map(|p| dock.plug(p).unwrap()).collect();
    let mut ids: Vec<String> = plugged.iter().map(|p| p.busid()).collect();
    ids.dedup();
    assert_eq!(ids.len(), 4);
    assert!(dock.plug(&pads[4]).is_err(), "only four slots");
    drop(plugged);
    let again = dock.plug(&pads[4]).unwrap();
    assert!(again.busid().ends_with("-1"), "slots are reused");
}

#[cfg(feature = "microphone")]
#[test]
fn a_usbip_client_records_from_the_microphone() {
    let dock = dock();
    let mic = Microphone::with_config(MicrophoneConfig::default().product("Test Microphone").serial("T1")).unwrap();
    let plugged = dock.plug(&mic).unwrap();
    let mut s = connect(plugged.attached().address.unwrap());
    let (status, record) = import(&mut s, &plugged.busid());
    assert_eq!(status, proto::ST_OK);
    assert_eq!(&record[300..312], &[0x1D, 0x6B, 0x01, 0x01, 0x01, 0x00, 0, 0, 0, 1, 1, 2]);
    let mut host = Host { s, seq: 0 };

    let (_, config) = host.control([0x80, 0x06, 0x00, 0x02, 0, 0, 0xFF, 0], &[]);
    assert_eq!((config.len(), config[4]), (109, 2));
    assert_eq!(host.control([0x00, 0x09, 1, 0, 0, 0, 0, 0], &[]).0, 0);
    // Volume range of the feature unit (unit 2 of interface 0), then -12 dB.
    assert_eq!(host.control([0xA1, 0x82, 0, 2, 0, 2, 2, 0], &[]), (0, vec![0x00, 0xD0]));
    assert_eq!(host.control([0x21, 0x01, 0, 2, 0, 2, 2, 0], &(-12i16 * 256).to_le_bytes()).0, 0);
    assert_eq!(mic.controls(), MicrophoneControls { muted: false, volume_db: -12.0 });
    assert_eq!(host.control([0x21, 0x01, 0, 2, 0, 2, 2, 0], &0i16.to_le_bytes()).0, 0);
    assert_eq!(host.control([0x01, 0x0B, 1, 0, 1, 0, 0, 0], &[]).0, 0, "streaming alternate setting");

    // A ramp, then three requests of ten 1 ms packets in flight at once, as usbaudio.sys does.
    let ramp: Vec<i16> = (0..3000).collect();
    assert_eq!(mic.write(&ramp), 3000);
    let start = Instant::now();
    let first = host.submit_iso_in(1, 10, 96);
    let second = host.submit_iso_in(1, 10, 96);
    let third = host.submit_iso_in(1, 10, 96);
    let mut samples = Vec::new();
    for (i, seq) in [first, second, third].into_iter().enumerate() {
        let (h, data, packets) = host.iso_reply();
        let elapsed = start.elapsed();
        assert_eq!((be32(&h, 4), be32(&h, 20), be32(&h, 24)), (seq, 0, 960));
        assert_eq!((be32(&h, 32), be32(&h, 36)), (10, 0), "ten packets, no errors");
        assert_eq!(be32(&h, 28), 0, "start frame 0 for clients other than usbip-win2 0.9.8.1");
        for (n, p) in packets.iter().enumerate() {
            assert_eq!(*p, IsoPacket { offset: n as u32 * 96, length: 96, actual_length: 96, status: 0 });
        }
        // Paced on the frame clock: the request ends when its tenth frame has passed.
        let due = Duration::from_millis(10 * (i as u64 + 1));
        assert!(elapsed + Duration::from_millis(2) >= due, "request {i} after {elapsed:?}");
        assert!(elapsed < due + Duration::from_millis(60), "request {i} after {elapsed:?}");
        samples.extend(data.chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]])));
    }
    assert!(samples.windows(2).all(|w| w[1] == w[0] + 1), "the ramp arrives in order, without gaps");
    assert!(samples[0] < 200, "at most a few ms of the ramp drained before streaming: {}", samples[0]);
    assert!(mic.is_streaming());

    // A scheduled request can be unlinked: it is never answered.
    let doomed = host.submit_iso_in(1, 10, 96);
    let unlink = host.unlink(doomed);
    let r = host.reply(false);
    assert_eq!((r.command, r.seqnum, r.status), (proto::RET_UNLINK, unlink, ECONNRESET));
    let next = host.submit_iso_in(1, 2, 96);
    let (h, data, _) = host.iso_reply();
    assert_eq!((be32(&h, 4), data.len()), (next, 192));

    // Isochronous requests on an endpoint that isn't isochronous fail packet by packet.
    let wrong = host.submit_iso_in(2, 3, 96);
    let (h, data, packets) = host.iso_reply();
    assert_eq!((be32(&h, 4), be32(&h, 20) as i32, be32(&h, 36), data.len()), (wrong, EPIPE, 3, 0));
    assert!(packets.iter().all(|p| p.status == EPIPE && p.actual_length == 0 && p.length == 96));
    // The connection is still in sync.
    assert_eq!(host.control([0x80, 0x08, 0, 0, 0, 0, 1, 0], &[]), (0, vec![1]));

    // Streaming off: the queue drains by the clock again.
    assert_eq!(host.control([0x01, 0x0B, 0, 0, 1, 0, 0, 0], &[]).0, 0);
    assert!(!mic.is_streaming());
    plugged.unplug();
    assert!(!mic.is_connected());
}
