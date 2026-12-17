//! Command line parsing (hand-rolled: the binary stays small and dependency free).

use std::time::Duration;

use airhand_dock::{BackendKind, CameraConfig, DockOptions, VideoFormat};

pub(crate) const HELP: &str = "\
airhand-dock: virtual USB devices (controller, microphone, camera) over USB/IP

USAGE:
    airhand-dock <COMMAND> [OPTIONS]

COMMANDS:
    status     Check whether the backend can be used (exit code 1 if not)
    demo       Plug an Xbox 360 controller and animate it, to try it in a game or joy.cpl;
               --mic plays a tone; --camera shows moving color bars
    camera     Feed a USB camera from binary stdin (MJPEG or raw frames, see README)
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
        --camera              demo: a camera instead of a controller
        --format <FORMAT>     camera: mjpeg (default), nv12 or yuy2
        --size <WIDTHxHEIGHT> camera: frame dimensions (default 1280x720)
        --fps <N>             camera: frames per second (default 30)
        --name <NAME>         camera: USB product name (default Virtual Camera)
        --serial <SERIAL>     camera: persistent device identity (ASCII letters and digits)
        --json                status: print JSON
    -v, --verbose             Log to stderr (-vv: more)
";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Command {
    Status,
    Demo,
    Camera,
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
    pub demo_camera: bool,
    pub camera: CameraConfig,
    pub json: bool,
    pub verbose: u8,
}

/// Shared by `camera --size ...` and `serve`'s `plug camera size=...`.
pub(crate) fn camera_option(config: &mut CameraConfig, key: &str, value: &str) -> Result<(), String> {
    let bad = || format!("bad camera option {key}={value:?}");
    match key {
        "format" => {
            config.format = match value {
                "mjpeg" => VideoFormat::Mjpeg,
                "nv12" => VideoFormat::Nv12,
                "yuy2" => VideoFormat::Yuy2,
                _ => return Err(bad()),
            }
        }
        "size" => {
            let (w, h) = value.split_once('x').ok_or_else(bad)?;
            config.width = w.parse().map_err(|_| bad())?;
            config.height = h.parse().map_err(|_| bad())?;
        }
        "fps" => config.fps = value.parse().map_err(|_| bad())?,
        "name" => config.product = value.into(),
        "serial" => config.serial = Some(value.into()),
        _ => return Err(bad()),
    }
    Ok(())
}

impl Args {
    pub(crate) fn parse(mut it: impl Iterator<Item = String>) -> Result<Self, String> {
        let mut args = Self {
            command: Command::Help,
            options: DockOptions::default(),
            seconds: 30,
            mic: false,
            demo_camera: false,
            camera: CameraConfig::default(),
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
                "--camera" => args.demo_camera = true,
                "--format" | "--size" | "--fps" | "--name" | "--serial" => {
                    camera_option(&mut args.camera, &arg[2..], &value(&arg)?)?;
                }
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
                "camera" => command = Some(Command::Camera),
                "serve" => command = Some(Command::Serve),
                "version" => command = Some(Command::Version),
                "help" => command = Some(Command::Help),
                s => return Err(format!("unknown command {s:?}")),
            }
        }
        args.command = command.unwrap_or(Command::Help);
        if args.mic && args.demo_camera {
            return Err("choose either --mic or --camera".into());
        }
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
        assert!(parse("demo --camera").unwrap().demo_camera);
        assert!(parse("demo --mic --camera").is_err());
        let a = parse("camera --format nv12 --size 1920x1080 --fps 60 --name Screen").unwrap();
        assert_eq!(a.command, Command::Camera);
        assert_eq!(
            a.camera,
            CameraConfig::default().format(VideoFormat::Nv12).size(1920, 1080).fps(60).product("Screen")
        );
        assert!(parse("camera --size 1920").is_err());
        assert!(parse("camera --format h264").is_err());
        assert!(parse("demo --seconds").is_err());
        assert!(parse("frobnicate").is_err());
        assert!(parse("status -b nope").is_err());
        assert!(parse("status extra").is_err());
    }
}
