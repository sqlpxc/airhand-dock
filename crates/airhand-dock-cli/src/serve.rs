//! Sidecar mode: a line protocol on stdin/stdout, so any program can drive virtual devices by
//! spawning `airhand-dock serve`. The full description is in `docs/sidecar.md`.
//!
//! Every request line gets exactly one response line (`ok ...` or `err <kind> <message>`), in
//! order, except `set`, `pcm` and `frame`, which answer nothing (they are the high-rate commands). Events
//! (`event ...`) may appear between responses at any time. End of input unplugs everything and
//! exits.

use std::collections::BTreeMap;
use std::io::{self, BufRead, Write};
use std::sync::mpsc::{self, Sender};
use std::thread;
use std::time::Duration;

use airhand_dock::{
    Buttons, Camera, CameraConfig, Dock, DockOptions, Error, ErrorKind, GamepadState, Microphone, MicrophoneConfig,
    Plugged, Xbox360,
};

use crate::args::{Args, camera_option};

/// Version 2 added microphones. Version 3 adds cameras and length-delimited binary `frame` data.
const PROTOCOL: u32 = 3;

enum Kind {
    Pad(Xbox360),
    Mic(Microphone),
    Camera(Camera),
}

struct Device {
    kind: Kind,
    plugged: Plugged,
}

struct Sidecar {
    options: DockOptions,
    dock: Option<Dock>,
    devices: BTreeMap<u32, Device>,
    next_id: u32,
    out: Sender<String>,
}

pub(crate) fn run(args: &Args) -> Result<(), Error> {
    let (out, lines) = mpsc::channel::<String>();
    // One writer, so responses and events never interleave within a line and a slow reader never
    // blocks a device thread.
    let writer = thread::Builder::new()
        .name("ahd-stdout".into())
        .spawn(move || {
            let mut stdout = io::stdout().lock();
            for line in lines {
                if writeln!(stdout, "{line}").and_then(|()| stdout.flush()).is_err() {
                    break;
                }
            }
        })
        .map_err(Error::from)?;

    let mut sidecar =
        Sidecar { options: args.options.clone(), dock: None, devices: BTreeMap::new(), next_id: 1, out: out.clone() };
    let result = sidecar.read_requests(io::stdin().lock());
    // Unplug before the writer goes away, so a final `event output` (motors off) is not lost.
    sidecar.devices.clear();
    drop(sidecar);
    drop(out);
    let _ = writer.join();
    result.map_err(Error::from)
}

/// `e` as a response line: the message on one line.
fn err(e: &Error) -> String {
    format!("err {} {}", e.kind(), e.to_string().replace(['\r', '\n'], " "))
}

fn invalid(message: &str) -> String {
    format!("err {} {message}", ErrorKind::InvalidArgument)
}

/// An integer in decimal or `0x` hexadecimal.
fn int<T: TryFrom<i64>>(s: &str) -> Option<T> {
    let v = match s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        Some(hex) => i64::from_str_radix(hex, 16).ok()?,
        None => s.parse().ok()?,
    };
    T::try_from(v).ok()
}

/// 16-bit little-endian samples spelled as hexadecimal bytes (`e803` is 1000).
fn hex_samples(s: &str) -> Option<Vec<i16>> {
    let b = s.as_bytes();
    if b.len() % 4 != 0 {
        return None;
    }
    let digit = |c: u8| (c as char).to_digit(16).map(|d| d as u8);
    b.chunks_exact(4)
        .map(|c| {
            let lo = digit(c[0])? << 4 | digit(c[1])?;
            let hi = digit(c[2])? << 4 | digit(c[3])?;
            Some(i16::from_le_bytes([lo, hi]))
        })
        .collect()
}

/// The `key=value` options of `plug mic` and `plug camera`; `name=` takes the rest of the line.
fn options(line: &str, mut set: impl FnMut(&str, &str) -> Result<(), String>) -> Result<(), String> {
    let mut rest = line.trim_start();
    while !rest.is_empty() {
        if let Some(name) = rest.strip_prefix("name=") {
            return set("name", name.trim());
        }
        let (word, after) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
        rest = after.trim_start();
        let (key, value) = word.split_once('=').ok_or_else(|| format!("bad option {word:?}"))?;
        set(key, value)?;
    }
    Ok(())
}

fn mic_config(line: &str) -> Result<MicrophoneConfig, String> {
    let mut config = MicrophoneConfig::default();
    options(line, |key, value| {
        let bad = || format!("bad option {key}={value:?}");
        match key {
            "rate" => config.sample_rate = int(value).ok_or_else(bad)?,
            "channels" => config.channels = int(value).ok_or_else(bad)?,
            "buffer" => config.buffer = Duration::from_millis(int(value).ok_or_else(bad)?),
            "serial" => config.serial = Some(value.into()),
            "name" => config.product = value.into(),
            _ => return Err(bad()),
        }
        Ok(())
    })?;
    Ok(config)
}

