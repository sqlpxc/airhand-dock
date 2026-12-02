# Architecture

[← README](../README.md)

## Layers

```text
crates/airhand-dock/src
├── usb/        Device model, independent of any transport
│   ├── descriptor.rs   DeviceInfo: descriptors as bytes + tables derived once (endpoints, alternates, strings)
│   ├── device.rs       UsbDevice trait, VirtualDevice handle, LinkEvent
│   └── setup.rs        SETUP packets, request and descriptor constants
├── usbip/      USB/IP
│   ├── proto.rs        Wire format (OP_*, CMD_*/RET_*, device records)
│   ├── link.rs         One device's connection: answers URBs from a UsbDevice
│   ├── server.rs       TCP server: device list, import (admission, busy, unknown bus ids)
│   └── stream.rs       TCP or socket pair, and waking a blocked reader
├── backend/    How a served device reaches the OS
│   ├── usbip_win2/     Windows: loopback server + usbip-win2 IOCTLs (layout.rs, vhci.rs, owner.rs, usbip_exe.rs)
│   ├── vhci_hcd.rs     Linux: socket pair + /sys/devices/platform/vhci_hcd.0
│   ├── uinput.rs       Linux without root: a USB host in the process + uinput (xpad's mapping and force feedback)
│   └── export.rs       Server only
├── devices/    Built-in devices (one Cargo feature each)
│   └── xbox360.rs
└── dock.rs     Dock / Plugged: slots, bus ids, plug and unplug
```

Dependencies point downwards only: devices know `usb`; `usbip` knows `usb`; backends know `usbip`;
the dock knows backends. Nothing below `devices` knows any device.

## Threads and the hot path

- **Connection thread** (one per plugged device): reads commands, answers control and OUT
  transfers, records IN requests as pending. Its `BufReader` takes back-to-back commands in one
  system call.
- **Feeding thread** (yours): `Xbox360::set_state` updates the device, then `VirtualDevice::notify_in`
  completes a pending IN request right there: one lock (the link's), the device writing its report
  into a reused buffer, one `send`. No hand-off to another thread, no allocation.
- The link's lock covers the pending requests and the write half of the stream, so a reply is
  always written whole and an unlink can never race the completion of its victim. A
  `SeqCst` fence pair between "request now pending" and "is anything pending?" lets
  `notify_in` skip the lock entirely when no request waits, without losing a wake-up.
- Unplugging shuts the stream down. On Windows, where that does not wake a blocked `recv`, the
  reader's pending receive is also cancelled (`CancelIoEx` on its own socket handle).

## Linux without root (uinput)

vhci-hcd's `attach` file is root's. When it can't be used, `BackendKind::Auto` picks the uinput
backend: the device's link gets one end of a socket pair as usual, and a thread on the other end is
the host. It speaks USB/IP to the link like vhci-hcd (`SET_CONFIGURATION`, one interrupt IN request
kept pending) and does what the kernel's class driver would: for an Xbox 360 pad (interface
FF/5D/01), `xpad`'s evdev mapping (same name, ids, buttons, axes with Y inverted, fuzz and flat) on a
uinput device, and force feedback uploaded to that device (`FF_RUMBLE` effects, gain, timed and
repeated plays, combined like `ff-memless`) turned into the pad's rumble command on EP 0x01. The
device model and the link don't know the difference; devices without a driver in `uinput.rs` are
refused (`ErrorKind::Unsupported`). `plug` returns once the configuration was accepted.

## usbip-win2 compatibility

usbip-win2's IOCTL codes are stable but its request structures changed in 0.9.7.8, 0.9.8.0,
0.9.8.1 and again after 0.9.8.1, and the driver accepts a request only if its size field equals its
own `sizeof`. airhand-dock mirrors each release's header (`backend/usbip_win2/layout.rs`, checked
by `#[repr(C)]` tests) and discovers the installed layout without side effects:

1. `GET_IMPORTED_DEVICES` with each known row size; the one answered names the family.
2. Attach and stop requests try the family's layouts in order; a size the driver refuses
   (`ERROR_INVALID_USER_BUFFER`) moves to the next.

Attaching uses `PLUGIN_HARDWARE_ONCE` (one attempt, no background retries; plain `PLUGIN_HARDWARE`
before 0.9.7.5). If no layout matches (a future release), the driver's own `usbip.exe` is used.

When a USB/IP connection drops without a plug-out (a crash), usbip-win2 keeps re-attaching the same
location for hours. Every dock uses a random bus number, so such attempts never match a device of a
later dock; the server answers them "no such device" and cancels them by their exact location
(`STOP_ATTACH_ATTEMPTS`). Devices still plugged to a server in our port range that no longer
answers are plugged out when a dock opens.

## Adding a device

1. Write the descriptors (device + full configuration) and build a `DeviceInfo`.
2. Implement `UsbDevice`: `control` for class / vendor requests the device answers (standard
   requests are answered by the link), `poll_in` for IN endpoints (return `None` while there is
   nothing new), `on_out` for OUT endpoints, `on_link` for connection events. All hooks have
   defaults.
3. Wrap it in a handle type with a typed API (`set_state`-like methods that update the device and
   call `VirtualDevice::notify_in`), implement `Pluggable`, put it behind a Cargo feature.
4. Expose it in the C ABI and the sidecar (`plug <kind>`), and add an E2E check to `tests/vhci_e2e.rs`.

### Planned devices

| Device | What it needs |
|---|---|
| Keyboard, mouse (HID) | HID class requests (`GET_REPORT`, `SET_IDLE`, `SET_PROTOCOL`, `SET_REPORT` for keyboard LEDs) in `control`; the report descriptor returned for `GET_DESCRIPTOR(0x22)`; boot protocol. The link already serves the HID class descriptor from the configuration. Fits the current link as is |
| Camera (UVC) | Bulk streaming fits the current link; isochronous streaming (more compatible) needs isochronous transfers in the link |
| Microphone (UAC) | Isochronous transfers: per-packet descriptors in `RET_SUBMIT`, paced by the host's frame numbers. The wire format already parses packet counts; the link stalls isochronous URBs until a `poll_iso` / `on_iso_out` pair is added to `UsbDevice` (with defaults, so existing devices are unaffected) |
