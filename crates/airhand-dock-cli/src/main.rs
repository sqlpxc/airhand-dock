//! `airhand-dock`: backend status, demos, a camera pipe, and the sidecar mode (`serve`) through
//! which other programs drive virtual devices over stdin/stdout. See `docs/sidecar.md` for the
//! protocol.

mod args;
mod camera;
mod logger;
mod serve;

use std::process::ExitCode;
use std::time::{Duration, Instant};

use airhand_dock::{Buttons, Dock, GamepadState, Microphone, MicrophoneConfig, Xbox360};

use args::{Args, Command};

fn main() -> ExitCode {
    let args = match Args::parse(std::env::args().skip(1)) {
        Ok(args) => args,
        Err(message) => {
            eprintln!("airhand-dock: {message}\n\nRun `airhand-dock help` for usage.");
            return ExitCode::from(2);
        }
    };
    logger::init(args.verbose);
    let result = match args.command {
        Command::Help => {
            print!("{}", args::HELP);
            Ok(ExitCode::SUCCESS)
        }
        Command::Version => {
            println!("airhand-dock {}", airhand_dock::VERSION);
            Ok(ExitCode::SUCCESS)
        }
        Command::Status => Ok(status(&args)),
        Command::Camera => camera::run(&args, false).map(|()| ExitCode::SUCCESS),
        Command::Demo if args.demo_camera => camera::run(&args, true).map(|()| ExitCode::SUCCESS),
        Command::Demo if args.mic => demo_mic(&args).map(|()| ExitCode::SUCCESS),
        Command::Demo => demo(&args).map(|()| ExitCode::SUCCESS),
        Command::Serve => serve::run(&args).map(|()| ExitCode::SUCCESS),
    };
    result.unwrap_or_else(|e| {
        eprintln!("airhand-dock: {e}");
        ExitCode::FAILURE
    })
}

/// Prints the backend's status. An unusable backend is a result, not an error: the output says
/// why, and the exit code (1) says so to scripts.
fn status(args: &Args) -> ExitCode {
    let s = Dock::status(args.options.backend);
    if args.json {
        let field = |v: Option<&str>| v.map_or("null".to_owned(), json_string);
        println!(
            "{{\"version\":{},\"backend\":{},\"available\":{},\"driver\":{},\"problem\":{},\"reason\":{}}}",
            json_string(airhand_dock::VERSION),
            json_string(s.kind.as_str()),
            s.available,
            field(s.driver.as_deref()),
            field(s.problem.as_deref()),
            field(s.reason.map(|r| r.as_str())),
        );
    } else {
        println!("backend:   {}", s.kind);
        println!("available: {}", if s.available { "yes" } else { "no" });
        if let Some(driver) = &s.driver {
            println!("driver:    {driver}");
        }
        if let Some(problem) = &s.problem {
            println!("problem:   {problem}");
        }
        if let Some(reason) = s.reason {
            println!("reason:    {reason}");
        }
    }
    if s.available { ExitCode::SUCCESS } else { ExitCode::FAILURE }
}

pub(crate) fn json_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Plugs a pad and animates it: the left stick circles, A blinks, the right trigger ramps.
fn demo(args: &Args) -> Result<(), airhand_dock::Error> {
    let dock = Dock::with_options(args.options.clone())?;
    let pad = Xbox360::new();
    pad.on_output(|o| {
        println!("host output: rumble {}/{}, led {:#04x}, player {:?}", o.large_motor, o.small_motor, o.led, o.player())
    });
    let plugged = dock.plug(&pad)?;
    println!("plugged an Xbox 360 controller: {plugged:?}");
    if let Some(addr) = plugged.attached().address.filter(|_| dock.backend() == airhand_dock::BackendKind::Export) {
        println!("attach it with: usbip --tcp-port {} attach -r {} -b {}", addr.port(), addr.ip(), plugged.busid());
    }
    println!("animating for {} s...", args.seconds);

    let start = Instant::now();
    let end = start + Duration::from_secs(args.seconds);
    while Instant::now() < end {
        let t = start.elapsed().as_secs_f64();
        let a = t * std::f64::consts::TAU / 2.0;
        pad.set_state(&GamepadState {
            buttons: if (t as u64) % 2 == 0 { Buttons::A } else { Buttons::empty() },
            right_trigger: ((t * 128.0) as u64 % 256) as u8,
            left_x: (a.cos() * 32767.0) as i16,
            left_y: (a.sin() * 32767.0) as i16,
            ..Default::default()
        });
        std::thread::sleep(Duration::from_millis(4));
    }
    plugged.unplug();
    println!("unplugged");
    Ok(())
}

/// Plugs a microphone that plays a 440 Hz tone, beeping once a second, in real time.
fn demo_mic(args: &Args) -> Result<(), airhand_dock::Error> {
    let dock = Dock::with_options(args.options.clone())?;
    let mic = Microphone::with_config(MicrophoneConfig::default().product("airhand-dock Demo Microphone"))?;
    let plugged = dock.plug(&mic)?;
    println!("plugged a microphone: {plugged:?}");
    if let Some(addr) = plugged.attached().address.filter(|_| dock.backend() == airhand_dock::BackendKind::Export) {
        println!("attach it with: usbip --tcp-port {} attach -r {} -b {}", addr.port(), addr.ip(), plugged.busid());
    }
    println!("playing a tone for {} s: record from \"airhand-dock Demo Microphone\"...", args.seconds);

    let rate = mic.config().sample_rate as usize;
    // Keep 40 ms queued, topped up every 5 ms, as a program forwarding live audio would.
    let ahead = rate / 25;
    let mut chunk = vec![0i16; rate / 100];
    let mut written = 0usize;
    let mut streaming = false;
    let end = Instant::now() + Duration::from_secs(args.seconds);
    while Instant::now() < end {
        while mic.queued() < ahead {
            for (i, s) in chunk.iter_mut().enumerate() {
                let n = written + i;
                let on = n % rate < rate * 3 / 10;
                let v = (n as f64 * 440.0 * std::f64::consts::TAU / rate as f64).sin();
                *s = if on { (v * 12_000.0) as i16 } else { 0 };
            }
            written += mic.write(&chunk);
        }
        if mic.is_streaming() != streaming {
            streaming = !streaming;
            println!("{}", if streaming { "a program is recording" } else { "nobody is recording" });
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    plugged.unplug();
    println!("unplugged");
    Ok(())
}
