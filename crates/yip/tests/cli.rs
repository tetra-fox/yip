//! integration tests for the yip binary's CLI surface
//!
//! each test spawns `CARGO_BIN_EXE_yip` and asserts the exit code and
//! output
//!
//! every capture case here fails in argument parsing or the output path
//! checks, so none reaches the daemon or the capture backend. a case that
//! gets further would capture the screen of whoever runs it, since
//! `Command::output` pipes stdout and that counts as a destination. the
//! daemon cases only probe, with `daemon status`, or talk to a fake daemon
//! that never captures. parse successes are asserted in main.rs with
//! `TopCli::try_parse_from`

use std::process::Command;

fn yip() -> Command {
  Command::new(env!("CARGO_BIN_EXE_yip"))
}

#[test]
fn rejects_d_combined_with_explicit_r() {
  // -d picks one display. an explicit region already says which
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
  // picker mode spans all displays. pairing with -d is ambiguous,
  // so clap rejects -i + -d outright
  let out = yip().args(["-d", "0", "-i"]).output().expect("spawn yip");
  assert!(!out.status.success(), "expected non-zero exit");
  assert!(!out.stderr.is_empty(), "expected stderr message");
}

#[test]
fn rejects_interactive_combined_with_explicit_r() {
  // -i means "let me pick a region". -r means "here's the region".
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
  // -i and -I differ only in tooltip coord space. setting both is
  // meaningless
  let out = yip().args(["-i", "-I"]).output().expect("spawn yip");
  assert!(!out.status.success(), "expected non-zero exit");
  assert!(!out.stderr.is_empty(), "expected stderr message");
}

#[test]
fn rejects_display_picker_combined_with_region_picker() {
  // -D and -i are both pickers. user has to choose one
  let out = yip().args(["-D", "-i"]).output().expect("spawn yip");
  assert!(!out.status.success(), "expected non-zero exit");
  assert!(!out.stderr.is_empty(), "expected stderr message");
}

