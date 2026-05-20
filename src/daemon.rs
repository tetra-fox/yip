//! ipc daemon. the server holds a long-lived capture backend and warmed
//! wgpu state across invocations. the client forwards a parsed [`Cli`]
//! over a [`transport`]-supplied stream and prints the daemon's
//! stdout/stderr verbatim. manual lifecycle: start with `awrf daemon`,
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
    pub debug: bool,
}

/// `stdout` is `Vec<u8>` (not `String`) so the daemon can ship raw PNG bytes
/// back when the user pipes (`awrf > foo.png` etc). summary text and
/// errors stay in `stderr` as UTF-8
#[derive(Serialize, Deserialize, Debug)]
pub(crate) struct Response {
    pub exit_code: i32,
    pub stdout: Vec<u8>,
    pub stderr: String,
}

impl Response {
    /// build a non-zero-exit response with the `<name>: ...` prefix and
    /// trailing newline. callers pass the bare message body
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
    // sanity bound -- most messages are tiny (request) or summary-text-sized,
    // but the picker stdout-mode response carries raw PNG bytes for the
    // selected region. 256MB covers a 7K-wide selection at ~30B/pixel
    // worst-case encode. anything bigger is a corrupt or hostile client
    if len > 256 * 1024 * 1024 {
        bail!("oversized message: {len} bytes");
    }
    let mut buf = vec![0u8; len];
    stream.read_exact(&mut buf)?;
    postcard::from_bytes(&buf).map_err(|e| anyhow!("decode: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::Cli;
    use std::io::Cursor;

    fn sample_cli() -> Cli {
        Cli {
            region: None,
            display: None,
            output: Some(std::path::PathBuf::from("/tmp/snap.png")),
            clipboard: false,
            include_cursor: false,
        }
    }

    #[test]
    fn write_then_read_request_roundtrip() {
        let req = Request {
            cli: sample_cli(),
            debug: true,
        };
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
    fn write_then_read_response_with_binary_stdout() {
        // the daemon ships raw PNG bytes through `stdout`; verify the IPC
        // preserves arbitrary binary content end-to-end
        let png_bytes: Vec<u8> = (0..1024).map(|i| (i % 256) as u8).collect();
        let resp = Response {
            exit_code: 0,
            stdout: png_bytes.clone(),
            stderr: String::from("wrote /tmp/snap.png (1920x1080)\n"),
        };
        let mut buf = Vec::new();
        write_msg(&mut buf, &resp).unwrap();
        let mut cursor = Cursor::new(buf);
        let decoded: Response = read_msg(&mut cursor).unwrap();
        assert_eq!(decoded.exit_code, 0);
        assert_eq!(decoded.stdout, png_bytes);
        assert_eq!(decoded.stderr, "wrote /tmp/snap.png (1920x1080)\n");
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