impl Sidecar {
    fn read_requests(&mut self, mut input: impl BufRead) -> io::Result<()> {
        let mut line = String::new();
        let mut frame = Vec::new();
        loop {
            line.clear();
            if input.read_line(&mut line)? == 0 {
                return Ok(());
            }
            let line = line.trim_end_matches(['\r', '\n']);
            let mut words = line.split_ascii_whitespace();
            if words.next() == Some("frame") {
                // A lost boundary is fatal: never interpret pixel bytes as commands. With a
                // valid length consume the body even on a bad id or format, then resume.
                let bad = || io::Error::new(io::ErrorKind::InvalidData, "expected frame <id> <bytes>, up to 16 MiB");
                let id = words.next().ok_or_else(bad)?;
                let n = words.next().and_then(int::<usize>).ok_or_else(bad)?;
                if n > CameraConfig::MAX_FRAME_BYTES || words.next().is_some() {
                    return Err(bad());
                }
                frame.resize(n, 0);
                input.read_exact(&mut frame)?;
                let error = match self.device(id) {
                    Some(Device { kind: Kind::Camera(camera), .. }) => {
                        camera.swap_frame(&mut frame).err().map(|e| e.to_string())
                    }
                    _ => Some("no such camera".into()),
                };
                if let Some(message) = error {
                    let _ = self.out.send(format!("event error {id} {} {message}", ErrorKind::InvalidArgument));
                }
                continue;
            }
            let (reply, quit) = self.handle(line);
            if reply.is_some_and(|r| self.out.send(r).is_err()) || quit {
                return Ok(());
            }
        }
    }

    /// The dock, opened on first use so `hello` and `status` work even when the backend does not.
    fn dock(&mut self) -> Result<&Dock, Error> {
        if self.dock.is_none() {
            self.dock = Some(Dock::with_options(self.options.clone())?);
        }
        Ok(self.dock.as_ref().unwrap())
    }

    fn device(&self, id: &str) -> Option<&Device> {
        int::<u32>(id).and_then(|id| self.devices.get(&id))
    }

    /// Handles one request: (response, quit).
    fn handle(&mut self, line: &str) -> (Option<String>, bool) {
        let mut words = line.split_ascii_whitespace();
        let Some(command) = words.next() else { return (None, false) };
        let args: Vec<&str> = words.collect();
        let reply = match command {
            _ if command.starts_with('#') => return (None, false),
            "hello" => {
                let backend = self.dock.as_ref().map_or(self.options.backend.resolve(), Dock::backend);
                format!("ok {PROTOCOL} {} {backend}", airhand_dock::VERSION)
            }
            "status" => {
                let s = Dock::status(self.options.backend);
                let text = s.problem.or(s.driver).unwrap_or_default().replace(['\r', '\n'], " ");
                format!("ok {} {} {text}", s.kind, u8::from(s.available)).trim_end().to_owned()
            }
            "plug" => match args.first().copied() {
                Some("x360") => self.plug_pad(&args[1..]),
                Some(kind @ ("mic" | "camera")) => {
                    let rest = line.trim_start()["plug".len()..].trim_start();
                    let opts = &rest[kind.len()..];
                    if kind == "mic" {
                        self.plug_mic(opts)
                    } else {
                        let mut config = CameraConfig::default();
                        match options(opts, |key, value| camera_option(&mut config, key, value)) {
                            Ok(()) => Camera::with_config(config)
                                .and_then(|camera| self.plug(Kind::Camera(camera)))
                                .unwrap_or_else(|e| err(&e)),
                            Err(message) => invalid(&message),
                        }
                    }
                }
                Some(kind) => invalid(&format!("unknown device kind {kind:?}")),
                None => invalid("usage: plug x360 [serial] | plug mic [options] | plug camera [options]"),
            },
            "set" | "pcm" => {
                let result = if command == "set" { self.set(&args) } else { self.pcm(&args) };
                if let Err(message) = result {
                    let id = args.first().copied().unwrap_or("-");
                    let _ = self.out.send(format!("event error {id} {} {message}", ErrorKind::InvalidArgument));
                }
                return (None, false);
            }
            "get" => match args[..] {
                [id] => match self.device(id) {
                    Some(Device { kind: Kind::Pad(pad), plugged }) => {
                        let o = pad.output();
                        format!(
                            "ok {} {} {} {} {}",
                            o.large_motor,
                            o.small_motor,
                            o.led,
                            o.player().unwrap_or(0),
                            u8::from(plugged.is_connected())
                        )
                    }
                    Some(Device { kind: Kind::Mic(mic), plugged }) => {
                        let c = mic.controls();
                        let volume = if c.volume_db.is_finite() { format!("{}", c.volume_db) } else { "-inf".into() };
                        format!(
                            "ok {} {} {} {} {volume} {}",
                            mic.queued(),
                            mic.capacity(),
                            u8::from(mic.is_streaming()),
                            u8::from(c.muted),
                            u8::from(plugged.is_connected())
                        )
                    }
                    Some(Device { kind: Kind::Camera(camera), plugged }) => {
                        format!("ok {} {}", u8::from(camera.is_streaming()), u8::from(plugged.is_connected()))
                    }
                    None => invalid("no such device"),
                },
                _ => invalid("usage: get <id>"),
            },
            "unplug" => match args[..] {
                [id] => match int::<u32>(id).and_then(|id| self.devices.remove(&id)) {
                    Some(d) => {
                        // An intentional unplug reports no "motors off" event.
                        if let Kind::Pad(pad) = &d.kind {
                            pad.clear_on_output();
                        }
                        drop(d);
                        "ok".to_owned()
                    }
                    None => invalid("no such device"),
                },
                _ => invalid("usage: unplug <id>"),
            },
            "quit" => return (Some("ok".to_owned()), true),
            other => invalid(&format!("unknown command {other:?}")),
        };
        (Some(reply), false)
    }

