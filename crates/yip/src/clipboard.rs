//! system clipboard handoff, one entry point per platform behavior
//!
//! on linux, wayland selections die with their owner, so [`copy`] spawns
//! a detached `yip clipboard-serve` helper that owns the clipboard until
//! the next copy replaces it, the same lifecycle as wl-copy's forked
//! server. elsewhere the OS stores clipboard contents and arboard's plain
//! set suffices

use anyhow::Result;
#[cfg(target_os = "linux")]
use anyhow::{Context, anyhow};

use yip_capture::Picture;

/// hands `picture` to the system clipboard
///
/// on linux this returns once the serve helper has encoded the image and
/// is about to take the selection. the request goes out on the helper's
/// next dispatch, the same short gap `wl-copy`'s fork leaves
pub(crate) fn copy(picture: &Picture) -> Result<()> {
  #[cfg(target_os = "linux")]
  {
    spawn_server(picture)
  }
  #[cfg(not(target_os = "linux"))]
  {
    use anyhow::Context;
    let mut clipboard = arboard::Clipboard::new().context("initializing the clipboard")?;
    clipboard
      .set_image(arboard::ImageData {
        width: picture.width as usize,
        height: picture.height as usize,
        bytes: picture.rgba.as_slice().into(),
      })
      .context("setting the clipboard image")?;
    tracing::debug!(
      width = picture.width,
      height = picture.height,
      "clipboard image set"
    );
    Ok(())
  }
}

/// writes the clipboard-serve stdin payload for `picture`
///
/// the payload is width and height as LE u32, then width*height*4 rgba
/// bytes. private to the parent/helper pair. both ends are always the
/// same binary
#[cfg(target_os = "linux")]
fn write_payload<W: std::io::Write>(writer: &mut W, picture: &Picture) -> Result<()> {
  writer.write_all(&picture.width.to_le_bytes())?;
  writer.write_all(&picture.height.to_le_bytes())?;
  writer.write_all(&picture.rgba)?;
  writer.flush()?;
  Ok(())
}

#[cfg(target_os = "linux")]
fn read_payload<R: std::io::Read>(reader: &mut R) -> Result<Picture> {
  let mut header = [0u8; 4];
  reader.read_exact(&mut header)?;
  let width = u32::from_le_bytes(header);
  reader.read_exact(&mut header)?;
  let height = u32::from_le_bytes(header);
  let len = (width as usize)
    .checked_mul(height as usize)
    .and_then(|px| px.checked_mul(4))
    .ok_or_else(|| anyhow!("clipboard payload dimensions overflow: {width}x{height}"))?;
  let mut rgba = vec![0u8; len];
  reader.read_exact(&mut rgba)?;
  Ok(Picture {
    rgba,
    width,
    height,
  })
}

/// spawns the clipboard-serve helper and waits until it serves
#[cfg(target_os = "linux")]
fn spawn_server(picture: &Picture) -> Result<()> {
  use std::process::{Command, Stdio};
  // /proc/self/exe execs this process's own image even after a rebuild or
  // reinstall replaced the file at its path, which a long-lived daemon
  // outlives. current_exe would name the new file, or a deleted one
  let child = Command::new("/proc/self/exe")
    .arg("clipboard-serve")
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    // the helper outlives this process. there is nowhere for its
    // diagnostics to go once the launching terminal is gone
    .stderr(Stdio::null())
    .spawn()
    .context("spawning clipboard-serve helper")?;
  tracing::debug!(
    pid = child.id(),
    width = picture.width,
    height = picture.height,
    "clipboard-serve helper spawned",
  );
  hand_off(child, picture)
}

/// pipes `picture` to the helper and waits until it serves
///
/// returns once the helper's readiness byte says the image is encoded and
/// the selection request is queued. reporting success any earlier would
/// lie: the helper PNG-encodes before it can take the selection, and for
/// big captures that gap is long enough for the user to paste stale content
#[cfg(target_os = "linux")]
fn hand_off(mut child: std::process::Child, picture: &Picture) -> Result<()> {
  if let Err(e) = handshake(&mut child, picture) {
    // reaped here, since the daemon lives on and keeps every unreaped helper
    // as a zombie. wait closes stdin first, so a helper still reading its
    // payload exits
    if let Err(wait) = child.wait() {
      tracing::debug!("reaping the failed clipboard-serve helper: {wait}");
    }
    return Err(e);
  }
  tracing::debug!("clipboard-serve helper took the clipboard");
  // reap from a parked thread. the one-shot exits before the helper and
  // init adopts it, but the daemon lives on, and an unreaped helper
  // would sit as a zombie in its process table after every copy
  std::thread::spawn(move || {
    // exit status intentionally unobserved: once the helper serves the
    // clipboard there is no channel left to report its failures on
    let _ = child.wait();
  });
  Ok(())
}

