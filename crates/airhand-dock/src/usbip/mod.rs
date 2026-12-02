//! USB/IP: the wire format, the per-device link that answers URBs, and a TCP server that exports
//! devices to USB/IP clients (usbip-win2's kernel driver, Linux `usbip attach`).

pub(crate) mod link;
pub mod proto;
pub(crate) mod server;
pub(crate) mod stream;

use std::fmt;

/// Where a device sits on the virtual bus: the USB/IP bus id `"<bus>-<dev>"` and device id
/// `bus << 16 | dev`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct DeviceId {
    pub bus: u16,
    pub dev: u16,
}

impl DeviceId {
    pub const fn devid(self) -> u32 {
        (self.bus as u32) << 16 | self.dev as u32
    }

    /// Parses `"<bus>-<dev>"`.
    pub fn parse(busid: &[u8]) -> Option<Self> {
        let s = std::str::from_utf8(busid).ok()?;
        let (bus, dev) = s.split_once('-')?;
        let id = Self { bus: bus.parse().ok()?, dev: dev.parse().ok()? };
        // Only the canonical spelling ("1-02" or "+1-2" name nothing).
        (id.to_string() == s).then_some(id)
    }
}

impl fmt::Display for DeviceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}-{}", self.bus, self.dev)
    }
}

#[cfg(test)]
mod tests {
    use super::DeviceId;

    #[test]
    fn busid_round_trip() {
        let id = DeviceId { bus: 731, dev: 4 };
        assert_eq!(id.to_string(), "731-4");
        assert_eq!(id.devid(), 731 << 16 | 4);
        assert_eq!(DeviceId::parse(b"731-4"), Some(id));
        for bad in [&b"731-04"[..], b"+731-4", b"731", b"a-b", b"1-2-3", b"70000-1", b""] {
            assert_eq!(DeviceId::parse(bad), None, "{:?}", String::from_utf8_lossy(bad));
        }
    }
}
