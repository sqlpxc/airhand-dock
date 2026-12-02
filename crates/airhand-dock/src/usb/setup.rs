//! The 8-byte SETUP packet of control transfers (USB 2.0 §9.3).

/// Standard request codes (`bRequest`, USB 2.0 table 9-4).
pub mod request {
    pub const GET_STATUS: u8 = 0x00;
    pub const CLEAR_FEATURE: u8 = 0x01;
    pub const SET_FEATURE: u8 = 0x03;
    pub const SET_ADDRESS: u8 = 0x05;
    pub const GET_DESCRIPTOR: u8 = 0x06;
    pub const SET_DESCRIPTOR: u8 = 0x07;
    pub const GET_CONFIGURATION: u8 = 0x08;
    pub const SET_CONFIGURATION: u8 = 0x09;
    pub const GET_INTERFACE: u8 = 0x0A;
    pub const SET_INTERFACE: u8 = 0x0B;
    pub const SYNCH_FRAME: u8 = 0x0C;
}

/// Descriptor types (`wValue` high byte of GET_DESCRIPTOR).
pub mod descriptor_type {
    pub const DEVICE: u8 = 0x01;
    pub const CONFIGURATION: u8 = 0x02;
    pub const STRING: u8 = 0x03;
    pub const INTERFACE: u8 = 0x04;
    pub const ENDPOINT: u8 = 0x05;
    pub const DEVICE_QUALIFIER: u8 = 0x06;
    pub const OTHER_SPEED_CONFIGURATION: u8 = 0x07;
    pub const BOS: u8 = 0x0F;
    pub const HID: u8 = 0x21;
    pub const HID_REPORT: u8 = 0x22;
}

/// Request type field of `bmRequestType` (bits 5..6).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RequestKind {
    Standard,
    Class,
    Vendor,
    Reserved,
}

/// Recipient field of `bmRequestType` (bits 0..4).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Recipient {
    Device,
    Interface,
    Endpoint,
    Other,
    Reserved(u8),
}

/// A decoded SETUP packet. Multi-byte fields are little-endian on the wire.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct SetupPacket {
    pub request_type: u8,
    pub request: u8,
    pub value: u16,
    pub index: u16,
    pub length: u16,
}

impl SetupPacket {
    pub const fn from_bytes(b: [u8; 8]) -> Self {
        Self {
            request_type: b[0],
            request: b[1],
            value: u16::from_le_bytes([b[2], b[3]]),
            index: u16::from_le_bytes([b[4], b[5]]),
            length: u16::from_le_bytes([b[6], b[7]]),
        }
    }

    pub const fn to_bytes(self) -> [u8; 8] {
        let v = self.value.to_le_bytes();
        let i = self.index.to_le_bytes();
        let l = self.length.to_le_bytes();
        [self.request_type, self.request, v[0], v[1], i[0], i[1], l[0], l[1]]
    }

    /// Data stage flows from the device to the host.
    pub const fn is_in(self) -> bool {
        self.request_type & 0x80 != 0
    }

    pub const fn kind(self) -> RequestKind {
        match (self.request_type >> 5) & 0x03 {
            0 => RequestKind::Standard,
            1 => RequestKind::Class,
            2 => RequestKind::Vendor,
            _ => RequestKind::Reserved,
        }
    }

    pub const fn recipient(self) -> Recipient {
        match self.request_type & 0x1F {
            0 => Recipient::Device,
            1 => Recipient::Interface,
            2 => Recipient::Endpoint,
            3 => Recipient::Other,
            r => Recipient::Reserved(r),
        }
    }

    /// High byte of `wValue` (descriptor type for GET_DESCRIPTOR).
    pub const fn value_high(self) -> u8 {
        (self.value >> 8) as u8
    }

    /// Low byte of `wValue` (descriptor index for GET_DESCRIPTOR).
    pub const fn value_low(self) -> u8 {
        self.value as u8
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_and_decodes_fields() {
        // GET_DESCRIPTOR(string 3, en-US), 255 bytes
        let raw = [0x80, 0x06, 0x03, 0x03, 0x09, 0x04, 0xFF, 0x00];
        let s = SetupPacket::from_bytes(raw);
        assert_eq!(s.to_bytes(), raw);
        assert!(s.is_in());
        assert_eq!(s.kind(), RequestKind::Standard);
        assert_eq!(s.recipient(), Recipient::Device);
        assert_eq!((s.value_high(), s.value_low()), (descriptor_type::STRING, 3));
        assert_eq!((s.index, s.length), (0x0409, 255));

        // The Xbox 360 capability request: vendor, interface, device to host
        let v = SetupPacket::from_bytes([0xC1, 0x01, 0x00, 0x01, 0, 0, 20, 0]);
        assert_eq!(v.kind(), RequestKind::Vendor);
        assert_eq!(v.recipient(), Recipient::Interface);
        // usbip-win2's hub port reset: class, other, host to device
        let r = SetupPacket::from_bytes([0x23, 0x03, 0x04, 0, 1, 0, 0, 0]);
        assert_eq!((r.kind(), r.recipient(), r.is_in()), (RequestKind::Class, Recipient::Other, false));
    }
}
