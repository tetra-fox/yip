//! ipc daemon that keeps the capture backend and gpu warm
//!
//! the server holds a long-lived capture backend and warmed wgpu state
//! across invocations. the client forwards a parsed [`Cli`] over a
//! [`transport`] stream and prints the daemon's stdout/stderr verbatim.
//! `yip daemon start` launches it, `yip daemon stop` tells it to exit.
//! clients fall back to in-process when no daemon is reachable

use std::io::{Read, Write};

use anyhow::{Context, Result, bail};
use postcard_schema::Schema;
use postcard_schema::key::Key;
use serde::{Deserialize, Serialize};

use crate::cli::Cli;
use yip_capture::NAME;

#[cfg(windows)]
pub(crate) mod autostart;
pub(crate) mod client;
pub(crate) mod server;
pub(crate) mod transport;

/// starts the daemon server (`yip daemon start`)
///
/// on windows, launches the server as a hidden background process and
/// returns (symmetric with `stop`). on unix, runs it in the foreground the
/// way an init system or `&` expects
pub(crate) fn start() -> Result<()> {
  #[cfg(windows)]
  {
    if transport::connect().is_ok() {
      eprintln!("{NAME}: daemon already running");
      return Ok(());
    }
    autostart::spawn_daemon()?;
    eprintln!("{NAME}: daemon started");
    Ok(())
  }
  #[cfg(unix)]
  {
    server::run()
  }
}

/// request a client sends after the [`VERSION`] and [`LAYOUT`] header
///
/// it goes over the transport. a screenshot carries the parsed Cli.
/// Shutdown asks the daemon to exit (`yip daemon stop`). variant order is
/// wire format: Shutdown encodes as the single byte 1 in every build, so
/// builds with this header can stop each other's daemons
#[derive(Serialize, Deserialize, Schema, Debug)]
pub(crate) enum ClientMessage {
  Screenshot(Cli),
  Shutdown,
}

/// leads every request frame, so the refusal can name the client's release
const VERSION: &str = env!("CARGO_PKG_VERSION");

/// hash of [`ClientMessage`]'s schema, sent after [`VERSION`]
///
/// it follows [`VERSION`] in every request frame and changes whenever the
/// schema's encoding does, including between two builds of the same
/// release. postcard is positional, so the daemon refuses any layout but
/// its own rather than misread a [`Cli`] whose fields changed
const LAYOUT: [u8; 8] = Key::for_path::<ClientMessage>(NAME).to_bytes();

/// what the daemon reads from a request frame
#[derive(Debug)]
pub(crate) enum Incoming {
  Message(ClientMessage),
  /// request from a client of another build, with its version
  ///
  /// this daemon won't decode it
  OtherBuild(String),
  /// a client that closed before sending anything
  ///
  /// `yip daemon status` connects only to see whether the daemon answers
  Hangup,
}

/// daemon reply: exit code, stderr text and raw stdout bytes
///
/// `stdout` is `Vec<u8>` so the daemon can ship raw PNG bytes back for a
/// pipe. summary text and errors stay in `stderr` as UTF-8
#[derive(Serialize, Deserialize, Debug)]
pub(crate) struct Response {
  pub exit_code: i32,
  pub stdout: Vec<u8>,
  pub stderr: String,
}

impl Response {
  pub(crate) fn err(msg: impl AsRef<str>) -> Self {
    Self {
      exit_code: 1,
      stdout: Vec::new(),
      stderr: format!("{NAME}: {}\n", msg.as_ref()),
    }
  }
}

/// writes `msg` behind the [`VERSION`] and [`LAYOUT`] header
///
/// the header's shape is the same in every build that sends it, so each
/// can read another's
pub(crate) fn write_request<W: Write>(stream: &mut W, msg: &ClientMessage) -> Result<()> {
  write_msg(stream, &(VERSION, LAYOUT, msg))
}

/// reads a request frame written by [`write_request`]
///
/// a Shutdown is accepted with any layout, everything else only with this
/// [`LAYOUT`]
pub(crate) fn read_request<R: Read>(stream: &mut R) -> Result<Incoming> {
  let Some(frame) = read_frame(stream)? else {
    return Ok(Incoming::Hangup);
  };
  let ((version, layout), body): ((&str, [u8; 8]), &[u8]) =
    postcard::take_from_bytes(&frame).context("decoding the request header")?;
  let msg = postcard::from_bytes::<ClientMessage>(body);
  if layout != LAYOUT && !matches!(msg, Ok(ClientMessage::Shutdown)) {
    return Ok(Incoming::OtherBuild(version.to_owned()));
  }
  msg.map(Incoming::Message).context("decoding the request")
}

