//! USB/IP wire format (protocol version 1.1.1).
//!
//! References: Linux `Documentation/usb/usbip_protocol.rst`, and the peers this crate talks to:
//! usbip-win2 (`include/usbip/proto.h`, `proto_op.h`, `consts.h`) and Linux `drivers/usb/usbip`.
//! Every multi-byte field is big-endian, except the SETUP packet, which keeps USB's little-endian
//! byte order.

use std::fmt;

/// Protocol version carried by every OP_* message.
pub const VERSION: u16 = 0x0111;

pub const OP_REQ_DEVLIST: u16 = 0x8005;
pub const OP_REP_DEVLIST: u16 = 0x0005;
pub const OP_REQ_IMPORT: u16 = 0x8003;
pub const OP_REP_IMPORT: u16 = 0x0003;

/// `op_common.status` values.
pub const ST_OK: u32 = 0;
pub const ST_NA: u32 = 1;
pub const ST_DEV_BUSY: u32 = 2;
pub const ST_NODEV: u32 = 4;

pub const CMD_SUBMIT: u32 = 1;
pub const CMD_UNLINK: u32 = 2;
pub const RET_SUBMIT: u32 = 3;
pub const RET_UNLINK: u32 = 4;

/// `usbip_header` is 48 bytes for every command and reply.
pub const HEADER_LEN: usize = 48;
/// `op_common`: version, code, status.
pub const OP_COMMON_LEN: usize = 8;
/// `usbip_iso_packet_descriptor`.
pub const ISO_DESCRIPTOR_LEN: usize = 16;
pub const BUSID_LEN: usize = 32;
pub const PATH_LEN: usize = 256;
/// `usbip_usb_device`: path, busid, busnum, devnum, speed, ids and class bytes.
pub const DEVICE_RECORD_LEN: usize = PATH_LEN + BUSID_LEN + 12 + 6 + 6;
/// `usbip_usb_interface`: class, subclass, protocol, padding.
pub const INTERFACE_RECORD_LEN: usize = 4;

/// Most isochronous packets one URB may carry (usbip-win2 `max_iso_packets`, Linux `USBIP_MAX_ISO_PACKETS`).
pub const MAX_ISO_PACKETS: u32 = 1024;
/// Largest transfer this implementation accepts; anything bigger is a broken or hostile peer.
pub const MAX_TRANSFER: u32 = 16 << 20;

/// Linux errno values: USB/IP reports URB status as a negative errno, and both usbip-win2 and
/// Linux map them back to their own status codes.
pub mod errno {
    pub const EPIPE: i32 = 32;
    pub const ECONNRESET: i32 = 104;
    pub const ESHUTDOWN: i32 = 108;
}

/// Data direction of a CMD_SUBMIT.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    Out,
    In,
}

/// A decoded CMD_SUBMIT header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Submit {
    pub seqnum: u32,
    pub devid: u32,
    pub direction: Direction,
    /// Endpoint number, without the direction bit.
    pub ep: u8,
    pub transfer_flags: u32,
    pub transfer_buffer_length: u32,
    pub start_frame: i32,
    /// Isochronous packet count; non-isochronous transfers carry 0 (Linux) or -1 (usbip-win2).
    pub number_of_packets: i32,
    pub interval: i32,
    pub setup: [u8; 8],
}

impl Submit {
    /// Endpoint address with the direction bit (0x81 for IN 1).
    pub fn endpoint_address(&self) -> u8 {
        match self.direction {
            Direction::In => self.ep | 0x80,
            Direction::Out => self.ep,
        }
    }

    /// Bytes of OUT data that follow the header.
    pub fn out_len(&self) -> usize {
        match self.direction {
            Direction::Out => self.transfer_buffer_length as usize,
            Direction::In => 0,
        }
    }

    /// Isochronous packet descriptors that follow the OUT data.
    pub fn iso_packets(&self) -> usize {
        self.number_of_packets.max(0) as usize
    }
}

/// A decoded command from the client side.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Command {
    Submit(Submit),
    Unlink { seqnum: u32, victim: u32 },
}

/// The peer sent something that is not USB/IP.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProtocolError(pub String);

impl fmt::Display for ProtocolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "USB/IP protocol error: {}", self.0)
    }
}

impl std::error::Error for ProtocolError {}

