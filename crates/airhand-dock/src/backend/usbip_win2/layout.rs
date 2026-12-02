//! Request layouts of usbip-win2's host controller IOCTLs, per driver release.
//!
//! The IOCTL codes are stable, but their structures (`include/usbip/vhci.h`) changed several
//! times, and the driver accepts a request only when its size field equals its own `sizeof`. A
//! wrong size is refused before anything happens, which is how the layout is discovered without
//! side effects:
//!
//! 1. `GET_IMPORTED_DEVICES` is answered only when `size` matches the release's
//!    `sizeof(get_imported_devices)`, header plus one row; the row size names a [`Family`].
//! 2. Within a family, attach and stop requests are tried in order; a size the driver refuses
//!    (`ERROR_INVALID_USER_BUFFER` and friends) moves on to the next layout.
//!
//! Every size and offset below is checked against `#[repr(C)]` mirrors of each release's header
//! in the tests at the bottom. The structures hold only fixed-size arrays and 32-bit or smaller
//! integers, so they are the same on x64 and ARM64.

// Compiled on every platform for the tests; only Windows uses it.
#![cfg_attr(not(windows), allow(dead_code))]

/// `busid`, `service` and `host`: the location fields, always in this order and with these sizes.
pub(crate) const BUSID_LEN: usize = 32;
pub(crate) const SERVICE_LEN: usize = 32;
pub(crate) const HOST_LEN: usize = 1025;
pub(crate) const SERVICE_AT: usize = BUSID_LEN;
pub(crate) const HOST_AT: usize = BUSID_LEN + SERVICE_LEN;

/// `base::size`, the first field of every request.
pub(crate) const SIZE_FIELD: usize = 4;
/// Where `plugin_hardware` returns the port (right after `size`, in every release).
pub(crate) const PLUGIN_PORT_AT: usize = 4;
/// `plugout_hardware { ULONG size; int port; }`, the same in every release.
pub(crate) const PLUGOUT_SIZE: usize = 8;

/// One release's attach and stop requests.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Layout {
    /// Releases that speak it.
    pub name: &'static str,
    /// `sizeof(plugin_hardware)`.
    pub plugin_size: usize,
    /// Offset of `busid` in `plugin_hardware`.
    pub plugin_location: usize,
    /// Offset of `wsk_events` (the low latency receive mode) in `plugin_hardware`, if any.
    pub plugin_wsk_events: Option<usize>,
    /// `sizeof(stop_attach_attempts)`.
    pub stop_size: usize,
    /// Offset of `busid` in `stop_attach_attempts`.
    pub stop_location: usize,
}

/// Releases whose imported-device rows have the same size.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Family {
    /// `sizeof(imported_device)`.
    pub row_size: usize,
    /// Offset of `busid` in a row (the port is always at offset 0).
    pub row_location: usize,
    /// Candidates, newest first.
    pub layouts: &'static [Layout],
}

impl Family {
    /// `sizeof(get_imported_devices)`: the size field plus one row.
    pub(crate) const fn list_size(&self) -> usize {
        SIZE_FIELD + self.row_size
    }
}

pub(crate) const V0_9_8_1: Layout = Layout {
    name: "0.9.8.1",
    plugin_size: 1124,
    plugin_location: 12,
    plugin_wsk_events: Some(1120),
    stop_size: 1108,
    stop_location: 12,
};

/// The development branch after 0.9.8.1 (location wrapped in `imported_device_config`).
pub(crate) const V0_9_8_2: Layout = Layout {
    name: "0.9.8.2+",
    plugin_size: 1120,
    plugin_location: 12,
    plugin_wsk_events: Some(1117),
    stop_size: 1100,
    stop_location: 8,
};

pub(crate) const V0_9_8_0: Layout = Layout {
    name: "0.9.8.0",
    plugin_size: 1120,
    plugin_location: 8,
    plugin_wsk_events: Some(1116),
    stop_size: 1104,
    stop_location: 8,
};

pub(crate) const V0_9_7_8: Layout = Layout {
    name: "0.9.7.8",
    plugin_size: 1116,
    plugin_location: 8,
    plugin_wsk_events: None,
    stop_size: 1104,
    stop_location: 8,
};

