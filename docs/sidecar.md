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
  `err <kind> <message>`. The only exceptions are `set` and `pcm`, which never respond (they are
  the high-rate commands; their errors are reported as events).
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
| `hello` | `ok <protocol> <version> <backend>` | Protocol version (currently `2`; `1` had no microphone), library version, backend name |
| `status` | `ok <backend> <0\|1> [text]` | Whether the backend is usable; `text` is the problem, or the driver found |
| `plug x360 [serial]` | `ok <id> <busid> <port\|-> <address\|->` | Plugs an Xbox 360 controller. `id` names it in later requests. `port`: the OS host controller port; `address`: the USB/IP server (export backend: where to `usbip attach`) |
| `plug mic [rate=<hz>] [channels=<1\|2>] [buffer=<ms>] [serial=<s>] [name=<text>]` | same | Plugs a microphone (default 48000 Hz, mono, 200 ms of queue, no serial, "Virtual Microphone"). `name=` takes the rest of the line, spaces included |
| `set <id> <buttons> <lt> <rt> <lx> <ly> <rx> <ry>` | *(none)* | The pad's whole state: XInput button bits (`XINPUT_GAMEPAD_*`), triggers 0-255, sticks -32768..32767 (Y positive up) |
| `pcm <id> <hex>` | *(none)* | Queues samples into a microphone: 16-bit little-endian, interleaved, as hexadecimal bytes (`e803` is 1000), whole frames. A full queue drops the rest and reports an error event |
| `get <id>` | controller: `ok <large> <small> <led> <player> <connected>` | Rumble motors (0-255), LED animation, player number (1-4, 0 if none), whether a host is connected (0/1) |
| | microphone: `ok <queued> <capacity> <streaming> <muted> <volume> <connected>` | Frames queued and the most it holds, whether a program records (0/1), the host's mute (0/1) and volume (dB, -48 to 0, or `-inf`), whether a host is connected |
| `unplug <id>` | `ok` | Unplugs the device (no `event output` for it) |
| `quit` | `ok` | Unplugs everything and exits |

The dock is opened on the first `plug`, so `hello` and `status` work even when the backend is not
usable (for example to show "install usbip-win2" in a UI).

## Events

| Event | |
|---|---|
| `event output <id> <large> <small> <led> <player>` | The host changed rumble or the LED; all zero when the host let go of the pad |
| `event error <id> <kind> <message>` | A `set` or `pcm` failed (unknown id, bad numbers, full queue) |

## Example

```text
> hello
< ok 2 0.3.0 usbip-win2
> plug x360
< ok 1 1734-1 3 127.0.0.1:47240
< event output 1 0 0 6 1
> set 1 0x1000 0 0 0 0 0 0
> set 1 0 0 0 -32768 0 0 0
< event output 1 255 64 6 1
> get 1
< ok 255 64 6 1 1
> plug mic rate=16000 name=Remote Microphone
< ok 2 1734-2 4 127.0.0.1:47240
> pcm 2 00000c0418080c0c...
> get 2
< ok 312 3200 1 0 0 1
> quit
< ok
```

A microphone's queue empties in real time whether or not a program records, so keep it topped up
at the pace of your source (for example 20 ms of samples every 20 ms, a little ahead); `get` tells
how much is queued.

## Performance

A `set` line is parsed and handed to the device on the reading thread; the input report goes to
the host immediately. A `pcm` line is queued the same way (hexadecimal doubles the bytes: 192 KB/s
for 48 kHz mono). Events are written by a dedicated thread, so a parent that reads slowly never
delays a device. For the lowest latency and no process boundary, link the library instead.