impl From<ProtocolError> for std::io::Error {
    fn from(e: ProtocolError) -> Self {
        std::io::Error::new(std::io::ErrorKind::InvalidData, e)
    }
}

fn be32(b: &[u8], at: usize) -> u32 {
    u32::from_be_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

fn put32(b: &mut [u8], at: usize, v: u32) {
    b[at..at + 4].copy_from_slice(&v.to_be_bytes());
}

/// Decodes a CMD_SUBMIT or CMD_UNLINK header.
pub fn parse_command(h: &[u8; HEADER_LEN]) -> Result<Command, ProtocolError> {
    let seqnum = be32(h, 4);
    match be32(h, 0) {
        CMD_SUBMIT => {
            let direction = match be32(h, 12) {
                0 => Direction::Out,
                1 => Direction::In,
                d => return Err(ProtocolError(format!("direction {d}"))),
            };
            let ep = be32(h, 16);
            if ep > 15 {
                return Err(ProtocolError(format!("endpoint {ep}")));
            }
            let s = Submit {
                seqnum,
                devid: be32(h, 8),
                direction,
                ep: ep as u8,
                transfer_flags: be32(h, 20),
                transfer_buffer_length: be32(h, 24),
                start_frame: be32(h, 28) as i32,
                number_of_packets: be32(h, 32) as i32,
                interval: be32(h, 36) as i32,
                setup: h[40..48].try_into().unwrap(),
            };
            if s.transfer_buffer_length > MAX_TRANSFER {
                return Err(ProtocolError(format!("transfer of {} bytes", s.transfer_buffer_length)));
            }
            if s.number_of_packets > MAX_ISO_PACKETS as i32 || s.number_of_packets < -1 {
                return Err(ProtocolError(format!("{} isochronous packets", s.number_of_packets)));
            }
            Ok(Command::Submit(s))
        }
        CMD_UNLINK => Ok(Command::Unlink { seqnum, victim: be32(h, 20) }),
        c => Err(ProtocolError(format!("command {c:#x}"))),
    }
}

/// Writes a RET_SUBMIT header into `h[..48]`. A server's devid, direction and ep are zero.
pub fn write_ret_submit(h: &mut [u8], seqnum: u32, status: i32, actual_length: u32) {
    let h = &mut h[..HEADER_LEN];
    h.fill(0);
    put32(h, 0, RET_SUBMIT);
    put32(h, 4, seqnum);
    put32(h, 20, status as u32);
    put32(h, 24, actual_length);
    // start_frame, number_of_packets (0: not isochronous) and error_count stay zero.
}

/// Writes the RET_SUBMIT header of an isochronous transfer into `h[..48]`: `number_of_packets`
/// descriptors (and, for IN, `actual_length` bytes of packed data before them) follow it.
pub fn write_ret_submit_iso(
    h: &mut [u8],
    seqnum: u32,
    status: i32,
    actual_length: u32,
    start_frame: u32,
    number_of_packets: u32,
    error_count: u32,
) {
    write_ret_submit(h, seqnum, status, actual_length);
    put32(h, 28, start_frame);
    put32(h, 32, number_of_packets);
    put32(h, 36, error_count);
}

/// One `usbip_iso_packet_descriptor`: where a packet sits in the transfer buffer, how long it may
/// be, how long it was and how it went.
///
/// In a RET_SUBMIT the packets' IN data is sent packed (no gaps, `actual_length` each) while
/// `offset` keeps the value of the request; the client spreads the data back out
/// (Linux `usbip_pad_iso`, usbip-win2 `fill_isoc_data`, which checks the offsets).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct IsoPacket {
    pub offset: u32,
    pub length: u32,
    pub actual_length: u32,
    pub status: i32,
}

impl IsoPacket {
    pub fn parse(b: &[u8; ISO_DESCRIPTOR_LEN]) -> Self {
        Self { offset: be32(b, 0), length: be32(b, 4), actual_length: be32(b, 8), status: be32(b, 12) as i32 }
    }

    /// Writes the descriptor into `b[..16]`.
    pub fn write(&self, b: &mut [u8]) {
        put32(b, 0, self.offset);
        put32(b, 4, self.length);
        put32(b, 8, self.actual_length);
        put32(b, 12, self.status as u32);
    }
}

/// Writes a RET_UNLINK header into `h[..48]`.
pub fn write_ret_unlink(h: &mut [u8], seqnum: u32, status: i32) {
    let h = &mut h[..HEADER_LEN];
    h.fill(0);
    put32(h, 0, RET_UNLINK);
    put32(h, 4, seqnum);
    put32(h, 20, status as u32);
}

