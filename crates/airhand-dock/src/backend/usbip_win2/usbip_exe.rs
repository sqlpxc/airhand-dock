//! Fallback for usbip-win2 releases whose IOCTL layout this build does not know: run the
//! `usbip.exe` that ships with the driver. Slower (a process per call) but independent of layouts.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use super::layout::Location;
use crate::error::{Error, ErrorKind, Result};

/// Overrides where `usbip.exe` is looked for.
pub(crate) const ENV_OVERRIDE: &str = "AIRHAND_DOCK_USBIP_EXE";

/// `usbip.exe`: the override, then the installer's default folder, then `PATH`.
pub(crate) fn find() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os(ENV_OVERRIDE) {
        return Some(PathBuf::from(p));
    }
    let installed = std::env::var_os("ProgramFiles")
        .map(|p| PathBuf::from(p).join("USBip").join("usbip.exe"))
        .filter(|p| p.is_file());
    installed.or_else(|| {
        std::env::split_paths(&std::env::var_os("PATH")?).map(|dir| dir.join("usbip.exe")).find(|p| p.is_file())
    })
}

/// Runs `usbip.exe` with `args`; returns (success, stdout + stderr).
fn run(exe: &Path, args: &[&str], timeout: Duration) -> Result<(bool, String)> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let mut child = Command::new(exe)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(|e| Error::io(format!("cannot run {}", exe.display()), e).with_kind(ErrorKind::BackendUnavailable))?;
    let deadline = Instant::now() + timeout;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(Error::new(ErrorKind::Timeout, "usbip.exe did not finish in time"));
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let mut output = String::new();
    if let Some(mut out) = child.stdout.take() {
        let _ = out.read_to_string(&mut output);
    }
    if let Some(mut err) = child.stderr.take() {
        let _ = err.read_to_string(&mut output);
    }
    Ok((status.success(), output))
}

/// `usbip.exe --tcp-port <service> attach -r <host> -b <busid> --once`; returns the hub port.
pub(crate) fn attach(exe: &Path, location: &Location, timeout: Duration) -> Result<i32> {
    let mut args =
        vec!["--tcp-port", &location.service, "attach", "-r", &location.host, "-b", &location.busid, "--once"];
    let (mut ok, mut output) = run(exe, &args, timeout)?;
    if !ok && output.contains("--once") {
        // A release without `--once`.
        args.pop();
        (ok, output) = run(exe, &args, timeout)?;
    }
    // "successfully attached to port 3", or just "3" with --terse: the last number printed.
    let port = output.rsplit(|c: char| !c.is_ascii_digit()).find(|s| !s.is_empty()).and_then(|s| s.parse::<i32>().ok());
    match port {
        Some(port) if ok && port > 0 => Ok(port),
        _ => Err(Error::new(ErrorKind::AttachFailed, format!("usbip.exe attach failed: {}", output.trim()))),
    }
}

/// `usbip.exe detach -p <port>`.
pub(crate) fn detach(exe: &Path, port: i32, timeout: Duration) -> Result<()> {
    let (ok, output) = run(exe, &["detach", "-p", &port.to_string()], timeout)?;
    if ok { Ok(()) } else { Err(Error::new(ErrorKind::Io, format!("usbip.exe detach failed: {}", output.trim()))) }
}
