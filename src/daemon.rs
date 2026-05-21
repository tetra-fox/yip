//! ipc daemon. the server holds a long-lived capture backend and warmed
//! wgpu state across invocations. the client forwards a parsed [`Cli`]
//! over a [`transport`]-supplied stream and prints the daemon's
//! stdout/stderr verbatim. manual lifecycle: start with `yip daemon`,
//! stop with SIGTERM. falls back to in-process when no daemon is
//! reachable, so daemon-less use is unchanged

use std::io::{Read, Write};

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};

use crate::NAME;
use crate::cli::Cli;

pub mod client;
pub mod server;
pub mod transport;

#[derive(Serialize, Deserialize, Debug)]
pub(crate) struct Request {
    pub cli: Cli,
}

/// `stdout` is `Vec<u8>` so the daemon can ship raw PNG bytes back when
/// the user pipes. summary text and errors stay in `stderr` as UTF-8
#[derive(Serialize, Deserialize, Debug)]
pub(crate) struct Response {
    pub exit_code: i32,
    pub stdout: Vec<u8>,
    pub stderr: String,
}

impl Response {
    pub fn err(msg: impl AsRef<str>) -> Self {
        Self {
            exit_code: 1,
            stdout: Vec::new(),
            stderr: format!("{NAME}: {}\n", msg.as_ref()),
        }
    }
}

pub(crate) fn write_msg<W: Write, T: Serialize>(stream: &mut W, value: &T) -> Result<()> {
    let bytes = postcard::to_allocvec(value).map_err(|e| anyhow!("encode: {e}"))?;
    let len = u32::try_from(bytes.len()).context("message too large for u32 length prefix")?;
    stream.write_all(&len.to_le_bytes())?;
    stream.write_all(&bytes)?;
    stream.flush()?;
    Ok(())
}

pub(crate) fn read_msg<R: Read, T: for<'de> Deserialize<'de>>(stream: &mut R) -> Result<T> {
    let mut len_buf = [0u8; 4];
    stream.read_exact(&mut len_buf)?;
    let len = u32::from_le_bytes(len_buf) as usize;
    // sanity bound -- request messages are small, capped to keep a hostile
    // client from forcing a giant alloc here
    if len > 64 * 1024 {
        bail!("oversized message: {len} bytes");
    }
    let mut buf = vec![0u8; len];
    stream.read_exact(&mut buf)?;
    postcard::from_bytes(&buf).map_err(|e| anyhow!("decode: {e}"))
}

/// streaming response wire format, used instead of `write_msg(stream, &response)`
/// to avoid two intermediate copies of the stdout PNG payload (postcard
/// buffer + decoded `Response.stdout` on the client). layout:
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

/// streaming reader pair to [`write_response`]. reads meta into a
/// [`Response`] then streams the raw stdout bytes straight to `stdout_w`
/// (typically a locked `std::io::Stdout`) without ever materializing a
/// full `Vec<u8>` of the PNG payload on the client side. returns the
/// metadata-only Response (with empty `stdout`)
pub(crate) fn read_response<R: Read, W: Write>(
    stream: &mut R,
    stdout_w: &mut W,
) -> Result<Response> {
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
    let stderr = String::from_utf8(stderr_buf).map_err(|e| anyhow!("stderr utf-8: {e}"))?;
    stream.read_exact(&mut u32_buf)?;
    let stdout_len = u32::from_le_bytes(u32_buf) as usize;
    // 256MB covers a 7K-wide selection at ~30B/pixel worst-case encode.
    // anything bigger is a corrupt or hostile server
    if stdout_len > 256 * 1024 * 1024 {
        bail!("oversized stdout: {stdout_len} bytes");
    }
    // copy from socket to stdout in 64KB chunks. avoids holding the
    // 20+ MB PNG in memory client-side
    let mut remaining = stdout_len;
    let mut buf = vec![0u8; 64 * 1024];
    while remaining > 0 {
        let n = remaining.min(buf.len());
        stream.read_exact(&mut buf[..n])?;
        stdout_w.write_all(&buf[..n])?;
        remaining -= n;
    }
    Ok(Response {
        exit_code,
        stdout: Vec::new(),
        stderr,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::Cli;
    use std::io::Cursor;

    fn sample_cli() -> Cli {
        Cli {
            region: None,
            region_physical: None,
            interactive_logical: false,
            interactive_physical: false,
            interactive_display: false,
            display: None,
            output: Some(std::path::PathBuf::from("/tmp/snap.png")),
            clipboard: false,
            include_cursor: false,
            compression: crate::cli::Compression::Fast,
            encoding: None,
            quality: None,
            verbose: 0,
            completions: None,
            list_displays: false,
            version: false,
            picker_space: Default::default(),
        }
    }

    #[test]
    fn write_then_read_request_roundtrip() {
        let req = Request { cli: sample_cli() };
        let mut buf = Vec::new();
        write_msg(&mut buf, &req).unwrap();
        let mut cursor = Cursor::new(buf);
        let decoded: Request = read_msg(&mut cursor).unwrap();
        // Request doesn't derive PartialEq; re-encode both sides and compare
        // bytes. postcard is deterministic so equal values produce equal bytes
        let orig_bytes = postcard::to_allocvec(&req).unwrap();
        let decoded_bytes = postcard::to_allocvec(&decoded).unwrap();
        assert_eq!(orig_bytes, decoded_bytes);
    }

    #[test]
    fn write_then_read_response_streams_binary_stdout() {
        // the streaming wire format hands raw stdout bytes directly to
        // the reader's stdout_w sink instead of materializing them in
        // memory. verify the end-to-end roundtrip preserves binary
        // content and reports the meta correctly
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
    fn read_msg_rejects_oversized_length_prefix() {
        // 300MB length prefix exceeds the 256MB cap; should bail before
        // trying to allocate
        let bad_len: u32 = 300 * 1024 * 1024;
        let buf = bad_len.to_le_bytes().to_vec();
        let mut cursor = Cursor::new(buf);
        let err = read_msg::<_, Request>(&mut cursor).unwrap_err();
        assert!(err.to_string().contains("oversized"), "got: {err}");
    }
}