pub(crate) const V0_9_7_0: Layout = Layout {
    name: "0.9.7.0-0.9.7.7",
    plugin_size: 1100,
    plugin_location: 8,
    plugin_wsk_events: None,
    stop_size: 1104,
    stop_location: 8,
};

/// Known families, tried in this order.
pub(crate) const FAMILIES: [Family; 3] = [
    Family { row_size: 1132, row_location: 8, layouts: &[V0_9_8_1, V0_9_8_2] },
    Family { row_size: 1128, row_location: 4, layouts: &[V0_9_8_0, V0_9_7_8] },
    Family { row_size: 1108, row_location: 4, layouts: &[V0_9_7_0] },
];

/// The location of a request: what the driver connects to.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Location {
    pub host: String,
    pub service: String,
    pub busid: String,
}

impl Location {
    /// Writes the three fields at `at` (the buffer must be zeroed there).
    pub(crate) fn write(&self, buf: &mut [u8], at: usize) {
        put(&mut buf[at..at + BUSID_LEN], &self.busid);
        put(&mut buf[at + SERVICE_AT..at + SERVICE_AT + SERVICE_LEN], &self.service);
        put(&mut buf[at + HOST_AT..at + HOST_AT + HOST_LEN], &self.host);
    }

    pub(crate) fn read(buf: &[u8], at: usize) -> Self {
        Self {
            busid: get(&buf[at..at + BUSID_LEN]),
            service: get(&buf[at + SERVICE_AT..at + SERVICE_AT + SERVICE_LEN]),
            host: get(&buf[at + HOST_AT..at + HOST_AT + HOST_LEN]),
        }
    }
}

fn put(dst: &mut [u8], s: &str) {
    let n = s.len().min(dst.len() - 1);
    dst[..n].copy_from_slice(&s.as_bytes()[..n]);
}

fn get(src: &[u8]) -> String {
    let end = src.iter().position(|&b| b == 0).unwrap_or(src.len());
    String::from_utf8_lossy(&src[..end]).into_owned()
}

/// A `plugin_hardware` request for `layout`.
pub(crate) fn plugin_request(layout: &Layout, location: &Location, low_latency: bool) -> Vec<u8> {
    let mut buf = vec![0u8; layout.plugin_size];
    buf[..4].copy_from_slice(&(layout.plugin_size as u32).to_le_bytes());
    location.write(&mut buf, layout.plugin_location);
    if let Some(at) = layout.plugin_wsk_events {
        buf[at] = u8::from(low_latency);
    }
    buf
}

/// A `stop_attach_attempts` request for `layout`. With only `host` set the driver validates the
/// size and then refuses the request with `ERROR_INVALID_PARAMETER`: the side-effect-free probe.
pub(crate) fn stop_request(layout: &Layout, location: &Location) -> Vec<u8> {
    let mut buf = vec![0u8; layout.stop_size];
    buf[..4].copy_from_slice(&(layout.stop_size as u32).to_le_bytes());
    location.write(&mut buf, layout.stop_location);
    buf
}

/// The rows of a `GET_IMPORTED_DEVICES` reply of `len` bytes: (port, location).
pub(crate) fn parse_rows(family: &Family, reply: &[u8]) -> Vec<(i32, Location)> {
    let Some(rows) = reply.get(SIZE_FIELD..) else {
        return Vec::new();
    };
    rows.chunks_exact(family.row_size)
        .map(|row| {
            let port = i32::from_le_bytes([row[0], row[1], row[2], row[3]]);
            (port, Location::read(row, family.row_location))
        })
        .filter(|(port, _)| *port > 0)
        .collect()
}

#[cfg(test)]
mod tests {
    //! `#[repr(C)]` mirrors of each release's header. MSVC lays a base class out like a leading
    //! member of the same type, so `struct plugin_hardware : base, imported_device_location {...}`
    //! is mirrored as `{ base, location, ... }`.

    use super::*;
    use std::mem::{offset_of, size_of};

    #[repr(C)]
    struct Loc {
        busid: [u8; BUSID_LEN],
        service: [u8; SERVICE_LEN],
        host: [u8; HOST_LEN],
    }

