# Integrating with Airhand

[← README](../README.md)

Airhand's Windows host can use a virtual HID keyboard and mouse for remote input. A virtual Xbox 360 controller lets
the controller side play games that want a gamepad: the phone's (or a real) gamepad input arrives
over the session and is fed into a pad plugged on the host. A virtual microphone lets programs on
the host (meetings, voice typing) hear the person at the controller: the controller's microphone
arrives over the session as audio and is written into a microphone plugged on the host.

## Choosing a binding

| | Rust crate | C ABI | Sidecar |
|---|---|---|---|
| Use from | Airhand's Rust host (`client/src-tauri`) | C, C++, C#, Swift, Kotlin/JNI... | anything that can spawn a process |
| Latency | lowest (no boundary) | lowest | one pipe write per update |
| Updates | `git` dependency with a tag | download the release archive | download the release archive |

For Airhand the crate is the natural fit:

```toml
# client/src-tauri/Cargo.toml
[target.'cfg(any(windows, target_os = "linux"))'.dependencies]
airhand-dock = { git = "https://github.com/sqlpxc/airhand-dock", version = "0.5.0" }
```

It uses `windows-sys` 0.61 (as Airhand does), `log`, and `libc` on Linux; no async runtime.
For local development with sibling checkouts, use
`airhand-dock = { path = "../../../airhand-dock/crates/airhand-dock" }` from `client/src-tauri`.

## Lifecycle

```rust
use airhand_dock::{BackendKind, Dock, GamepadState, Plugged, Xbox360};

struct Gamepads {
    dock: Option<Dock>,           // opened once, on the first session that wants a gamepad
    pads: Vec<(Xbox360, Plugged)>, // one per controller of the session
}
```

1. **Capability**: `Dock::status(BackendKind::Auto)` says whether gamepads can work on this host
   without side effects. When `available` is false, `reason` says why as an `ErrorKind`
   (`BackendUnavailable`: usbip-win2 / vhci-hcd / uinput missing; `PermissionDenied`: no access
   on Linux) and `problem` in English; report the kind to the controller (an enum, not text).
2. **Session asks for a gamepad**: open the dock if needed and `dock.plug(&pad)`. Plugging blocks
   (typically tens of milliseconds, at most `DockOptions::attach_timeout`); run it off the session's
   network task, like other blocking host work.
3. **Input**: map each gamepad message onto a `GamepadState` and call `pad.set_state(&state)`.
   The report reaches the OS at once; unchanged states cost nothing. Use the session's input
   thread so ordering with other input is kept.
4. **Output**: `pad.on_output(...)` receives rumble (`large_motor`, `small_motor`) and the player
   number Windows assigned (`player()`, the XInput user index + 1). Forward rumble to the
   controller; it gets all zeros when the game or the OS lets go of the pad.
5. **End of session**: drop the `Plugged` handle (or call `unplug()`). This also happens if the
   session task panics, since it is a destructor.

## Keyboard and mouse (Rust, since v0.4.0)

- Plug one `KeyboardMouse` on the shared dock after the session handshake is confirmed. Plugging
  is blocking; start it on a worker and keep the original input path until `is_ready()` (the
  first interrupt read, not merely a successful import). Only the active console session should
  use a USB keyboard or mouse; a USB device is not scoped to the calling Windows session.
- Translate physical key codes into `HidKey::Keyboard` or `HidKey::Consumer` usages. Send button
  numbers 1–5, signed relative counts, normalized absolute coordinates (0–65535) and wheel deltas
  (120 per detent). Repeated downs need no new reports: Windows repeats held keys itself.
- Keep the tagged `SendInput` path for direct text input, multi-monitor absolute positioning and
  privacy mode, which filters out hardware input. Remember how each key went down so its release
  reaches the same device even if the preferred path changes.
- With multiple sessions, release a key only after its last holder lets go. On final disconnect
  call `release_all()`, give the reader a short `wait_idle()` and drop the plug.

## The microphone

1. **Device**: `Microphone::with_config(MicrophoneConfig::default().product("Airhand Microphone")
   .serial(...))`: the product name is what users pick in programs ("Microphone (Airhand
   Microphone)" on Windows), and a fixed serial makes Windows recognize it on every plug, so a
   program's choice and the default recording device stick. Use the same dock as the gamepads.