    /// Plugs `kind` and answers `ok <id> <busid> <port> <address>`.
    fn plug(&mut self, kind: Kind) -> Result<String, Error> {
        let plugged = match &kind {
            Kind::Pad(pad) => self.dock()?.plug(pad)?,
            Kind::Mic(mic) => self.dock()?.plug(mic)?,
            Kind::Camera(camera) => self.dock()?.plug(camera)?,
        };
        let id = self.next_id;
        self.next_id += 1;
        let port = plugged.attached().port.map_or("-".to_owned(), |p| p.to_string());
        let address = plugged.attached().address.map_or("-".to_owned(), |a| a.to_string());
        let reply = format!("ok {id} {} {port} {address}", plugged.busid());
        self.devices.insert(id, Device { kind, plugged });
        Ok(reply)
    }

    fn plug_pad(&mut self, args: &[&str]) -> String {
        let pad = match args {
            [] => Xbox360::new(),
            [s] if s.len() > 126 || !s.bytes().all(|b| b.is_ascii_alphanumeric()) => {
                return invalid("serial must be 1-126 ASCII letters and digits");
            }
            [s] => Xbox360::with_serial(s),
            _ => return invalid("usage: plug x360 [serial]"),
        };
        let id = self.next_id;
        let out = self.out.clone();
        pad.on_output(move |o| {
            let _ = out.send(format!(
                "event output {id} {} {} {} {}",
                o.large_motor,
                o.small_motor,
                o.led,
                o.player().unwrap_or(0)
            ));
        });
        let callback = pad.clone();
        self.plug(Kind::Pad(pad)).unwrap_or_else(|e| {
            callback.clear_on_output();
            err(&e)
        })
    }

    fn plug_mic(&mut self, options: &str) -> String {
        let config = match mic_config(options) {
            Ok(c) => c,
            Err(message) => return invalid(&message),
        };
        match Microphone::with_config(config) {
            Ok(mic) => self.plug(Kind::Mic(mic)).unwrap_or_else(|e| err(&e)),
            Err(e) => err(&e),
        }
    }

