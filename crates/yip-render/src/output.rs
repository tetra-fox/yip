//! where a finished image or recording goes: a file or stdout

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::png::{Compression, write_png};
use yip_capture::Picture;

/// capacity of the buffered writers images go through
///
/// bigger than the std 8 KiB default so mtpng's strip-sized writes take one
/// syscall each
const WRITE_BUFFER_BYTES: usize = 256 * 1024;

/// the `-o` path that means stdout
///
/// a sentinel inside the path field, because clap's `-o <PATH>` arg is the
/// natural place to express it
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
  /// opens a buffered writer for this destination
  ///
  /// the BufWriter flushes on Drop. stdout takes the lock for the writer's
  /// lifetime so writes don't contend
  pub fn open(&self) -> Result<Box<dyn Write>> {
    match self {
      Self::File(path) => {
        let file = File::create(path).with_context(|| format!("creating {}", path.display()))?;
        Ok(Box::new(BufWriter::with_capacity(WRITE_BUFFER_BYTES, file)))
      }
      Self::Stdout => Ok(Box::new(BufWriter::with_capacity(
        WRITE_BUFFER_BYTES,
        std::io::stdout().lock(),
      ))),
    }
  }
}

/// expands strftime codes against local time and makes the path absolute
///
/// the screenshot and recording front-ends share it, since output paths outlive
/// this process's cwd (daemon requests, the recording session). a `%` not
/// followed by a valid spec is a jiff error, and a path with `%` that isn't
/// UTF-8 is an error too, so neither yields a corrupted path.
/// [`STDOUT_SENTINEL`] passes through untouched
pub fn resolve_output_path(p: &Path) -> Result<PathBuf> {
  if p.as_os_str() == STDOUT_SENTINEL {
    return Ok(p.to_path_buf());
  }
  let expanded = if p.as_os_str().as_encoded_bytes().contains(&b'%') {
    let template = p.to_str().with_context(|| {
      format!(
        "output path {} has strftime codes but isn't valid UTF-8",
        p.display()
      )
    })?;
    let now = jiff::Zoned::now();
    PathBuf::from(
      jiff::fmt::strtime::format(template, &now)
        .with_context(|| format!("expanding strftime in output path {template:?}"))?,
    )
  } else {
    p.to_path_buf()
  };
  let resolved = std::path::absolute(&expanded).context("resolving output path")?;
  tracing::debug!(path = %resolved.display(), "output path resolved");
  Ok(resolved)
}

/// encodes `picture` as PNG and writes it to `output`
///
/// the caller copies to the clipboard. `stdout_writer` is consumed only for
/// [`Destination::Stdout`]: one-shot passes a locked stdout, the daemon passes a
/// `&mut Vec<u8>` so the bytes ride back through IPC. `None` writes nothing
pub fn write_outputs<W: Write>(
  picture: &Picture,
  output: Option<&Destination>,
  compression: Compression,
  stdout_writer: W,
) -> Result<()> {
  match output {
    Some(file @ Destination::File(_)) => write_png(picture, compression, file.open()?)?,
    Some(Destination::Stdout) => write_png(picture, compression, stdout_writer)?,
    None => {}
  }
  Ok(())
}

/// formats the line reporting what [`write_outputs`] produced
///
/// callers print it to stderr so stdout stays clean for piped image bytes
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

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  #[cfg(unix)]
  fn strftime_path_must_be_utf8() {
    use std::os::unix::ffi::OsStrExt;
    let path = Path::new(std::ffi::OsStr::from_bytes(b"/tmp/\xff-%H.png"));
    assert!(resolve_output_path(path).is_err());
  }

  #[test]
  fn file_error_names_the_path() {
    let path = Path::new("/nonexistent-yip-dir/x.png");
    let picture = Picture {
      rgba: vec![0, 0, 0, 255],
      width: 1,
      height: 1,
    };
    let dest = Destination::File(path.to_path_buf());
    let err = write_outputs(&picture, Some(&dest), Compression::Fast, std::io::sink())
      .expect_err("parent dir doesn't exist");
    assert!(
      err.to_string().contains(&path.display().to_string()),
      "{err}"
    );
  }
}
