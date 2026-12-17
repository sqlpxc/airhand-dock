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
│   ├── link.rs         One device's connection: answers URBs from a UsbDevice, paces isochronous ones
│   ├── server.rs       TCP server: device list, import (admission, busy, unknown bus ids)
│   └── stream.rs       TCP or socket pair, and waking a blocked reader
├── backend/    How a served device reaches the OS
│   ├── usbip_win2/     Windows: loopback server + usbip-win2 IOCTLs (layout.rs, vhci.rs, owner.rs, usbip_exe.rs)
│   ├── vhci_hcd.rs     Linux: socket pair + /sys/devices/platform/vhci_hcd.0
│   ├── uinput.rs       Linux without root: a USB host in the process + uinput (xpad's mapping and force feedback)
│   └── export.rs       Server only
├── devices/    Built-in devices (one Cargo feature each)
│   ├── camera/         USB Video Class 1.1 bulk camera
│   ├── hid.rs          Keyboard, consumer controls and mice
│   ├── xbox360.rs
│   └── microphone.rs   USB Audio Class 1.0 microphone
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
- **Pacing thread** (one per connection of a device with isochronous endpoints): completes
  isochronous requests when their frames have passed (see below). Devices without isochronous
  endpoints have no such thread. It lives exactly as long as the reader: a device hook that panics
  on either thread closes the connection (the host sees the device go away, not a stream that
  silently stops), and the device can be imported again.
- Unplugging shuts the stream down. On Windows, where that does not wake a blocked `recv`, the
  reader's pending receive is also cancelled (`CancelIoEx` on its own socket handle).

## Isochronous transfers

A real isochronous endpoint moves one packet per service interval, timed by the bus. A virtual
device has no bus, so the link keeps the clock:

- **Frame clock**: frames are numbered from the start of the connection, 1 ms at low and full speed,
  125 µs microframes at high and super speed.
- **Scheduling** (reader thread): a request of N packets goes on the frames right after the
  endpoint's previous request ("as soon as possible", as a host controller schedules it), or from the
  current frame when the endpoint was idle or the host fell behind. Frames the host skipped are lost,
  as on a real bus: the next packet carries a later frame number.
- **Completion** (pacing thread): when the request's last frame has passed, the device produces its
  IN packets (`UsbDevice::iso_in`, one call per packet with its frame number) or receives its OUT
  packets (`iso_out`), and the reply goes out: header, IN data packed without gaps, then the packet
  descriptors with the request's offsets (Linux `usbip_pad_iso` and usbip-win2's `fill_isoc_data`
  spread the data back out and check the offsets). Producing the packets only now gives the host
  the freshest data. The thread sleeps with a high-resolution timer until the earliest request is
  due; with several isochronous endpoints, where a request on another one can come due first, it
  looks at least every millisecond.
- **Unlink**: a scheduled request is removed under the same lock as completion, answered
  `-ECONNRESET`, and never completed. Its frames stay taken, as on a bus, so an endpoint's
  requests always come due in the order they were scheduled.
- **Refusals**: requests on endpoints that are not isochronous, or whose packets lie outside the
  transfer buffer or add up to more than it (overlapping packets would make an IN reply larger than
  the buffer), fail packet by packet (`-EPIPE`, every descriptor present), so the stream stays in
  sync. So do requests beyond 256 scheduled, or beyond 16 MiB of OUT data held, per connection.

usbip-win2 presents every device on a high-speed port and patches full-speed descriptors when
Windows reads them (isochronous `bInterval` + 3, from frames to microframes), so the period is
unchanged. `usbaudio.sys` then keeps several requests of ten 1 ms packets in flight; each completes
10 ms after the previous one.

**Start frames.** The `start_frame` of a reply becomes the URB's `StartFrame`, and class drivers
compare it with the bus time from `QueryBusTime`: `usbaudio.sys` takes the difference as the age of
captured audio and timestamps packets with it. usbip-win2's filter substitutes `QueryBusTime`:
up to 0.9.8.0 and after 0.9.8.1 with a counter starting near 0 (a start frame of 0, as usbipd-win
sends, works), in 0.9.8.1 with `KeQueryInterruptTime() / 10000` (usbip-win2 issue #200). So the
usbip-win2 backend's server reports, for the 0.9.8.1 request layout only, the interrupt time in
milliseconds when the request's first frame began (`QueryInterruptTime`, the same clock);
otherwise 0. The setting belongs to the server, not to a device, since it describes the driver
that connects to it. Measured on
0.9.8.1: with 0, WASAPI dates captured packets about the machine's uptime in the past (12 hours on
the test machine), which programs that keep audio and video in sync, or Sound Recorder, cannot use;
with the interrupt time, 10-21 ms, a real microphone's figure.

