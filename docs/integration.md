# Integrating with Airhand

[← README](../README.md)

Airhand's desktop host already injects keyboard and mouse input. A virtual Xbox 360 controller lets
the controller side play games that want a gamepad: the phone's (or a real) gamepad input arrives
over the session and is fed into a pad plugged on the host.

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
airhand-dock = { git = "https://github.com/sqlpxc/airhand-dock", tag = "v0.1.0" }
```

It uses `windows-sys` 0.61 (as Airhand does), `log`, and `libc` on Linux; no async runtime.

## Lifecycle

```rust
use airhand_dock::{BackendKind, Dock, GamepadState, Plugged, Xbox360};

struct Gamepads {
    dock: Option<Dock>,           // opened once, on the first session that wants a gamepad
    pads: Vec<(Xbox360, Plugged)>, // one per controller of the session
}
```

1. **Capability**: `Dock::status(BackendKind::Auto)` says whether gamepads can work on this host
   without side effects. When `available` is false, `problem` explains why (usbip-win2 missing,
   root needed on Linux); report that to the controller (as a `Problem`-style enum, not text).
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

## Windows notes

- The host runs as SYSTEM in the console session (`airhand.exe --agent`); that works: usbip-win2's
  device can be opened by anyone, the loopback server needs no rights, and only the kernel's
  connection is admitted.
- usbip-win2 must be installed once (its installer restarts USB 3 hubs). Airhand's installer could
  offer it, the way the virtual display driver is offered.
- Each pad appears as "Xbox 360 Controller for Windows" (Windows' inbox `xusb22` driver); games see
  it through XInput, DirectInput, Windows.Gaming.Input, SDL and Steam Input.

## Linux notes

- `vhci-hcd` must be loaded, and attaching needs root (vhci-hcd's sysfs `attach` file is writable
  by root only). A host without root can still use the export backend and `sudo usbip attach`.
- The pad binds the kernel's `xpad` driver and appears as `/dev/input/event*` / `js*`.