    fn set(&self, args: &[&str]) -> Result<(), &'static str> {
        const USAGE: &str = "usage: set <id> <buttons> <lt> <rt> <lx> <ly> <rx> <ry>";
        let [id, buttons, lt, rt, lx, ly, rx, ry] = args else { return Err(USAGE) };
        let Some(Device { kind: Kind::Pad(pad), .. }) = self.device(id) else { return Err("no such controller") };
        let state = (|| {
            Some(GamepadState {
                buttons: Buttons(int(buttons)?),
                left_trigger: int(lt)?,
                right_trigger: int(rt)?,
                left_x: int(lx)?,
                left_y: int(ly)?,
                right_x: int(rx)?,
                right_y: int(ry)?,
            })
        })()
        .ok_or(USAGE)?;
        pad.set_state(&state);
        Ok(())
    }

    fn pcm(&self, args: &[&str]) -> Result<(), &'static str> {
        const USAGE: &str = "usage: pcm <id> <16-bit little-endian samples in hex>";
        let [id, hex] = args else { return Err(USAGE) };
        let Some(Device { kind: Kind::Mic(mic), .. }) = self.device(id) else { return Err("no such microphone") };
        let samples = hex_samples(hex).ok_or(USAGE)?;
        let channels = usize::from(mic.config().channels);
        if samples.len() % channels != 0 {
            return Err("samples must be whole frames");
        }
        if mic.write(&samples) < samples.len() / channels {
            return Err("the microphone's buffer is full: some samples were dropped");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_integers_samples_and_options() {
        assert_eq!(int::<u16>("0x1010"), Some(0x1010));
        assert_eq!(int::<u16>("4096"), Some(4096));
        assert_eq!(int::<i16>("-32768"), Some(-32768));
        assert_eq!(int::<i16>("32768"), None);
        assert_eq!(int::<u8>("x"), None);
        assert_eq!(hex_samples("e80318fc0080"), Some(vec![1000, -1000, i16::MIN]));
        assert_eq!(hex_samples(""), Some(vec![]));
        assert_eq!(hex_samples("e803f"), None);
        assert_eq!(hex_samples("zz00"), None);
        let c = mic_config(" rate=16000 channels=2 serial=AB1 name=My  Microphone ").unwrap();
        assert_eq!(
            (c.sample_rate, c.channels, c.serial.as_deref(), c.product.as_str()),
            (16_000, 2, Some("AB1"), "My  Microphone")
        );
        assert_eq!(mic_config("").unwrap(), MicrophoneConfig::default());
        assert!(mic_config("rate=x").is_err());
        assert!(mic_config("volume=3").is_err());
    }

    #[test]
    fn answers_requests_in_order() {
        let (out, events) = mpsc::channel();
        let mut s = Sidecar {
            options: DockOptions::default()
                .backend(airhand_dock::BackendKind::Export)
                .listen("127.0.0.1:0".parse().unwrap()),
            dock: None,
            devices: BTreeMap::new(),
            next_id: 1,
            out,
        };
        let mut ask = |line: &str| s.handle(line).0;
        assert!(ask("hello").unwrap().starts_with(&format!("ok 3 {} export", airhand_dock::VERSION)));
        assert_eq!(ask("# a comment"), None);
        assert_eq!(ask(""), None);
        let plug = ask("plug x360").unwrap();
        assert!(plug.starts_with("ok 1 ") && plug.contains("127.0.0.1:"), "{plug}");
        assert_eq!(ask("set 1 0x1000 0 255 100 -100 0 0"), None);
        assert_eq!(ask("get 1").unwrap(), "ok 0 0 0 0 0");
        assert_eq!(ask("set 9 0 0 0 0 0 0 0"), None);
        assert!(events.try_recv().unwrap().starts_with("event error 9 invalid-argument no such controller"));
        assert_eq!(ask("set 1 0 0 0 0 0 0 99999"), None);
        assert!(events.try_recv().unwrap().starts_with("event error 1 invalid-argument usage"));
        assert!(ask("plug mouse").unwrap().starts_with("err invalid-argument"));
        assert!(ask("plug x360 bad-serial!").unwrap().starts_with("err invalid-argument"));
        assert!(ask("get 2").unwrap().starts_with("err invalid-argument no such device"));

        // A microphone: samples in, state out.
        let plug = ask("plug mic rate=8000 name=Sidecar Mic").unwrap();
        assert!(plug.starts_with("ok 2 "), "{plug}");
        assert_eq!(ask("pcm 2 e80318fc"), None);
        assert!(events.try_recv().is_err(), "no event for a good pcm line");
        let get = ask("get 2").unwrap();
        assert!(get.starts_with("ok ") && get.ends_with(" 1600 0 0 0 0"), "{get}");
        assert_eq!(ask("pcm 1 0000"), None);
        assert!(events.try_recv().unwrap().starts_with("event error 1 invalid-argument no such microphone"));
        assert_eq!(ask("pcm 2 e8"), None);
        assert!(events.try_recv().unwrap().starts_with("event error 2 invalid-argument usage"));
        assert!(ask("plug mic channels=3").unwrap().starts_with("err invalid-argument microphone"));
        assert!(ask("plug mic bogus").unwrap().starts_with("err invalid-argument bad option"));

        assert_eq!(ask("unplug 1").unwrap(), "ok");
        assert!(ask("unplug 1").unwrap().starts_with("err"));
        assert_eq!(ask("unplug 2").unwrap(), "ok");
        assert!(ask("frobnicate").unwrap().starts_with("err invalid-argument"));
        assert_eq!(s.handle("quit"), (Some("ok".into()), true));
    }
}