2. **When to plug**: plugging takes tens of milliseconds, and Windows publishes the recording
   device about a second later. Programs lose a recording device that is unplugged, so keep it
   plugged while the controller may still want it (for example from its first "microphone on"
   until its session ends) and write nothing in between: it is a muted microphone then.
   The first time a computer sees the microphone (a serial it has never seen), Windows sets the
   device up: its recording device appears after about a second, is disabled for about two
   seconds a moment later, then comes back for good, and programs that opened it in between lose
   it. A device instance known to PnP (`USB\VID_xxxx&PID_xxxx\<serial>`, present or not) skips
   this, so a program can tell the two cases apart and wait for the first one to settle (Airhand
   waits for the recording device to come back, at most about 6 s) before calling it ready.
3. **Audio**: decode the controller's audio to 48 kHz mono and keep a few tens of milliseconds
   queued (`queued()`, `write()` / `write_f32()`): the queue empties in real time whether or not a
   program records, so the latency stays what you keep queued, and a dry queue is silence. Write
   from a thread with its own timing, not from the network task.
4. **Capability**: the same `Dock::status` as the gamepads; Linux hosts are better served by a
   PipeWire source (no root needed), so the microphone matters for Windows.

## Video in either direction

The **receiving** machine plugs a `Camera`. This is the device layer, not a transport or capture
API; the application controls authorization, capture, networking and decoding.

| Source | Where to plug | What to submit |
|---|---|---|
| Remote desktop | Controller, e.g. `Airhand Screen` in OBS | Tap the decoded frame before window composition. Use `VideoFormat::Nv12` for packed decoder output. |
| Controller's webcam | Controlled host, e.g. `Airhand Camera` in a call | Pass through individual baseline JPEGs (`Mjpeg`), or decode the session's compressed video on the host and submit NV12. |

1. Get explicit permission before exposing video: a camera is visible to other programs on the
   receiving machine, not scoped to one session. Windows needs usbip-win2; Linux requires the
   `VhciHcd` backend, not `Uinput`. Use distinct, stable serials for different sources.
2. Plug off the network thread. Choose a fixed mode with `CameraConfig::default().size(w, h)
   .fps(fps).format(format)`. Width and height must be even, 16–4096; fps 1–120. The maximum
   frame size must fit in 16 MiB and its bitrate in 32 bits. If the source resizes, scale or
   letterbox upstream, or replug with a new mode. Never send H.264/HEVC packets as MJPEG.
3. In a video worker, `camera.swap_frame(&mut pixels)?` hands over a `Vec<u8>` and returns a
   reusable one (possibly empty); `camera.write(&bytes)?` copies borrowed input. With a GPU
   decoder, skip readback when `!camera.is_streaming()`; when capture starts, supply the latest
   frame even if the desktop hasn't changed. Remove row padding. NV12 is `w*h` Y bytes then
   `w*h/2` interleaved UV bytes. YUY2 is `2*w*h` bytes in Y0/U/Y1/V order. Both are BT.709.
   MJPEG is one complete baseline JPEG up to `max(65536, 2*w*h)` bytes. The dock checks the
   JPEG envelope and dimensions, not the entropy data; use trusted encoders.
4. Old waiting frames are replaced, not queued. A stationary screen repeats at the advertised
   rate. On permission revocation, disconnect or a source change, stop the writer, `clear()` and
   drop `Plugged`; `clear()` cannot remove a picture already shown by the receiving app.

## Windows notes

- The host runs as SYSTEM in the console session (`airhand.exe --agent`); that works: usbip-win2's
  device can be opened by anyone, the loopback server needs no rights, and only the kernel's
  connection is admitted.
- usbip-win2 must be installed once (its installer restarts USB 3 hubs). Airhand's installer could
  offer it, the way the virtual display driver is offered.
- Each pad appears as "Xbox 360 Controller for Windows" (Windows' inbox `xusb22` driver); games see
  it through XInput, DirectInput, Windows.Gaming.Input, SDL and Steam Input.
- The microphone binds Windows' inbox `usbaudio.sys`: no driver to install besides usbip-win2, no
  administrator rights, no exclusive mode and no sound settings to change. Its "Levels" (mute and
  volume) are the device's own controls, already applied to what programs record.

## Linux notes

- As root, pads are attached through `vhci-hcd` (it must be loaded) and bind the kernel's `xpad`
  driver.
- Airhand's Linux host runs as the desktop user, so `BackendKind::Auto` picks the uinput backend:
  the dock drives the pad itself and creates the same evdev device `xpad` would (name, ids, buttons,
  axes, rumble). It needs read/write access to `/dev/uinput`, which Steam's `steam-devices` rules
  grant to the user at the seat; otherwise a udev rule does (see the README).
- Either way the pad appears as `/dev/input/event*` / `js*`, and SDL, Steam and Proton treat it as an
  Xbox 360 controller.