/// writes the payload and reads the helper's tag
#[cfg(target_os = "linux")]
fn handshake(child: &mut std::process::Child, picture: &Picture) -> Result<()> {
  let mut stdin = child.stdin.take().expect("stdin was piped");
  write_payload(&mut stdin, picture).context("handing image to clipboard-serve")?;
  drop(stdin);
  // anything but the serving tag means the helper failed before taking the
  // selection (no data-control protocol, encode failure). surface that
  // instead of printing a summary that claims the copy happened
  let stdout = child.stdout.as_mut().expect("stdout was piped");
  let mut tag = [0u8; 1];
  std::io::Read::read_exact(stdout, &mut tag)
    .context("clipboard-serve helper exited before taking the clipboard")?;
  if tag != SERVING {
    // the helper exits after its reason, so the read ends
    let mut reason = String::new();
    std::io::Read::read_to_string(stdout, &mut reason)
      .context("reading why clipboard-serve failed")?;
    anyhow::bail!("{reason}");
  }
  Ok(())
}

/// the helper's first stdout byte once it serves the selection
///
/// [`FAILED`] followed by the error chain says why it won't. its stderr goes
/// nowhere, so stdout is the only way back to the launching process
#[cfg(target_os = "linux")]
const SERVING: [u8; 1] = *b"+";
#[cfg(target_os = "linux")]
const FAILED: [u8; 1] = *b"-";

/// runs the hidden `yip clipboard-serve` subcommand
///
/// reads the payload from stdin, PNG-encodes it, takes the clipboard
/// selection, signals readiness on stdout, then serves paste requests
/// until another process replaces the selection. same shape as wl-copy's
/// default forked mode
#[cfg(target_os = "linux")]
pub(crate) fn serve() -> Result<()> {
  use std::io::Write;

  // detach from the launching session so signals aimed at that
  // terminal's jobs can't kill the clipboard later
  // SAFETY: setsid takes no arguments and touches no memory. a freshly
  // spawned child is never a process-group leader, so it can't fail
  unsafe { libc::setsid() };
  let mut stdout = std::io::stdout();
  let prepared = match prepare_serve() {
    Ok(prepared) => prepared,
    Err(e) => {
      stdout.write_all(&FAILED)?;
      write!(stdout, "{e:#}")?;
      stdout.flush()?;
      return Err(e);
    }
  };
  // the selection request is queued and serve()'s first dispatch sends
  // it. signaling before that leaves the same short gap wl-copy's fork
  // does, after the encode is already done
  stdout.write_all(&SERVING)?;
  stdout.flush()?;
  prepared.serve().context("serving the clipboard")?;
  Ok(())
}

/// reads and encodes the payload, and readies the selection
#[cfg(target_os = "linux")]
fn prepare_serve() -> Result<wl_clipboard_rs::copy::PreparedCopy> {
  use wl_clipboard_rs::copy::{MimeType, Options, Source};

  let picture = read_payload(&mut std::io::stdin().lock())?;
  // encode here rather than letting a clipboard crate do it: the parent
  // blocks on the readiness byte, so encode time is the -c latency the
  // caller sees, and mtpng's parallel fast level beats the image
  // crate's single-threaded encoder by an order of magnitude
  let mut png = Vec::new();
  yip_render::png::write_png(&picture, yip_render::png::Compression::Fast, &mut png)?;
  drop(picture);
  let mut opts = Options::new();
  opts.foreground(true);
  opts
    .prepare_copy(
      Source::Bytes(png.into_boxed_slice()),
      MimeType::Specific(String::from("image/png")),
    )
    .context("preparing the clipboard copy")
}

#[cfg(test)]
mod tests {
  #[cfg(target_os = "linux")]
  #[test]
  fn payload_roundtrip() {
    // the parent/helper stdin protocol: a corrupted header or short
    // read would silently truncate the served image
    let pic = super::Picture {
      rgba: vec![1, 2, 3, 255, 4, 5, 6, 255],
      width: 2,
      height: 1,
    };
    let mut buf = Vec::new();
    super::write_payload(&mut buf, &pic).unwrap();
    let out = super::read_payload(&mut std::io::Cursor::new(buf)).unwrap();
    assert_eq!((out.width, out.height), (pic.width, pic.height));
    assert_eq!(out.rgba, pic.rgba);
  }

  #[cfg(target_os = "linux")]
  #[test]
  fn failed_handoff_reaps_the_helper() {
    use std::process::{Command, Stdio};
    let _forks = crate::fork_guard();
    // stands in for a helper that can't take the selection: the daemon
    // would keep it as a zombie for its whole life
    let child = Command::new("/bin/sh")
      .args([
        "-c",
        "cat >/dev/null; printf -- '-no data-control protocol'",
      ])
      .stdin(Stdio::piped())
      .stdout(Stdio::piped())
      .spawn()
      .unwrap();
    let pid = child.id();
    let pic = super::Picture {
      rgba: vec![0; 4],
      width: 1,
      height: 1,
    };
    let err = super::hand_off(child, &pic).unwrap_err();
    assert_eq!(err.to_string(), "no data-control protocol");
    assert!(!std::path::Path::new(&format!("/proc/{pid}")).exists());
  }
}
