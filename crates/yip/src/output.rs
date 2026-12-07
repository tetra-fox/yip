//! where a finished image or recording goes: a file or stdout

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow};

use crate::capture::Picture;
use crate::png::{Compression, save_image, write_image};

/// `-o -` writes the PNG to stdout. used as a sentinel inside the path field
/// because clap's `-o <PATH>` arg is the natural place to express it
pub const STDOUT_SENTINEL: &str = "-";

#[derive(Clone, Debug)]
pub enum Destination {
  Stdout,
  File(PathBuf),
}

impl std::fmt::Display for Destination {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    match self {
      Self::Stdout => f.write_str("<stdout>"),
      Self::File(p) => write!(f, "{}", p.display()),
    }
  }
}

impl Destination {
  /// open a buffered writer for this destination. the BufWriter flushes
  /// on Drop. stdout takes the lock for the writer's lifetime so writes
  /// don't contend. 256 KiB capacity (vs the std 8 KiB default) cuts the
  /// syscall count on mtpng's strip-sized writes
  pub fn open(&self) -> Result<Box<dyn Write>> {
    let cap = 256 * 1024;
    match self {
      Self::File(path) => {
        let file = File::create(path).map_err(|e| anyhow!("creating {}: {e}", path.display()))?;
        Ok(Box::new(BufWriter::with_capacity(cap, file)))
      }
      Self::Stdout => Ok(Box::new(BufWriter::with_capacity(
        cap,
        std::io::stdout().lock(),
      ))),
    }
  }
}

/// expand strftime codes against local time and resolve to an absolute
/// path, shared by the screenshot and recording front-ends (output paths
/// outlive this process's cwd: daemon requests, the recording session).
/// `%` not followed by a valid spec is a jiff error, surfaced instead of
/// a corrupted path. the stdout sentinel passes through untouched
pub fn resolve_output_path(p: &Path) -> Result<PathBuf> {
  if p.as_os_str() == STDOUT_SENTINEL {
    return Ok(p.to_path_buf());
  }
  let p_str = p.to_string_lossy();
  let expanded = if p_str.contains('%') {
    let template = p_str.into_owned();
    let now = jiff::Zoned::now();
    PathBuf::from(
      jiff::fmt::strtime::format(&template, &now)
        .with_context(|| format!("expanding strftime in output path {template:?}"))?,
    )
  } else {
    p.to_path_buf()
  };
  std::path::absolute(&expanded).context("resolving output path")
}

/// write `picture`'s encoded bytes to `output` (file path or stdout).
/// clipboard handling is the caller's job. `stdout_writer` is only
/// consumed on `Destination::Stdout`: one-shot passes a locked stdout,
/// the daemon passes a `&mut Vec<u8>` so the bytes ride back through IPC
pub fn write_outputs<W: Write>(
  picture: &Picture,
  output: Option<&Destination>,
  compression: Compression,
  stdout_writer: W,
) -> Result<()> {
  match output {
    Some(Destination::File(path)) => save_image(picture, compression, path)?,
    Some(Destination::Stdout) => write_image(picture, compression, stdout_writer)?,
    None => {}
  }
  Ok(())
}

/// human-readable summary of what `write_outputs` produced. callers
/// print it to stderr so stdout stays clean for piped image bytes
pub fn output_summary(
  width: u32,
  height: u32,
  output: Option<&Destination>,
  clipboard: bool,
) -> String {
  let dims = format!("{width}x{height}");
  match (output, clipboard) {
    (Some(d), true) => format!("wrote {d} ({dims}) + clipboard"),
    (Some(d), false) => format!("wrote {d} ({dims})"),
    (None, true) => format!("copied to clipboard ({dims})"),
    // unreachable: Cli normalization guarantees a destination
    (None, false) => format!("captured {dims} (no destination)"),
  }
}