    // 0.9.7.0 - 0.9.8.0: imported_device_location { int port; busid; service; host; }
    #[repr(C)]
    struct Loc0970 {
        port: i32,
        loc: Loc,
    }
    #[repr(C)]
    struct Plugin0970 {
        size: u32,
        loc: Loc0970,
    }
    #[repr(C)]
    struct Stop0970 {
        size: u32,
        loc: Loc0970,
        count: i32,
    }
    #[repr(C)]
    struct Row0970 {
        loc: Loc0970,
        devid: u32,
        speed: i32,
        vendor: u16,
        product: u16,
    }

    // 0.9.7.8: plugin_hardware gains a serial, rows a serial and iSerialNumber.
    #[repr(C)]
    struct Plugin0978 {
        size: u32,
        loc: Loc0970,
        serial: [u8; 16],
    }
    #[repr(C)]
    struct Props0978 {
        devid: u32,
        speed: i32,
        vendor: u16,
        product: u16,
        serial: [u8; 16],
        iserial: u8,
    }
    #[repr(C)]
    struct Row0978 {
        loc: Loc0970,
        props: Props0978,
    }

    // 0.9.8.0: plus wsk_events.
    #[repr(C)]
    struct Plugin0980 {
        size: u32,
        loc: Loc0970,
        serial: [u8; 16],
        wsk_events: bool,
    }
    #[repr(C)]
    struct Props0980 {
        devid: u32,
        speed: i32,
        vendor: u16,
        product: u16,
        serial: [u8; 16],
        iserial: u8,
        wsk_events: bool,
    }
    #[repr(C)]
    struct Row0980 {
        loc: Loc0970,
        props: Props0980,
    }

    // 0.9.8.1: location_hash after port.
    #[repr(C)]
    struct Loc0981 {
        port: i32,
        hash: u32,
        loc: Loc,
    }
    #[repr(C)]
    struct Plugin0981 {
        size: u32,
        loc: Loc0981,
        serial: [u8; 16],
        wsk_events: bool,
    }
    #[repr(C)]
    struct Stop0981 {
        size: u32,
        loc: Loc0981,
        count: i32,
    }
    #[repr(C)]
    struct Row0981 {
        loc: Loc0981,
        props: Props0980,
    }

    // After 0.9.8.1: imported_device_config { location; serial; wsk_events; }.
    #[repr(C)]
    struct Config {
        loc: Loc,
        serial: [u8; 16],
        wsk_events: bool,
    }
    #[repr(C)]
    struct PluginNext {
        size: u32,
        port: i32,
        hash: u32,
        config: Config,
    }
    #[repr(C)]
    struct StopNext {
        size: u32,
        count: i32,
        loc: Loc,
    }
    #[repr(C)]
    struct HwNext {
        devid: u32,
        speed: i32,
        vendor: u16,
        product: u16,
        iserial: u8,
    }
    #[repr(C)]
    struct RowNext {
        port: i32,
        hash: u32,
        config: Config,
        hw: HwNext,
    }

