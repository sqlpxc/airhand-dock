//! Device descriptors and what the link derives from them.
//!
//! Descriptors are kept as the exact bytes a real device returns: they are built once when the
//! device is created and served by slicing, so answering GET_DESCRIPTOR never allocates.

use std::time::Duration;

use crate::error::{Error, ErrorKind, Result};
use crate::usb::descriptor_type;

/// Bus speed reported to the host. The values are those of the `usb_device_speed` enum that
/// USB/IP carries on the wire (Linux `include/uapi/linux/usb/ch9.h`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u32)]
pub enum Speed {
    Low = 1,
    Full = 2,
    High = 3,
    Super = 5,
}

impl Speed {
    /// One bus frame, the unit of isochronous frame numbers: 1 ms at low and full speed, a 125 µs
    /// microframe at high and super speed.
    pub const fn frame(self) -> Duration {
        match self {
            Self::Low | Self::Full => Duration::from_millis(1),
            Self::High | Self::Super => Duration::from_micros(125),
        }
    }
}

/// Transfer type of an endpoint (`bmAttributes` bits 0..1).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum EndpointKind {
    Control,
    Isochronous,
    Bulk,
    Interrupt,
}

/// One endpoint as declared in the configuration descriptor.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct EndpointInfo {
    /// `bEndpointAddress`, direction bit included (0x81 = IN 1).
    pub address: u8,
    pub kind: EndpointKind,
    pub max_packet_size: u16,
    pub interval: u8,
    /// Interface number the endpoint belongs to.
    pub interface: u8,
}

impl EndpointInfo {
    /// Frames between two packets of an isochronous endpoint: `2^(bInterval-1)`, with `bInterval`
    /// taken as 1-16 (USB 2.0 §9.6.6).
    pub fn iso_period(&self) -> u64 {
        1 << (self.interval.clamp(1, 16) - 1)
    }
}

/// Language ID list returned for string index 0: US English only.
const LANGUAGES: [u8; 4] = [4, descriptor_type::STRING, 0x09, 0x04];

/// Everything the link needs to know about a device: its descriptors, plus lookup tables derived
/// from them once, when the device is created.
///
/// One configuration is supported, which covers every device this crate emulates.
#[derive(Clone, Debug)]
pub struct DeviceInfo {
    speed: Speed,
    device: [u8; 18],
    config: Box<[u8]>,
    /// Encoded string descriptors by index; index 0 is the language list.
    strings: Vec<Option<Box<[u8]>>>,
    /// Endpoints by [`endpoint_slot`].
    endpoints: [Option<EndpointInfo>; 32],
    /// (interface, alternate setting) pairs present in the configuration.
    alternates: Vec<(u8, u8)>,
}

/// Index of an endpoint address in per-endpoint tables: OUT 0..15, IN 16..31.
pub(crate) const fn endpoint_slot(address: u8) -> usize {
    ((address & 0x0F) | ((address & 0x80) >> 3)) as usize
}

impl DeviceInfo {
    /// Validates the descriptors and builds the lookup tables.
    ///
    /// `device` is the 18-byte device descriptor and `config` the complete configuration
    /// descriptor (`wTotalLength` bytes: configuration, interfaces, class-specific descriptors and
    /// endpoints).
    pub fn new(speed: Speed, device: [u8; 18], config: impl Into<Box<[u8]>>) -> Result<Self> {
        let config = config.into();
        let bad = |what: &str| Error::new(ErrorKind::InvalidArgument, format!("invalid descriptor: {what}"));

        if device[0] != 18 || device[1] != descriptor_type::DEVICE {
            return Err(bad("device descriptor header"));
        }
        if device[17] != 1 {
            return Err(bad("exactly one configuration is supported"));
        }
        if config.len() < 9 || config[0] != 9 || config[1] != descriptor_type::CONFIGURATION {
            return Err(bad("configuration descriptor header"));
        }
        if usize::from(u16::from_le_bytes([config[2], config[3]])) != config.len() {
            return Err(bad("wTotalLength does not match the configuration length"));
        }

        let mut endpoints = [None; 32];
        let mut alternates = Vec::new();
        let mut interface = None;
        let mut at = 0;
        while at < config.len() {
            let len = usize::from(config[at]);
            if len < 2 || at + len > config.len() {
                return Err(bad("descriptor length runs past the configuration"));
            }
            let d = &config[at..at + len];
            match d[1] {
                descriptor_type::INTERFACE if len >= 9 => {
                    interface = Some(d[2]);
                    alternates.push((d[2], d[3]));
                }
                descriptor_type::ENDPOINT if len >= 7 => {
                    let Some(interface) = interface else {
                        return Err(bad("endpoint outside an interface"));
                    };
                    let address = d[2];
                    if address & 0x0F == 0 {
                        return Err(bad("endpoint 0 cannot be declared"));
                    }
                    let kind = match d[3] & 0x03 {
                        0 => EndpointKind::Control,
                        1 => EndpointKind::Isochronous,
                        2 => EndpointKind::Bulk,
                        _ => EndpointKind::Interrupt,
                    };
                    endpoints[endpoint_slot(address)] = Some(EndpointInfo {
                        address,
                        kind,
                        max_packet_size: u16::from_le_bytes([d[4], d[5]]) & 0x07FF,
                        interval: d[6],
                        interface,
                    });
                }
                _ => {}
            }
            at += len;
        }
        if alternates.iter().filter(|(_, alt)| *alt == 0).count() != usize::from(config[4]) {
            return Err(bad("bNumInterfaces does not match the interface descriptors"));
        }

        Ok(Self { speed, device, config, strings: vec![Some(LANGUAGES.into())], endpoints, alternates })
    }

