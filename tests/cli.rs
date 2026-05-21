//! integration tests for the yip binary's CLI surface. each test spawns the
//! built binary via `CARGO_BIN_EXE_yip` (cargo wires this env var up for
//! integration tests) and asserts exit code + stderr/stdout.
//!
//! only covers paths that fire before capture-backend init -- everything
//! beyond that needs a wayland compositor and is out of scope for CI.

use std::process::Command;

fn yip() -> Command {
    Command::new(env!("CARGO_BIN_EXE_yip"))
}

#[test]
fn rejects_d_combined_with_explicit_r() {
    // -d picks one display; an explicit region already says which
    // displays it spans. clap rejects the combination at parse time
    let out = yip()
        .args(["-d", "0", "-r", "0,0 100x100"])
        .output()
        .expect("spawn yip");
    assert!(!out.status.success(), "expected non-zero exit");
    assert!(!out.stderr.is_empty(), "expected stderr message");
}

#[test]
fn rejects_d_combined_with_explicit_physical() {
    // same contract for -R (physical-coord variant)
    let out = yip()
        .args(["-d", "0", "-R", "0,0 100x100"])
        .output()
        .expect("spawn yip");
    assert!(!out.status.success(), "expected non-zero exit");
    assert!(!out.stderr.is_empty(), "expected stderr message");
}

#[test]
fn rejects_d_combined_with_interactive() {
    // picker mode spans all displays; pairing with -d is ambiguous,
    // so clap rejects -i + -d outright
    let out = yip().args(["-d", "0", "-i"]).output().expect("spawn yip");
    assert!(!out.status.success(), "expected non-zero exit");
    assert!(!out.stderr.is_empty(), "expected stderr message");
}

#[test]
fn rejects_interactive_combined_with_explicit_r() {
    // -i means "let me pick a region"; -r means "here's the region".
    // pairing them is meaningless
    let out = yip()
        .args(["-i", "-r", "0,0 100x100"])
        .output()
        .expect("spawn yip");
    assert!(!out.status.success(), "expected non-zero exit");
    assert!(!out.stderr.is_empty(), "expected stderr message");
}

#[test]
fn rejects_logical_and_physical_picker_combined() {
    // -i and -I differ only in tooltip coord space; setting both is
    // meaningless
    let out = yip().args(["-i", "-I"]).output().expect("spawn yip");
    assert!(!out.status.success(), "expected non-zero exit");
    assert!(!out.stderr.is_empty(), "expected stderr message");
}

#[test]
fn rejects_display_picker_combined_with_region_picker() {
    // -D and -i are both pickers; user has to choose one
    let out = yip().args(["-D", "-i"]).output().expect("spawn yip");
    assert!(!out.status.success(), "expected non-zero exit");
    assert!(!out.stderr.is_empty(), "expected stderr message");
}

#[test]
fn rejects_display_picker_combined_with_d_flag() {
    // -D opens the picker in display mode; -d N picks display N
    // outright. combining is contradictory
    let out = yip().args(["-D", "-d", "0"]).output().expect("spawn yip");
    assert!(!out.status.success(), "expected non-zero exit");
    assert!(!out.stderr.is_empty(), "expected stderr message");
}

#[test]
fn rejects_display_picker_combined_with_explicit_region() {
    let out = yip()
        .args(["-D", "-r", "0,0 100x100"])
        .output()
        .expect("spawn yip");
    assert!(!out.status.success(), "expected non-zero exit");
    assert!(!out.stderr.is_empty(), "expected stderr message");
}

#[test]
fn list_displays_is_exclusive_with_other_args() {
    // --list-displays is exclusive: clap rejects combos at parse
    // time. the actual listing path needs a wayland compositor so we
    // can't run it end-to-end in CI, but the conflict check fires
    // before any backend init
    let out = yip()
        .args(["--list-displays", "-o", "foo.png"])
        .output()
        .expect("spawn yip");
    assert!(!out.status.success(), "expected non-zero exit");
    assert!(!out.stderr.is_empty(), "expected stderr message");
}

#[test]
fn d_accepts_name_form() {
    // `-d <name>` parses as a DisplaySelector::Name. the error we
    // hit here is the "no destination at TTY" guard, which fires
    // AFTER CLI parsing -- proves the name parsed cleanly through
    // clap's validation. (we can't test the actual lookup without a
    // wayland compositor)
    let out = yip().args(["-d", "DP-1"]).output().expect("spawn yip");
    let stderr = String::from_utf8_lossy(&out.stderr);
    // either the destination guard fires (TTY with no -o/-c) or the
    // wayland connect path errors before display lookup. either way,
    // we should NOT see a clap parse error
    assert!(
        !stderr.contains("invalid value"),
        "clap rejected the name form: {stderr}"
    );
}

#[test]
fn rejects_r_and_region_physical_combined() {
    // clap-level conflict: -r and -R describe the same rect in
    // different coordinate spaces, so picking both is meaningless
    let out = yip()
        .args(["-r", "0,0 100x100", "-R", "0,0 100x100"])
        .output()
        .expect("spawn yip");
    assert!(!out.status.success(), "expected non-zero exit");
}

#[test]
fn rejects_malformed_region_value() {
    let out = yip().args(["-r", "abc"]).output().expect("spawn yip");
    assert!(!out.status.success(), "expected non-zero exit");
    // clap surfaces FromStr parse errors on stderr; we don't assert exact
    // wording (it shifts with clap versions), only that something landed
    assert!(!out.stderr.is_empty(), "expected stderr message");
}

#[test]
fn rejects_zero_dimension_region() {
    // Region::from_str rejects w=0 or h=0 -- clap surfaces the error
    let out = yip()
        .args(["-r", "0,0 0x100"])
        .output()
        .expect("spawn yip");
    assert!(!out.status.success(), "expected non-zero exit");
}
