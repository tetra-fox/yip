//! IPC daemon. The server holds a long-lived capture backend and warmed
//! wgpu state across invocations; the client forwards a parsed [`Cli`]
//! over a [`transport`]-supplied stream and prints the daemon's
//! stdout/stderr verbatim. Manual lifecycle — start with `tinysnap
//! daemon`, stop with SIGTERM. Falls back to in-process when no daemon
//! is reachable, so daemon-less use is unchanged.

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
/// back when the user pipes (`tinysnap > foo.png` etc). Summary text and
/// errors stay in `stderr` as UTF-8.
#[derive(Serialize, Deserialize, Debug)]
pub(crate) struct Response {
    pub exit_code: i32,
    pub stdout: Vec<u8>,
    pub stderr: String,
}

impl Response {
    /// Build a non-zero-exit response with the canonical `<name>: ...` prefix
    /// and trailing newline. Callers pass the bare message body.
    pub fn err(msg: impl AsRef<str>) -> Self {
        Self {
            exit_code: 1,
            stdout: Vec::new(),
            stderr: format!("{NAME}: {}\n", msg.as_ref()),
        }
    }
}

const BINCODE_CFG: bincode::config::Configuration = bincode::config::standard();

pub(crate) fn write_msg<W: Write, T: Serialize>(stream: &mut W, value: &T) -> Result<()> {
    let bytes = bincode::serde::encode_to_vec(value, BINCODE_CFG)
        .map_err(|e| anyhow!("encode: {e}"))?;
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
    // sanity bound — most messages are tiny (request) or summary-text-sized,
    // but the picker stdout-mode response carries raw PNG bytes for the
    // selected region. 256MB covers a 7K-wide selection at ~30B/pixel
    // worst-case encode; anything bigger is a corrupt or hostile client.
    if len > 256 * 1024 * 1024 {
        bail!("oversized message: {len} bytes");
    }
    let mut buf = vec![0u8; len];
    stream.read_exact(&mut buf)?;
    let (value, _) = bincode::serde::decode_from_slice(&buf, BINCODE_CFG)
        .map_err(|e| anyhow!("decode: {e}"))?;
    Ok(value)
}
