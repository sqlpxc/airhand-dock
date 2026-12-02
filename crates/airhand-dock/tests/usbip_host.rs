//! Plays the USB/IP client (what usbip-win2's driver or Linux `usbip attach` does) against a dock
//! with the export backend, over real loopback TCP: device list, import, enumeration, input
//! reports, rumble, unlink and unplug.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::mpsc;
use std::time::Duration;

use airhand_dock::usbip::proto::{self, HEADER_LEN};
use airhand_dock::{BackendKind, Buttons, Dock, DockOptions, GamepadState, Xbox360, Xbox360Output};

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
}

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