    /// Sets string descriptor `index` (1..=255) to `text`. Strings longer than a descriptor can
    /// hold (126 UTF-16 code units) are truncated.
    pub fn with_string(mut self, index: u8, text: &str) -> Self {
        assert_ne!(index, 0, "string index 0 is the language list");
        let mut d = vec![0, descriptor_type::STRING];
        for unit in text.encode_utf16().take(126) {
            d.extend_from_slice(&unit.to_le_bytes());
        }
        d[0] = d.len() as u8;
        let i = usize::from(index);
        if self.strings.len() <= i {
            self.strings.resize(i + 1, None);
        }
        self.strings[i] = Some(d.into());
        self
    }

    pub fn speed(&self) -> Speed {
        self.speed
    }

    pub fn device_descriptor(&self) -> &[u8; 18] {
        &self.device
    }

    pub fn config_descriptor(&self) -> &[u8] {
        &self.config
    }

    /// Encoded string descriptor `index`, if the device has one.
    pub fn string(&self, index: u8) -> Option<&[u8]> {
        self.strings.get(usize::from(index))?.as_deref()
    }

    /// The endpoint with this address (direction bit included), if the configuration declares it.
    pub fn endpoint(&self, address: u8) -> Option<EndpointInfo> {
        self.endpoints[endpoint_slot(address)]
    }

    pub fn vendor_id(&self) -> u16 {
        u16::from_le_bytes([self.device[8], self.device[9]])
    }

    pub fn product_id(&self) -> u16 {
        u16::from_le_bytes([self.device[10], self.device[11]])
    }

    pub fn bcd_device(&self) -> u16 {
        u16::from_le_bytes([self.device[12], self.device[13]])
    }

    /// `bDeviceClass`, `bDeviceSubClass`, `bDeviceProtocol`.
    pub fn class(&self) -> (u8, u8, u8) {
        (self.device[4], self.device[5], self.device[6])
    }

    pub fn num_interfaces(&self) -> u8 {
        self.config[4]
    }

    /// `bConfigurationValue` of the (only) configuration.
    pub fn config_value(&self) -> u8 {
        self.config[5]
    }

    /// `bmAttributes` bit 6.
    pub fn self_powered(&self) -> bool {
        self.config[7] & 0x40 != 0
    }

    /// Whether any endpoint is isochronous (the link then paces transfers on a frame clock).
    pub fn has_isochronous(&self) -> bool {
        self.isochronous_endpoints() > 0
    }

    /// How many endpoints are isochronous.
    pub(crate) fn isochronous_endpoints(&self) -> usize {
        self.endpoints.iter().flatten().filter(|e| e.kind == EndpointKind::Isochronous).count()
    }

    /// Whether the configuration has this alternate setting of this interface.
    pub fn has_alternate(&self, interface: u8, alternate: u8) -> bool {
        self.alternates.contains(&(interface, alternate))
    }

