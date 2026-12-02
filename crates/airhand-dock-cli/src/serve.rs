//! Sidecar mode: a line protocol on stdin/stdout, so any program can drive virtual devices by
//! spawning `airhand-dock serve`. The full description is in `docs/sidecar.md`.
//!
//! Every request line gets exactly one response line (`ok ...` or `err <kind> <message>`), in
//! order, except `set`, which answers nothing (it is the high-rate command). Events (`event ...`)
//! may appear between responses at any time. End of input unplugs everything and exits.

use std::collections::BTreeMap;
use std::io::{self, BufRead, Write};
use std::sync::mpsc::{self, Sender};
use std::thread;

use airhand_dock::{Buttons, Dock, DockOptions, Error, ErrorKind, GamepadState, Plugged, Xbox360};

use crate::args::Args;

/// Version of the line protocol, reported by `hello`.
const PROTOCOL: u32 = 1;

struct Pad {
    pad: Xbox360,
    plugged: Plugged,
}

struct Sidecar {
    options: DockOptions,
    dock: Option<Dock>,
    pads: BTreeMap<u32, Pad>,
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
        Sidecar { options: args.options.clone(), dock: None, pads: BTreeMap::new(), next_id: 1, out: out.clone() };
    for line in io::stdin().lock().lines() {
        let Ok(line) = line else { break };
        let (reply, quit) = sidecar.handle(line.trim_end_matches('\r'));
        if let Some(reply) = reply {
            if out.send(reply).is_err() {
                break;
            }
        }
        if quit {
            break;
        }
    }
    // Unplug before the writer goes away, so a final `event output` (motors off) is not lost.
    sidecar.pads.clear();
    drop(sidecar);
    drop(out);
    let _ = writer.join();
    Ok(())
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

impl Sidecar {
    /// The dock, opened on first use so `hello` and `status` work even when the backend does not.
    fn dock(&mut self) -> Result<&Dock, Error> {
        if self.dock.is_none() {
            self.dock = Some(Dock::with_options(self.options.clone())?);
        }
        Ok(self.dock.as_ref().unwrap())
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
            "plug" => self.plug(&args),
            "set" => {
                if let Err(message) = self.set(&args) {
                    let id = args.first().copied().unwrap_or("-");
                    let _ = self.out.send(format!("event error {id} {} {message}", ErrorKind::InvalidArgument));
                }
                return (None, false);
            }
            "get" => match args[..] {
                [id] => match int::<u32>(id).and_then(|id| self.pads.get(&id)) {
                    Some(p) => {
                        let o = p.pad.output();
                        format!(
                            "ok {} {} {} {} {}",
                            o.large_motor,
                            o.small_motor,
                            o.led,
                            o.player().unwrap_or(0),
                            u8::from(p.plugged.is_connected())
                        )
                    }
                    None => invalid("no such device"),
                },
                _ => invalid("usage: get <id>"),
            },
            "unplug" => match args[..] {
                [id] => match int::<u32>(id).and_then(|id| self.pads.remove(&id)) {
                    Some(p) => {
                        // An intentional unplug reports no "motors off" event.
                        p.pad.clear_on_output();
                        drop(p);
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

    fn plug(&mut self, args: &[&str]) -> String {
        let (kind, serial) = match args {
            [kind] => (*kind, None),
            [kind, serial] => (*kind, Some(*serial)),
            _ => return invalid("usage: plug x360 [serial]"),
        };
        if kind != "x360" {
            return invalid(&format!("unknown device kind {kind:?}"));
        }
        let pad = match serial {
            Some(s) if s.len() > 126 || !s.bytes().all(|b| b.is_ascii_alphanumeric()) => {
                return invalid("serial must be 1-126 ASCII letters and digits");
            }
            Some(s) => Xbox360::with_serial(s),
            None => Xbox360::new(),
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
        let plugged = match self.dock().and_then(|dock| dock.plug(&pad)) {
            Ok(p) => p,
            Err(e) => {
                pad.clear_on_output();
                return err(&e);
            }
        };
        self.next_id += 1;
        let port = plugged.attached().port.map_or("-".to_owned(), |p| p.to_string());
        let address = plugged.attached().address.map_or("-".to_owned(), |a| a.to_string());
        let reply = format!("ok {id} {} {port} {address}", plugged.busid());
        self.pads.insert(id, Pad { pad, plugged });
        reply
    }

    fn set(&self, args: &[&str]) -> Result<(), &'static str> {
        const USAGE: &str = "usage: set <id> <buttons> <lt> <rt> <lx> <ly> <rx> <ry>";
        let [id, buttons, lt, rt, lx, ly, rx, ry] = args else { return Err(USAGE) };
        let pad = int::<u32>(id).and_then(|id| self.pads.get(&id)).ok_or("no such device")?;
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
        pad.pad.set_state(&state);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_integers() {
        assert_eq!(int::<u16>("0x1010"), Some(0x1010));
        assert_eq!(int::<u16>("4096"), Some(4096));
        assert_eq!(int::<i16>("-32768"), Some(-32768));
        assert_eq!(int::<i16>("32768"), None);
        assert_eq!(int::<u8>("x"), None);
    }

    #[test]
    fn answers_requests_in_order() {
        let (out, events) = mpsc::channel();
        let mut s = Sidecar {
            options: DockOptions::default()
                .backend(airhand_dock::BackendKind::Export)
                .listen("127.0.0.1:0".parse().unwrap()),
            dock: None,
            pads: BTreeMap::new(),
            next_id: 1,
            out,
        };
        let mut ask = |line: &str| s.handle(line).0;
        assert!(ask("hello").unwrap().starts_with(&format!("ok 1 {} export", airhand_dock::VERSION)));
        assert_eq!(ask("# a comment"), None);
        assert_eq!(ask(""), None);
        let plug = ask("plug x360").unwrap();
        assert!(plug.starts_with("ok 1 ") && plug.contains("127.0.0.1:"), "{plug}");
        assert_eq!(ask("set 1 0x1000 0 255 100 -100 0 0"), None);
        assert_eq!(ask("get 1").unwrap(), "ok 0 0 0 0 0");
        assert_eq!(ask("set 9 0 0 0 0 0 0 0"), None);
        assert!(events.try_recv().unwrap().starts_with("event error 9 invalid-argument no such device"));
        assert_eq!(ask("set 1 0 0 0 0 0 0 99999"), None);
        assert!(events.try_recv().unwrap().starts_with("event error 1 invalid-argument usage"));
        assert!(ask("plug mouse").unwrap().starts_with("err invalid-argument"));
        assert!(ask("plug x360 bad-serial!").unwrap().starts_with("err invalid-argument"));
        assert!(ask("get 2").unwrap().starts_with("err invalid-argument no such device"));
        assert_eq!(ask("unplug 1").unwrap(), "ok");
        assert!(ask("unplug 1").unwrap().starts_with("err"));
        assert!(ask("frobnicate").unwrap().starts_with("err invalid-argument"));
        assert_eq!(s.handle("quit"), (Some("ok".into()), true));
    }
}
