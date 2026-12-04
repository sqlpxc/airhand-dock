//! Command line parsing (hand-rolled: the binary stays small and dependency free).

use std::time::Duration;

use airhand_dock::{BackendKind, DockOptions};

pub(crate) const HELP: &str = "\
airhand-dock: virtual USB devices (an Xbox 360 controller, a microphone) over USB/IP

USAGE:
    airhand-dock <COMMAND> [OPTIONS]

COMMANDS:
    status     Check whether the backend can be used (exit code 1 if not)
    demo       Plug an Xbox 360 controller and animate it, to try it in a game or joy.cpl;
               with --mic, plug a microphone that plays a tone, to try it in a recorder
    serve      Sidecar mode: drive devices through stdin/stdout (see docs/sidecar.md)
    version    Print the version
    help       Print this help

OPTIONS:
    -b, --backend <NAME>      auto (default), usbip-win2, vhci-hcd, uinput or export
    -l, --listen <IP:PORT>    USB/IP server address (export: default 127.0.0.1:3240;
                              usbip-win2: a loopback port)
        --attach-timeout <MS> How long plugging one device may take (default 10000)
        --zero-copy           usbip-win2: zero-copy receive mode instead of low latency
        --allow-any-importer  usbip-win2: accept imports that do not come from the kernel
        --seconds <N>         demo: how long to run (default 30)
        --mic                 demo: a microphone instead of a controller
        --json                status: print JSON
    -v, --verbose             Log to stderr (-vv: more)
";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Command {
    Status,
    Demo,
    Serve,
    Version,
    Help,
}

#[derive(Debug)]
pub(crate) struct Args {
    pub command: Command,
    pub options: DockOptions,
    pub seconds: u64,
    pub mic: bool,
    pub json: bool,
    pub verbose: u8,
}

impl Args {
    pub(crate) fn parse(mut it: impl Iterator<Item = String>) -> Result<Self, String> {
        let mut args = Self {
            command: Command::Help,
            options: DockOptions::default(),
            seconds: 30,
            mic: false,
            json: false,
            verbose: 0,
        };
        let mut command = None;
        while let Some(arg) = it.next() {
            let mut value = |name: &str| it.next().ok_or_else(|| format!("{name} needs a value"));
            match arg.as_str() {
                "-b" | "--backend" => {
                    let v = value(&arg)?;
                    args.options.backend = v.parse().map_err(|e: airhand_dock::Error| e.to_string())?;
                }
                "-l" | "--listen" => {
                    let v = value(&arg)?;
                    args.options.listen = Some(v.parse().map_err(|_| format!("{v:?} is not an IP:PORT address"))?);
                }
                "--attach-timeout" => {
                    let v = value(&arg)?;
                    let ms: u64 = v.parse().map_err(|_| format!("{v:?} is not a number of milliseconds"))?;
                    args.options.attach_timeout = Duration::from_millis(ms);
                }
                "--seconds" => {
                    let v = value(&arg)?;
                    args.seconds = v.parse().map_err(|_| format!("{v:?} is not a number of seconds"))?;
                }
                "--mic" => args.mic = true,
                "--zero-copy" => args.options.low_latency = false,
                "--allow-any-importer" => args.options.restrict_importers = false,
                "--json" => args.json = true,
                "-v" | "--verbose" => args.verbose += 1,
                "-vv" => args.verbose += 2,
                "-h" | "--help" => command = Some(Command::Help),
                "-V" | "--version" => command = Some(Command::Version),
                s if s.starts_with('-') => return Err(format!("unknown option {s}")),
                s if command.is_some() => return Err(format!("unexpected argument {s:?}")),
                "status" => command = Some(Command::Status),
                "demo" => command = Some(Command::Demo),
                "serve" => command = Some(Command::Serve),
                "version" => command = Some(Command::Version),
                "help" => command = Some(Command::Help),
                s => return Err(format!("unknown command {s:?}")),
            }
        }
        args.command = command.unwrap_or(Command::Help);
        if args.options.backend == BackendKind::Export && args.options.listen.is_none() {
            // The export backend's default address; spelled out so `status` and `demo` agree.
            args.options.listen = Some("127.0.0.1:3240".parse().unwrap());
        }
        Ok(args)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(s: &str) -> Result<Args, String> {
        Args::parse(s.split_whitespace().map(str::to_owned))
    }

    #[test]
    fn parses_commands_and_options() {
        let a = parse("serve -b export -l 0.0.0.0:3240 --zero-copy -vv").unwrap();
        assert_eq!(a.command, Command::Serve);
        assert_eq!(a.options.backend, BackendKind::Export);
        assert_eq!(a.options.listen.unwrap().to_string(), "0.0.0.0:3240");
        assert!(!a.options.low_latency);
        assert_eq!(a.verbose, 2);
        assert_eq!(parse("").unwrap().command, Command::Help);
        assert_eq!(parse("demo --seconds 5").unwrap().seconds, 5);
        assert!(parse("demo --mic").unwrap().mic);
        assert!(parse("demo --seconds").is_err());
        assert!(parse("frobnicate").is_err());
        assert!(parse("status -b nope").is_err());
        assert!(parse("status extra").is_err());
    }
}