/// the reply to a request from [`Incoming::OtherBuild`]
pub(crate) fn other_build_message(client_version: &str) -> String {
  format!(
    "the running daemon ({NAME} {VERSION}) is another build than this client \
     ({NAME} {client_version}). restart it with `{NAME} daemon stop`, then `{NAME} daemon start`"
  )
}

fn write_msg<W: Write, T: Serialize>(stream: &mut W, value: &T) -> Result<()> {
  let bytes = postcard::to_allocvec(value).context("encoding the message")?;
  let len = u32::try_from(bytes.len()).context("message too large for u32 length prefix")?;
  stream.write_all(&len.to_le_bytes())?;
  stream.write_all(&bytes)?;
  stream.flush()?;
  Ok(())
}

/// reads one length-prefixed frame, `None` on a close before its first byte
fn read_frame<R: Read>(stream: &mut R) -> Result<Option<Vec<u8>>> {
  let mut len_buf = [0u8; 4];
  if stream.read(&mut len_buf[..1])? == 0 {
    return Ok(None);
  }
  stream.read_exact(&mut len_buf[1..])?;
  let len = u32::from_le_bytes(len_buf) as usize;
  // request messages are small. cap to stop a hostile client forcing a
  // giant alloc
  if len > 64 * 1024 {
    bail!("oversized message: {len} bytes");
  }
  let mut buf = vec![0u8; len];
  stream.read_exact(&mut buf)?;
  Ok(Some(buf))
}

/// writes a [`Response`] in the streaming wire format
///
/// used instead of `write_msg` to avoid two intermediate copies of the
/// stdout PNG payload (postcard buffer + decoded `Response.stdout` on the
/// client). layout:
///
/// ```text
///   i32 exit_code
///   u32 stderr_len   utf-8 stderr bytes
///   u32 stdout_len   raw stdout bytes (often a PNG)
/// ```
pub(crate) fn write_response<W: Write>(stream: &mut W, resp: &Response) -> Result<()> {
  stream.write_all(&resp.exit_code.to_le_bytes())?;
  let stderr_bytes = resp.stderr.as_bytes();
  let stderr_len = u32::try_from(stderr_bytes.len()).context("stderr too large")?;
  stream.write_all(&stderr_len.to_le_bytes())?;
  stream.write_all(stderr_bytes)?;
  let stdout_len = u32::try_from(resp.stdout.len()).context("stdout too large for u32")?;
  stream.write_all(&stdout_len.to_le_bytes())?;
  stream.write_all(&resp.stdout)?;
  stream.flush()?;
  Ok(())
}

/// reads a [`write_response`] frame, streaming stdout to `stdout_w`
///
/// reads the meta into a [`Response`] then streams the raw stdout bytes
/// straight to `stdout_w` (typically a locked stdout) without buffering the
/// full PNG payload. returns the metadata-only Response (empty `stdout`)
pub(crate) fn read_response<R: Read, W: Write>(
  stream: &mut R,
  stdout_w: &mut W,
) -> Result<Response> {
  // a failed write to the client's own stdout is not the daemon's fault, so
  // only the socket reads carry this context
  const READING: &str = "reading the daemon's response";
  let (exit_code, stderr, stdout_len) = read_response_meta(stream).context(READING)?;
  // copy socket -> stdout in 64KB chunks so the full PNG never sits in
  // client memory
  let mut remaining = stdout_len;
  let mut buf = vec![0u8; 64 * 1024];
  while remaining > 0 {
    let n = remaining.min(buf.len());
    stream.read_exact(&mut buf[..n]).context(READING)?;
    stdout_w
      .write_all(&buf[..n])
      .context("writing the daemon's output to stdout")?;
    remaining -= n;
  }
  Ok(Response {
    exit_code,
    stdout: Vec::new(),
    stderr,
  })
}