## Keyboard and mouse

`KeyboardMouse` is one report-only USB HID interface. Windows creates an input device for each
of its four top-level collections. Report 1 carries the eight modifiers and a bitmap of keyboard
usages 0x04–0xa3, 2 carries consumer keys, 3 carries five buttons, signed relative motion, wheel
and pan, and 4 is an absolute pointer. Only report 3 changes buttons, even during a drag.
Keyboard LEDs and wheel resolution multipliers are output and feature reports on endpoint zero.
Each wheel starts at one count per detent (fractions accumulate); the host can select 120.

One interrupt endpoint preserves ordering. The device doesn't accept input until the first read,
never sends an initial cursor position, and discards its state on reset or disconnect. Unlike a
pad, it queues changes between reads so a fast tap isn't lost. Only consecutive absolute moves
coalesce. At the 128-report limit, the queue is replaced with current key and button states so
an overloaded reader won't miss a release. This interface uses report protocol only, not boot
protocol; idle rate zero means the host waits for changes.

## The microphone

A USB Audio Class 1.0 microphone, the simplest kind every class driver binds (Windows
`usbaudio.sys`, Linux `snd-usb-audio`): full speed; an AudioControl interface with an input terminal
("microphone"), a feature unit with mute and volume (-48 to 0 dB in 1 dB steps; Windows uses it as
the endpoint's hardware volume), and a USB streaming output terminal; an AudioStreaming interface
whose alternate setting 1 streams 16-bit PCM at one rate on isochronous endpoint 0x81, synchronous
(each frame carries exactly its share of samples: the frame clock is the sample clock).

The program's samples wait in a queue that empties in real time: into packets while the host
streams, by the clock while it does not (alternate setting 0, or no packets for 100 ms: then from
the last packet on). So a recording that starts gets what was written just before, never a
backlog, and the latency is what the writer keeps queued. Mute and volume are applied as packets
are filled.

Windows notes (measured): the endpoint appears about a second after plugging; on the very first
plug of a new device identity Windows needs a few more seconds to finish setting the endpoint up, and
a recording opened at once may be garbled (later ones are clean). Windows positions a mono
microphone front center and gives a mono capture of it at -3 dB, as for any mono USB microphone.
A serial number keeps the identity (and the user's choice of default device) across plugs.

## Camera

A high-speed UVC 1.1 function groups VideoControl and VideoStreaming with an IAD. The VC graph is
camera terminal → processing unit (no image controls) → USB streaming terminal. The single VS
alternate setting has a bulk IN endpoint. PROBE always returns the one mode configured at plug
time; COMMIT selects it. `CLEAR_FEATURE(ENDPOINT_HALT)` stops the bulk stream. Reset, unconfigure
and disconnect also discard pixels. No custom class driver: Windows binds `usbvideo.sys`, Linux
`uvcvideo`.

Bulk avoids the bandwidth limit and per-microframe scheduling of isochronous endpoints on a
virtual bus. Each payload carries at most 64 KiB including a two-byte UVC header. FID toggles per
frame; EOF marks its last payload. A payload can span several USB reads: the header is emitted
only once, and a short payload ending exactly on a read boundary needs a zero-length terminator.

The producer and host share two buffers, not a FIFO. The current image stays intact while being
transferred; a write replaces only the next one. The host takes the newest at the frame boundary
or repeats the current image. While frames arrive, a half-frame timing window follows the source
around the nominal cadence so small phase differences don't cause alternating repeats and skips.
On a still image the clock runs periodically. A worker sleeps until both a read and an image are waiting,
then notifies the link when the next frame is due. The host drains the rest at bulk speed.
No socket writes on the producer thread, no pixel conversion, no periodic wakeups without a
reader. The last producer handle stops and joins the worker.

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
   requests are answered by the link), `poll_in` for interrupt and bulk IN endpoints (return `None`
   while there is nothing new), `on_out` for their OUT endpoints, `iso_in` / `iso_out` for
   isochronous endpoints (paced by the link), `on_link` for connection events. All hooks have
   defaults.
3. Wrap it in a handle type with a typed API (`set_state`-like methods that update the device and
   call `VirtualDevice::notify_in`), implement `Pluggable`, put it behind a Cargo feature.
4. Expose it in the C ABI and the sidecar (`plug <kind>`), and add an E2E check to `tests/vhci_e2e.rs`.

### Planned devices

| Device | What it needs |
|---|---|
| Speaker (UAC) | `iso_out` on the microphone's design, plus feedback (asynchronous) or adaptive pacing |
