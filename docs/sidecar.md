# Sidecar protocol

[← README](../README.md)

`airhand-dock serve` lets any program drive virtual devices by spawning a process and talking to
it over stdin/stdout. Options (`--backend`, `--listen`, `-v` ...) are those of the command line;
logs go to stderr.

```console
$ airhand-dock serve [--backend auto|usbip-win2|vhci-hcd|uinput|export] [--listen IP:PORT] [-v]
```

## Framing

- UTF-8 text, one message per line, `\n` terminated (`\r\n` is accepted). Fields are separated by
  spaces. Integers are decimal, or hexadecimal with a `0x` prefix.
- Every request line gets exactly **one response line**, in request order: `ok [fields...]` or
  `err <kind> <message>`. The only exception is `set`, which never responds (it is the high-rate
  command; its errors are reported as events).
- **Events** (`event ...`) can appear at any time between responses.
- Empty lines and lines starting with `#` are ignored.
- End of input (the parent closed stdin or exited) unplugs every device and ends the process with
  exit code 0. A device is never left behind by a crashed parent.

`<kind>` is one of `invalid-argument`, `backend-unavailable`, `driver-incompatible`,
`permission-denied`, `attach-failed`, `timeout`, `io`, `no-free-slot`, `closed`, `unsupported`.
The message is free text to the end of the line.

## Requests

| Request | Response | |
|---|---|---|
| `hello` | `ok <protocol> <version> <backend>` | Protocol version (currently `1`), library version, backend name |
| `status` | `ok <backend> <0\|1> [text]` | Whether the backend is usable; `text` is the problem, or the driver found |
| `plug x360 [serial]` | `ok <id> <busid> <port\|-> <address\|->` | Plugs an Xbox 360 controller. `id` names it in later requests. `port`: the OS host controller port; `address`: the USB/IP server (export backend: where to `usbip attach`) |
| `set <id> <buttons> <lt> <rt> <lx> <ly> <rx> <ry>` | *(none)* | The pad's whole state: XInput button bits (`XINPUT_GAMEPAD_*`), triggers 0-255, sticks -32768..32767 (Y positive up) |
| `get <id>` | `ok <large> <small> <led> <player> <connected>` | Rumble motors (0-255), LED animation, player number (1-4, 0 if none), whether a host is connected (0/1) |
| `unplug <id>` | `ok` | Unplugs the device (no `event output` for it) |
| `quit` | `ok` | Unplugs everything and exits |

The dock is opened on the first `plug`, so `hello` and `status` work even when the backend is not
usable (for example to show "install usbip-win2" in a UI).

## Events

| Event | |
|---|---|
| `event output <id> <large> <small> <led> <player>` | The host changed rumble or the LED; all zero when the host let go of the pad |
| `event error <id> <kind> <message>` | A `set` failed (unknown id, bad numbers) |

## Example

```text
> hello
< ok 1 0.1.0 usbip-win2
> plug x360
< ok 1 1734-1 3 127.0.0.1:47240
< event output 1 0 0 6 1
> set 1 0x1000 0 0 0 0 0 0
> set 1 0 0 0 -32768 0 0 0
< event output 1 255 64 6 1
> get 1
< ok 255 64 6 1 1
> quit
< ok
```

## Performance

A `set` line is parsed and handed to the device on the reading thread; the input report goes to
the host immediately. Events are written by a dedicated thread, so a parent that reads slowly never
delays a device. For the lowest latency and no process boundary, link the library instead.
