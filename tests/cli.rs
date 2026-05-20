//! integration tests for the awrf binary's CLI surface. each test spawns the
//! built binary via `CARGO_BIN_EXE_awrf` (cargo wires this env var up for
//! integration tests) and asserts exit code + stderr/stdout.
//!
//! only covers paths that fire before capture-backend init -- everything
//! beyond that needs a wayland compositor and is out of scope for CI.

use std::process::Command;

fn awrf() -> Command {
    Command::new(env!("CARGO_BIN_EXE_awrf"))
}

#[test]
fn rejects_d_combined_with_explicit_r() {
    // -d picks one display; explicit -r picks an arbitrary rect that
    // already says which displays it spans. combining them is ambiguous
    // and main.rs bails before any capture work
    let out = awrf()
        .args(["-d", "0", "-r", "0,0,100,100"])
        .output()
        .expect("spawn awrf");
    assert!(!out.status.success(), "expected non-zero exit");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("can't be combined"), "stderr: {stderr}");
}

#[test]
fn rejects_malformed_region_value() {
    let out = awrf().args(["-r", "abc"]).output().expect("spawn awrf");
    assert!(!out.status.success(), "expected non-zero exit");
    // clap surfaces FromStr parse errors on stderr; we don't assert exact
    // wording (it shifts with clap versions), only that something landed
    assert!(!out.stderr.is_empty(), "expected stderr message");
}

#[test]
fn rejects_zero_dimension_region() {
    // Region::from_str rejects w=0 or h=0 -- clap surfaces the error
    let out = awrf()
        .args(["-r", "0,0,0,100"])
        .output()
        .expect("spawn awrf");
    assert!(!out.status.success(), "expected non-zero exit");
}
