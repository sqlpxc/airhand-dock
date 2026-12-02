//! `airhand-dock status`: what it prints and the exit code scripts rely on.

use std::process::{Command, Output};

fn status(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_airhand-dock")).arg("status").args(args).output().unwrap()
}

/// A backend this platform does not have, so it is reported as unavailable.
const MISSING: &str = if cfg!(windows) { "vhci-hcd" } else { "usbip-win2" };

#[test]
fn an_available_backend_exits_zero() {
    let out = status(&["--backend", "export"]);
    assert_eq!(out.status.code(), Some(0));
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(stdout.contains("backend:   export") && stdout.contains("available: yes"), "{stdout}");
    assert!(out.stderr.is_empty(), "{}", String::from_utf8_lossy(&out.stderr));
}

#[test]
fn an_unavailable_backend_explains_why_and_exits_one() {
    let out = status(&["--backend", MISSING]);
    assert_eq!(out.status.code(), Some(1));
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(stdout.contains("available: no") && stdout.contains("problem:"), "{stdout}");
    // The problem line says it all: no error message on top of it.
    assert!(out.stderr.is_empty(), "{}", String::from_utf8_lossy(&out.stderr));

    let out = status(&["--backend", MISSING, "--json"]);
    assert_eq!(out.status.code(), Some(1));
    let json = String::from_utf8(out.stdout).unwrap();
    assert!(json.trim_end().ends_with('}') && json.contains("\"available\":false"), "{json}");
    assert!(json.contains(&format!("\"backend\":\"{MISSING}\"")), "{json}");
    assert!(json.contains("\"reason\":\"unsupported\""), "{json}");
    assert!(out.stderr.is_empty(), "{}", String::from_utf8_lossy(&out.stderr));
}
