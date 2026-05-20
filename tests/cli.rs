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
    // -d picks one display; an explicit region (-r logical or -R
    // physical) already says which displays it spans. combining either
    // with -d is ambiguous and main.rs bails before any capture work
    let out = awrf()
        .args(["-d", "0", "-r", "0,0 100x100"])
        .output()
        .expect("spawn awrf");
    assert!(!out.status.success(), "expected non-zero exit");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("can't be combined"), "stderr: {stderr}");
}

#[test]
fn rejects_d_combined_with_explicit_physical() {
    // same contract for -R (physical-coord variant)
    let out = awrf()
        .args(["-d", "0", "-R", "0,0 100x100"])
        .output()
        .expect("spawn awrf");
    assert!(!out.status.success(), "expected non-zero exit");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("can't be combined"), "stderr: {stderr}");
}

#[test]
fn rejects_r_and_region_physical_combined() {
    // clap-level conflict: -r and -R describe the same rect in
    // different coordinate spaces, so picking both is meaningless
    let out = awrf()
        .args(["-r", "0,0 100x100", "-R", "0,0 100x100"])
        .output()
        .expect("spawn awrf");
    assert!(!out.status.success(), "expected non-zero exit");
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
        .args(["-r", "0,0 0x100"])
        .output()
        .expect("spawn awrf");
    assert!(!out.status.success(), "expected non-zero exit");
}