    /// Class, subclass and protocol of each interface's alternate setting 0, in order
    /// (the interface list of a USB/IP device record).
    pub(crate) fn interface_classes(&self) -> impl Iterator<Item = (u8, u8, u8)> + '_ {
        self.descriptors()
            .filter(|d| d[1] == descriptor_type::INTERFACE && d.len() >= 9 && d[3] == 0)
            .map(|d| (d[5], d[6], d[7]))
    }

    /// The first descriptor of type `ty` inside the block of `interface` (alternate setting 0):
    /// what GET_DESCRIPTOR addressed to an interface returns, e.g. a HID class descriptor.
    pub(crate) fn interface_descriptor(&self, interface: u8, ty: u8) -> Option<&[u8]> {
        let mut inside = false;
        for d in self.descriptors() {
            if d[1] == descriptor_type::INTERFACE && d.len() >= 9 {
                if inside {
                    return None;
                }
                inside = d[2] == interface && d[3] == 0;
            } else if inside && d[1] == ty {
                return Some(d);
            }
        }
        None
    }

    /// The descriptors of the configuration, one slice each (validated in [`DeviceInfo::new`]).
    fn descriptors(&self) -> impl Iterator<Item = &[u8]> + '_ {
        let mut at = 0;
        std::iter::from_fn(move || {
            let len = usize::from(*self.config.get(at)?);
            let d = &self.config[at..at + len];
            at += len;
            Some(d)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A minimal HID-like device: one interface, IN 0x81 interrupt, OUT 0x02 bulk.
    fn sample() -> DeviceInfo {
        let device = [18, 1, 0x00, 0x02, 0, 0, 0, 64, 0x34, 0x12, 0x78, 0x56, 0x00, 0x01, 1, 2, 0, 1];
        let config = vec![
            9, 2, 41, 0, 1, 1, 0, 0xC0, 50, // configuration, total 41
            9, 4, 0, 0, 2, 3, 0, 0, 0, // interface 0
            9, 0x21, 0x11, 0x01, 0, 1, 0x22, 20, 0, // HID class descriptor
            7, 5, 0x81, 3, 8, 0, 4, // EP 0x81 interrupt
            7, 5, 0x02, 2, 64, 0, 0, // EP 0x02 bulk
        ];
        DeviceInfo::new(Speed::Full, device, config).unwrap().with_string(1, "Maker").with_string(2, "Thing ©")
    }

    #[test]
    fn derives_endpoints_and_interfaces() {
        let info = sample();
        assert_eq!((info.vendor_id(), info.product_id(), info.bcd_device()), (0x1234, 0x5678, 0x0100));
        assert_eq!((info.num_interfaces(), info.config_value(), info.self_powered()), (1, 1, true));
        let ep = info.endpoint(0x81).unwrap();
        assert_eq!((ep.kind, ep.max_packet_size, ep.interval, ep.interface), (EndpointKind::Interrupt, 8, 4, 0));
        assert_eq!(info.endpoint(0x02).unwrap().kind, EndpointKind::Bulk);
        assert!(info.endpoint(0x01).is_none() && info.endpoint(0x82).is_none());
        assert!(info.has_alternate(0, 0) && !info.has_alternate(0, 1));
        assert!(!info.has_isochronous());
        assert_eq!(EndpointInfo { interval: 4, ..ep }.iso_period(), 8);
        assert_eq!(EndpointInfo { interval: 0, ..ep }.iso_period(), 1);
        assert_eq!(Speed::Full.frame(), Duration::from_millis(1));
        assert_eq!(Speed::High.frame(), Duration::from_micros(125));
        assert_eq!(info.interface_classes().collect::<Vec<_>>(), [(3, 0, 0)]);
        assert_eq!(info.interface_descriptor(0, 0x21).unwrap()[..2], [9, 0x21]);
        assert!(info.interface_descriptor(1, 0x21).is_none());
    }

    #[test]
    fn encodes_strings_as_utf16() {
        let info = sample();
        assert_eq!(info.string(0).unwrap(), &LANGUAGES);
        let s = info.string(2).unwrap();
        assert_eq!(s[0] as usize, s.len());
        assert_eq!(s[1], descriptor_type::STRING);
        let text: Vec<u16> = s[2..].chunks(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
        assert_eq!(String::from_utf16(&text).unwrap(), "Thing ©");
        assert!(info.string(3).is_none());
        let long = sample().with_string(9, &"x".repeat(400));
        assert_eq!(long.string(9).unwrap().len(), 2 + 126 * 2);
    }

    #[test]
    fn rejects_inconsistent_descriptors() {
        let device = *sample().device_descriptor();
        let mut config = sample().config_descriptor().to_vec();
        config[2] = 40; // wTotalLength off by one
        assert!(DeviceInfo::new(Speed::Full, device, config.clone()).is_err());
        config[2] = 41;
        config[4] = 2; // claims two interfaces
        assert!(DeviceInfo::new(Speed::Full, device, config.clone()).is_err());
        config[4] = 1;
        config[9] = 0; // zero-length descriptor
        assert!(DeviceInfo::new(Speed::Full, device, config).is_err());
    }
}