/// reads a response's exit code, stderr text and stdout length
fn read_response_meta<R: Read>(stream: &mut R) -> Result<(i32, String, usize)> {
  let mut i32_buf = [0u8; 4];
  let mut u32_buf = [0u8; 4];
  stream.read_exact(&mut i32_buf)?;
  let exit_code = i32::from_le_bytes(i32_buf);
  stream.read_exact(&mut u32_buf)?;
  let stderr_len = u32::from_le_bytes(u32_buf) as usize;
  if stderr_len > 1024 * 1024 {
    bail!("oversized stderr: {stderr_len} bytes");
  }
  let mut stderr_buf = vec![0u8; stderr_len];
  stream.read_exact(&mut stderr_buf)?;
  let stderr = String::from_utf8(stderr_buf).context("decoding stderr as utf-8")?;
  stream.read_exact(&mut u32_buf)?;
  let stdout_len = u32::from_le_bytes(u32_buf) as usize;
  // 256MB covers a 7K-wide selection at worst-case encode size. bigger
  // is a corrupt or hostile server
  if stdout_len > 256 * 1024 * 1024 {
    bail!("oversized stdout: {stdout_len} bytes");
  }
  Ok((exit_code, stderr, stdout_len))
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::cli::Cli;
  use std::io::Cursor;

  fn sample_cli() -> Cli {
    let mut cli = Cli::for_test();
    cli.output = Some(std::path::PathBuf::from("/tmp/snap.png"));
    cli
  }

  fn read(buf: Vec<u8>) -> Incoming {
    read_request(&mut Cursor::new(buf)).unwrap()
  }

  #[test]
  fn write_then_read_screenshot_roundtrip() {
    let msg = ClientMessage::Screenshot(sample_cli());
    let mut buf = Vec::new();
    write_request(&mut buf, &msg).unwrap();
    let Incoming::Message(decoded) = read(buf) else {
      panic!("same-version request refused");
    };
    // ClientMessage has no PartialEq. postcard is deterministic, so compare
    // re-encoded bytes
    let orig_bytes = postcard::to_allocvec(&msg).unwrap();
    let decoded_bytes = postcard::to_allocvec(&decoded).unwrap();
    assert_eq!(orig_bytes, decoded_bytes);
  }

  const OTHER_LAYOUT: [u8; 8] = [0; 8];

  #[test]
  fn other_layout_screenshot_is_refused() {
    // a rebuild of the same release whose Cli decodes cleanly into the
    // wrong flags
    let mut buf = Vec::new();
    write_msg(
      &mut buf,
      &(
        VERSION,
        OTHER_LAYOUT,
        ClientMessage::Screenshot(sample_cli()),
      ),
    )
    .unwrap();
    assert!(matches!(read(buf), Incoming::OtherBuild(v) if v == VERSION));
  }

  #[test]
  fn other_layout_garbage_is_refused_not_misread() {
    // a Cli of another layout may not decode at all
    let mut buf = Vec::new();
    write_msg(&mut buf, &(VERSION, OTHER_LAYOUT, 0u8, [0xffu8; 8])).unwrap();
    assert!(matches!(read(buf), Incoming::OtherBuild(_)));
  }

  #[test]
  fn shutdown_with_another_layout_is_accepted() {
    let mut buf = Vec::new();
    write_msg(
      &mut buf,
      &("0.0.0-other", OTHER_LAYOUT, ClientMessage::Shutdown),
    )
    .unwrap();
    assert!(matches!(
      read(buf),
      Incoming::Message(ClientMessage::Shutdown)
    ));
  }

  #[test]
  fn write_then_read_response_streams_binary_stdout() {
    // the roundtrip streams raw stdout bytes to the sink and preserves
    // binary content + meta
    let png_bytes: Vec<u8> = (0..1024).map(|i| (i % 256) as u8).collect();
    let resp = Response {
      exit_code: 0,
      stdout: png_bytes.clone(),
      stderr: String::from("wrote /tmp/snap.png (1920x1080)\n"),
    };
    let mut buf = Vec::new();
    write_response(&mut buf, &resp).unwrap();
    let mut cursor = Cursor::new(buf);
    let mut stdout_sink: Vec<u8> = Vec::new();
    let decoded = read_response(&mut cursor, &mut stdout_sink).unwrap();
    assert_eq!(decoded.exit_code, 0);
    assert_eq!(decoded.stderr, "wrote /tmp/snap.png (1920x1080)\n");
    assert!(
      decoded.stdout.is_empty(),
      "stdout streams to sink, not the struct"
    );
    assert_eq!(stdout_sink, png_bytes);
  }

  #[test]
  fn close_before_any_byte_is_a_hangup_not_an_error() {
    assert!(matches!(
      read_request(&mut Cursor::new(Vec::new())),
      Ok(Incoming::Hangup)
    ));
    // a header cut short is still a broken request
    assert!(read_request(&mut Cursor::new(vec![1u8, 0])).is_err());
  }

  #[test]
  fn read_request_rejects_oversized_length_prefix() {
    // a 300MB length prefix exceeds the 64KB cap and bails before
    // allocating
    let bad_len: u32 = 300 * 1024 * 1024;
    let buf = bad_len.to_le_bytes().to_vec();
    let mut cursor = Cursor::new(buf);
    let err = read_request(&mut cursor).unwrap_err();
    assert!(err.to_string().contains("oversized"), "got: {err}");
  }
}