/// Writes `op_common` into `b[..8]`.
pub fn write_op_common(b: &mut [u8], code: u16, status: u32) {
    b[0..2].copy_from_slice(&VERSION.to_be_bytes());
    b[2..4].copy_from_slice(&code.to_be_bytes());
    put32(b, 4, status);
}

/// Decodes `op_common` into (version, code, status).
pub fn parse_op_common(b: &[u8; OP_COMMON_LEN]) -> (u16, u16, u32) {
    (u16::from_be_bytes([b[0], b[1]]), u16::from_be_bytes([b[2], b[3]]), be32(b, 4))
}

/// The fields of a `usbip_usb_device` record.
#[derive(Clone, Copy, Debug)]
pub struct DeviceRecord<'a> {
    pub path: &'a str,
    pub busid: &'a str,
    pub busnum: u32,
    pub devnum: u32,
    pub speed: u32,
    pub vendor: u16,
    pub product: u16,
    pub bcd_device: u16,
    pub class: (u8, u8, u8),
    pub config_value: u8,
    pub num_configurations: u8,
    pub num_interfaces: u8,
}

/// Writes a `usbip_usb_device` record into `b[..312]`. Strings are NUL padded (and truncated so a
/// NUL always remains).
pub fn write_device_record(b: &mut [u8], r: &DeviceRecord<'_>) {
    let b = &mut b[..DEVICE_RECORD_LEN];
    b.fill(0);
    copy_cstr(&mut b[..PATH_LEN], r.path);
    copy_cstr(&mut b[PATH_LEN..PATH_LEN + BUSID_LEN], r.busid);
    let t = &mut b[PATH_LEN + BUSID_LEN..];
    put32(t, 0, r.busnum);
    put32(t, 4, r.devnum);
    put32(t, 8, r.speed);
    t[12..14].copy_from_slice(&r.vendor.to_be_bytes());
    t[14..16].copy_from_slice(&r.product.to_be_bytes());
    t[16..18].copy_from_slice(&r.bcd_device.to_be_bytes());
    t[18] = r.class.0;
    t[19] = r.class.1;
    t[20] = r.class.2;
    t[21] = r.config_value;
    t[22] = r.num_configurations;
    t[23] = r.num_interfaces;
}

/// Copies `s` into a fixed-size, NUL-terminated field.
pub fn copy_cstr(dst: &mut [u8], s: &str) {
    let n = s.len().min(dst.len().saturating_sub(1));
    dst[..n].copy_from_slice(&s.as_bytes()[..n]);
    dst[n..].fill(0);
}