#[test]
fn rejects_display_picker_combined_with_d_flag() {
  // -D opens the picker in display mode. -d N picks display N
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
fn errors_print_the_cause_chain_on_one_line() {
  // the daemon formats its errors the same way, so a failure reads the
  // same whether or not a daemon served the request
  let out = yip()
    .args(["-o", "snap-%!.png"])
    .output()
    .expect("spawn yip");
  assert!(!out.status.success(), "expected non-zero exit");
  let stderr = String::from_utf8_lossy(&out.stderr);
  assert!(
    stderr.starts_with("yip: expanding strftime") && stderr.contains("unrecognized specifier"),
    "got: {stderr}"
  );
  assert_eq!(stderr.lines().count(), 1, "got: {stderr}");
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
  // clap surfaces FromStr parse errors on stderr. we don't assert exact
  // wording (it shifts with clap versions), only that something landed
  assert!(!out.stderr.is_empty(), "expected stderr message");
}

#[test]
fn rejects_zero_dimension_region() {
  // Region::from_str rejects w=0 or h=0, and clap surfaces the error
  let out = yip().args(["-r", "0,0 0x100"]).output().expect("spawn yip");
  assert!(!out.status.success(), "expected non-zero exit");
}

#[test]
fn rejects_an_output_extension_other_than_png() {
  let out = yip().args(["-o", "shot.jpg"]).output().expect("spawn yip");
  assert!(!out.status.success(), "expected non-zero exit");
  let stderr = String::from_utf8_lossy(&out.stderr);
  assert!(
    stderr.starts_with("yip: \"shot.jpg\": output is always PNG"),
    "got: {stderr}"
  );
  assert_eq!(stderr.lines().count(), 1, "got: {stderr}");
}

#[test]
fn reports_an_invalid_rust_log_directive() {
  // a mistyped level would otherwise leave logging at the default with no
  // sign the filter was rejected
  let out = yip()
    .args(["-o", "shot.jpg"])
    .env("RUST_LOG", "yip=dbug")
    .output()
    .expect("spawn yip");
  let stderr = String::from_utf8_lossy(&out.stderr);
  assert!(stderr.contains("ignoring `yip=dbug`"), "got: {stderr}");
}

#[cfg(any(unix, windows))]
#[test]
fn daemon_actions_honor_rust_log() {
  // the daemon subcommands set up logging too, so `RUST_LOG` debugs a
  // status probe or a windows autostart the same way it does a capture
  let out = yip()
    .args(["daemon", "status"])
    .env("RUST_LOG", "yip=dbug")
    .output()
    .expect("spawn yip");
  let stderr = String::from_utf8_lossy(&out.stderr);
  assert!(stderr.contains("ignoring `yip=dbug`"), "got: {stderr}");
}

#[cfg(unix)]
#[test]
fn names_the_step_when_the_daemon_hangs_up() {
  use std::io::Read;
  use std::os::unix::net::UnixListener;

  // a daemon that dies mid-request leaves only an EOF. the error has to
  // say it came from the daemon
  let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("daemon-hangs-up");
  // a socket left by an aborted run would fail the bind. none is fine too
  let _ = std::fs::remove_dir_all(&dir);
  std::fs::create_dir_all(&dir).expect("create the runtime dir");
  let listener = UnixListener::bind(dir.join("yip.sock")).expect("bind the fake daemon");
  let daemon = std::thread::spawn(move || {
    let (mut stream, _) = listener.accept().expect("accept the client");
    // read the whole frame so the client's write lands before the close
    let mut len = [0u8; 4];
    stream.read_exact(&mut len).expect("read the frame length");
    let mut body = vec![0u8; u32::from_le_bytes(len) as usize];
    stream.read_exact(&mut body).expect("read the frame body");
  });

  let out = yip()
    .args(["daemon", "stop"])
    .env("XDG_RUNTIME_DIR", &dir)
    .output()
    .expect("spawn yip");
  // checked before the join, which blocks forever in accept if the client
  // never found the fake daemon
  assert!(!out.status.success(), "expected non-zero exit");
  let stderr = String::from_utf8_lossy(&out.stderr);
  assert!(
    stderr.starts_with("yip: reading the daemon's response: "),
    "got: {stderr}"
  );
  daemon.join().expect("fake daemon thread");
  std::fs::remove_dir_all(&dir).expect("remove the runtime dir");
}

#[cfg(unix)]
#[test]
fn stop_fails_when_the_daemon_refuses() {
  use std::io::{Read, Write};
  use std::os::unix::net::UnixListener;

  // a daemon built before the layout header can't decode the stop, so it refuses and keeps
  // running. stop then fails with the daemon's message
  let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("daemon-refuses-stop");
  // a socket left by an aborted run would fail the bind. none is fine too
  let _ = std::fs::remove_dir_all(&dir);
  std::fs::create_dir_all(&dir).expect("create the runtime dir");
  let listener = UnixListener::bind(dir.join("yip.sock")).expect("bind the fake daemon");
  const REFUSAL: &str = "yip: read request: decode: unknown variant\n";
  let daemon = std::thread::spawn(move || {
    let (mut stream, _) = listener.accept().expect("accept the client");
    let mut len = [0u8; 4];
    stream.read_exact(&mut len).expect("read the frame length");
    let mut body = vec![0u8; u32::from_le_bytes(len) as usize];
    stream.read_exact(&mut body).expect("read the frame body");
    // exit code, stderr, then an empty stdout, as write_response lays it out
    let mut reply = 1i32.to_le_bytes().to_vec();
    reply.extend_from_slice(
      &u32::try_from(REFUSAL.len())
        .expect("refusal fits a u32 length")
        .to_le_bytes(),
    );
    reply.extend_from_slice(REFUSAL.as_bytes());
    reply.extend_from_slice(&0u32.to_le_bytes());
    stream.write_all(&reply).expect("send the refusal");
  });

  let out = yip()
    .args(["daemon", "stop"])
    .env("XDG_RUNTIME_DIR", &dir)
    .output()
    .expect("spawn yip");
  // checked before the join, which blocks forever in accept if the client
  // never found the fake daemon
  assert!(!out.status.success(), "expected non-zero exit");
  assert_eq!(String::from_utf8_lossy(&out.stderr), REFUSAL);
  daemon.join().expect("fake daemon thread");
  std::fs::remove_dir_all(&dir).expect("remove the runtime dir");
}
