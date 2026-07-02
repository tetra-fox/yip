//! system clipboard handoff, one entry point per platform behavior. on
//! linux, wayland selections die with their owner, so [`copy`] spawns a
//! detached `yip clipboard-serve` helper that owns the clipboard until
//! the next copy replaces it, the same lifecycle as wl-copy's forked
//! server. elsewhere the OS stores clipboard contents and arboard's
//! plain set suffices

use anyhow::Result;
#[cfg(target_os = "linux")]
use anyhow::{Context, anyhow};

use crate::image::Picture;

/// hand `picture` to the system clipboard. on linux this returns once
/// the serve helper has taken the selection, so a success message
/// printed after this is true by the time the user can paste
pub fn copy(picture: &Picture) -> Result<()> {
    #[cfg(target_os = "linux")]
    {
        spawn_server(picture)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let mut clipboard =
            arboard::Clipboard::new().map_err(|e| anyhow::anyhow!("clipboard init: {e}"))?;
        clipboard
            .set_image(arboard::ImageData {
                width: picture.width as usize,
                height: picture.height as usize,
                bytes: picture.rgba.as_slice().into(),
            })
            .map_err(|e| anyhow::anyhow!("clipboard set_image: {e}"))?;
        Ok(())
    }
}

/// clipboard-serve stdin payload: width and height as LE u32, then
/// width*height*4 rgba bytes. private to the parent/helper pair; both
/// ends are always the same binary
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

/// spawn the detached `yip clipboard-serve` helper and pipe `picture` to
/// it, then block until the helper's readiness byte says the clipboard
/// selection is being served. reporting success any earlier would lie:
/// the helper PNG-encodes before it can take the selection, and for big
/// captures that gap is long enough for the user to paste stale content
#[cfg(target_os = "linux")]
fn spawn_server(picture: &Picture) -> Result<()> {
    use std::process::{Command, Stdio};
    let exe = std::env::current_exe().context("resolving own binary for clipboard-serve")?;
    let mut child = Command::new(exe)
        .arg("clipboard-serve")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        // the helper outlives this process; there is nowhere for its
        // diagnostics to go once the launching terminal is gone
        .stderr(Stdio::null())
        .spawn()
        .context("spawning clipboard-serve helper")?;
    let mut stdin = child.stdin.take().expect("stdin was piped");
    write_payload(&mut stdin, picture).context("handing image to clipboard-serve")?;
    drop(stdin);
    // EOF instead of the byte means the helper died before taking the
    // selection (no data-control protocol, encode failure); surface that
    // instead of printing a summary that claims the copy happened
    let mut ready = [0u8; 1];
    std::io::Read::read_exact(child.stdout.as_mut().expect("stdout was piped"), &mut ready)
        .context("clipboard-serve helper exited before taking the clipboard")?;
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

/// body of the hidden `yip clipboard-serve` subcommand: read the payload
/// from stdin, PNG-encode it, take the clipboard selection, signal
/// readiness on stdout, then serve paste requests until another process
/// replaces the selection. same shape as wl-copy's default forked mode
#[cfg(target_os = "linux")]
pub fn serve() -> Result<()> {
    use std::io::Write;

    use wl_clipboard_rs::copy::{MimeType, Options, Source};
    // detach from the launching session so signals aimed at that
    // terminal's jobs can't kill the clipboard later. a freshly spawned
    // child is never a process-group leader, so this can't fail
    unsafe { libc::setsid() };
    let picture = read_payload(&mut std::io::stdin().lock())?;
    // encode here rather than letting a clipboard crate do it: the parent
    // blocks on the readiness byte, so encode time is the -c latency the
    // caller sees, and mtpng's parallel fast level beats the image
    // crate's single-threaded encoder by an order of magnitude
    let mut png = Vec::new();
    crate::image::write_png(&picture, crate::cli::Compression::Fast, &mut png)?;
    drop(picture);
    let mut opts = Options::new();
    opts.foreground(true);
    let prepared = opts
        .prepare_copy(
            Source::Bytes(png.into_boxed_slice()),
            MimeType::Specific(String::from("image/png")),
        )
        .map_err(|e| anyhow!("clipboard prepare: {e}"))?;
    // the selection request is queued; serve()'s first dispatch flushes
    // it. signaling here leaves the same hair-width handoff wl-copy's
    // fork does, after the expensive part (the encode) is already done
    let mut stdout = std::io::stdout();
    stdout.write_all(b"r")?;
    stdout.flush()?;
    prepared
        .serve()
        .map_err(|e| anyhow!("clipboard serve: {e}"))?;
    Ok(())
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
}