    #[test]
    fn layouts_match_the_headers() {
        let check = |l: &Layout, plugin: usize, location: usize, wsk: Option<usize>, stop: usize, stop_loc: usize| {
            assert_eq!(
                (l.plugin_size, l.plugin_location, l.plugin_wsk_events, l.stop_size, l.stop_location),
                (plugin, location, wsk, stop, stop_loc),
                "{}",
                l.name
            );
        };
        check(
            &V0_9_7_0,
            size_of::<Plugin0970>(),
            offset_of!(Plugin0970, loc.loc),
            None,
            size_of::<Stop0970>(),
            offset_of!(Stop0970, loc.loc),
        );
        check(
            &V0_9_7_8,
            size_of::<Plugin0978>(),
            offset_of!(Plugin0978, loc.loc),
            None,
            size_of::<Stop0970>(),
            offset_of!(Stop0970, loc.loc),
        );
        check(
            &V0_9_8_0,
            size_of::<Plugin0980>(),
            offset_of!(Plugin0980, loc.loc),
            Some(offset_of!(Plugin0980, wsk_events)),
            size_of::<Stop0970>(),
            offset_of!(Stop0970, loc.loc),
        );
        check(
            &V0_9_8_1,
            size_of::<Plugin0981>(),
            offset_of!(Plugin0981, loc.loc),
            Some(offset_of!(Plugin0981, wsk_events)),
            size_of::<Stop0981>(),
            offset_of!(Stop0981, loc.loc),
        );
        check(
            &V0_9_8_2,
            size_of::<PluginNext>(),
            offset_of!(PluginNext, config.loc),
            Some(offset_of!(PluginNext, config.wsk_events)),
            size_of::<StopNext>(),
            offset_of!(StopNext, loc),
        );

        // The port the driver returns, and the published sizes (as also used by GKMD and VIIPER).
        assert_eq!(offset_of!(Plugin0970, loc.port), PLUGIN_PORT_AT);
        assert_eq!(offset_of!(Plugin0981, loc.port), PLUGIN_PORT_AT);
        assert_eq!(offset_of!(PluginNext, port), PLUGIN_PORT_AT);
        assert_eq!((V0_9_8_1.plugin_size, V0_9_8_1.stop_size), (1124, 1108));
        assert_eq!((V0_9_8_0.plugin_size, V0_9_8_0.stop_size), (1120, 1104));
        assert_eq!((V0_9_7_0.plugin_size, V0_9_7_0.stop_size), (1100, 1104));
    }

    #[test]
    fn families_match_the_headers() {
        let rows = [
            (size_of::<Row0981>(), offset_of!(Row0981, loc.loc)),
            (size_of::<RowNext>(), offset_of!(RowNext, config.loc)),
            (size_of::<Row0980>(), offset_of!(Row0980, loc.loc)),
            (size_of::<Row0978>(), offset_of!(Row0978, loc.loc)),
            (size_of::<Row0970>(), offset_of!(Row0970, loc.loc)),
        ];
        let families: Vec<(usize, usize)> =
            FAMILIES.iter().flat_map(|f| f.layouts.iter().map(move |_| (f.row_size, f.row_location))).collect();
        assert_eq!(families, rows);
        assert_eq!(rows.map(|r| r.0), [1132, 1132, 1128, 1128, 1108]);
        // Row sizes tell the families apart.
        assert!(FAMILIES.windows(2).all(|w| w[0].row_size != w[1].row_size));
        // Within a family, plugin sizes tell the releases apart.
        for f in FAMILIES {
            for (i, a) in f.layouts.iter().enumerate() {
                assert!(f.layouts[i + 1..].iter().all(|b| b.plugin_size != a.plugin_size));
            }
        }
    }

    #[test]
    fn builds_requests_and_parses_rows() {
        let loc = Location { host: "127.0.0.1".into(), service: "47240".into(), busid: "731-1".into() };
        let r = plugin_request(&V0_9_8_1, &loc, true);
        assert_eq!(r.len(), 1124);
        assert_eq!(&r[..4], &1124u32.to_le_bytes());
        assert_eq!(&r[12..17], b"731-1");
        assert_eq!(&r[12 + SERVICE_AT..12 + SERVICE_AT + 6], b"47240\0");
        assert_eq!(&r[12 + HOST_AT..12 + HOST_AT + 10], b"127.0.0.1\0");
        assert_eq!(r[1120], 1);
        assert_eq!(Location::read(&r, 12), loc);
        assert_eq!(plugin_request(&V0_9_7_0, &loc, true).len(), 1100);

        let s = stop_request(&V0_9_8_2, &loc);
        assert_eq!((s.len(), &s[8..13]), (1100, &b"731-1"[..]));

        let family = FAMILIES[1];
        let mut reply = vec![0u8; SIZE_FIELD + 2 * family.row_size];
        for (i, port) in [3i32, 0].into_iter().enumerate() {
            let at = SIZE_FIELD + i * family.row_size;
            reply[at..at + 4].copy_from_slice(&port.to_le_bytes());
            loc.write(&mut reply, at + family.row_location);
        }
        assert_eq!(parse_rows(&family, &reply), [(3, loc)]);
        assert!(parse_rows(&family, &[0, 0]).is_empty());
    }
}