/// Reads a NUL-terminated string out of a fixed-size field.
pub fn read_cstr(src: &[u8]) -> &[u8] {
    let end = src.iter().position(|&b| b == 0).unwrap_or(src.len());
    &src[..end]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn submit_header(dir: u32, ep: u32, len: u32, packets: i32, setup: [u8; 8]) -> [u8; HEADER_LEN] {
        let mut h = [0u8; HEADER_LEN];
        put32(&mut h, 0, CMD_SUBMIT);
        put32(&mut h, 4, 7);
        put32(&mut h, 8, 0x0001_0002);
        put32(&mut h, 12, dir);
        put32(&mut h, 16, ep);
        put32(&mut h, 20, 0x200);
        put32(&mut h, 24, len);
        put32(&mut h, 32, packets as u32);
        put32(&mut h, 36, 4);
        h[40..].copy_from_slice(&setup);
        h
    }

    #[test]
    fn parses_submit_and_unlink() {
        let setup = [0x80, 6, 0, 1, 0, 0, 18, 0];
        let Command::Submit(s) = parse_command(&submit_header(1, 0, 18, -1, setup)).unwrap() else {
            panic!("not a submit");
        };
        assert_eq!((s.seqnum, s.devid, s.direction, s.ep), (7, 0x0001_0002, Direction::In, 0));
        assert_eq!((s.transfer_buffer_length, s.number_of_packets, s.interval), (18, -1, 4));
        assert_eq!((s.out_len(), s.iso_packets(), s.endpoint_address()), (0, 0, 0x80));
        assert_eq!(s.setup, setup);

        let Command::Submit(o) = parse_command(&submit_header(0, 1, 8, 0, [0; 8])).unwrap() else {
            panic!("not a submit");
        };
        assert_eq!((o.out_len(), o.endpoint_address()), (8, 0x01));

        let mut u = [0u8; HEADER_LEN];
        put32(&mut u, 0, CMD_UNLINK);
        put32(&mut u, 4, 9);
        put32(&mut u, 20, 7);
        assert_eq!(parse_command(&u).unwrap(), Command::Unlink { seqnum: 9, victim: 7 });
    }

    #[test]
    fn rejects_garbage() {
        assert!(parse_command(&submit_header(2, 0, 0, 0, [0; 8])).is_err());
        assert!(parse_command(&submit_header(1, 16, 0, 0, [0; 8])).is_err());
        assert!(parse_command(&submit_header(1, 1, MAX_TRANSFER + 1, 0, [0; 8])).is_err());
        assert!(parse_command(&submit_header(1, 1, 8, 1025, [0; 8])).is_err());
        let mut h = [0u8; HEADER_LEN];
        put32(&mut h, 0, RET_SUBMIT);
        assert!(parse_command(&h).is_err());
    }

    #[test]
    fn writes_replies() {
        let mut h = [0xAAu8; HEADER_LEN + 4];
        write_ret_submit(&mut h, 0x0102_0304, -errno::EPIPE, 20);
        assert_eq!(&h[..8], &[0, 0, 0, 3, 1, 2, 3, 4]);
        assert_eq!(&h[8..20], &[0; 12]);
        assert_eq!(&h[20..24], &(-32i32).to_be_bytes());
        assert_eq!(&h[24..28], &[0, 0, 0, 20]);
        assert_eq!(&h[28..48], &[0; 20]);
        assert_eq!(&h[48..], &[0xAA; 4], "nothing past the header");

        write_ret_unlink(&mut h, 5, -errno::ECONNRESET);
        assert_eq!(be32(&h, 0), RET_UNLINK);
        assert_eq!(be32(&h, 20) as i32, -104);

        write_ret_submit_iso(&mut h, 9, 0, 960, 0x8000_0001, 10, 0);
        assert_eq!((be32(&h, 0), be32(&h, 4), be32(&h, 24)), (RET_SUBMIT, 9, 960));
        assert_eq!((be32(&h, 28), be32(&h, 32), be32(&h, 36)), (0x8000_0001, 10, 0));
    }

    #[test]
    fn iso_packet_descriptors_round_trip() {
        let p = IsoPacket { offset: 192, length: 96, actual_length: 94, status: -errno::EPIPE };
        let mut b = [0u8; ISO_DESCRIPTOR_LEN];
        p.write(&mut b);
        assert_eq!(b, [0, 0, 0, 192, 0, 0, 0, 96, 0, 0, 0, 94, 0xFF, 0xFF, 0xFF, 0xE0]);
        assert_eq!(IsoPacket::parse(&b), p);
    }

    #[test]
    fn device_record_layout() {
        let mut b = [0xFFu8; DEVICE_RECORD_LEN];
        write_device_record(
            &mut b,
            &DeviceRecord {
                path: "/sys/devices/airhand-dock/1-1",
                busid: "1-1",
                busnum: 1,
                devnum: 1,
                speed: 2,
                vendor: 0x045E,
                product: 0x028E,
                bcd_device: 0x0114,
                class: (0xFF, 0xFF, 0xFF),
                config_value: 1,
                num_configurations: 1,
                num_interfaces: 4,
            },
        );
        assert_eq!(read_cstr(&b[..PATH_LEN]), b"/sys/devices/airhand-dock/1-1");
        assert_eq!(read_cstr(&b[PATH_LEN..PATH_LEN + BUSID_LEN]), b"1-1");
        assert_eq!(&b[288..300], &[0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 2]);
        assert_eq!(&b[300..312], &[0x04, 0x5E, 0x02, 0x8E, 0x01, 0x14, 0xFF, 0xFF, 0xFF, 1, 1, 4]);

        let mut op = [0u8; OP_COMMON_LEN];
        write_op_common(&mut op, OP_REP_IMPORT, ST_NODEV);
        assert_eq!(op, [0x01, 0x11, 0x00, 0x03, 0, 0, 0, 4]);
        assert_eq!(parse_op_common(&op), (VERSION, OP_REP_IMPORT, ST_NODEV));
    }
}
