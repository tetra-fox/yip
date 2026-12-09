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
  /// nothing reaches a file's own path until [`OutputWriter::commit`], so a
  /// failed write leaves whatever was there. stdout takes the lock for the
  /// writer's lifetime so writes don't contend
  pub fn open(&self) -> Result<OutputWriter> {
    match self {
      Self::File(path) => OutputWriter::file(path),
      Self::Stdout => Ok(OutputWriter {
        writer: Box::new(BufWriter::with_capacity(
          WRITE_BUFFER_BYTES,
          std::io::stdout().lock(),
        )),
        staged: None,
      }),
    }
  }
}

/// a [`Destination`] being written
///
/// a file is staged beside its path and renamed over it by
/// [`Self::commit`]. dropping the writer without committing deletes the
/// staged file
pub struct OutputWriter {
  writer: Box<dyn Write>,
  /// the staged file and the path it replaces
  staged: Option<(PathBuf, PathBuf)>,
}

impl OutputWriter {
  fn file(path: &Path) -> Result<Self> {
    // a fifo, a device or a symlink is written through, since a rename
    // would replace the thing itself
    let in_place = std::fs::symlink_metadata(path).is_ok_and(|m| !m.is_file());
    let (target, staged) = if in_place {
      (path.to_path_buf(), None)
    } else {
      let mut name = path.file_name().unwrap_or_default().to_os_string();
      name.push(format!(".{}.part", std::process::id()));
      let part = path.with_file_name(name);
      (part.clone(), Some((part, path.to_path_buf())))
    };
    let file = File::create(&target).with_context(|| format!("creating {}", path.display()))?;
    Ok(Self {
      writer: Box::new(BufWriter::with_capacity(WRITE_BUFFER_BYTES, file)),
      staged,
    })
  }

  /// flushes the output and moves a staged file into place
  pub fn commit(mut self) -> Result<()> {
    self.writer.flush().context("flushing the output")?;
    if let Some((part, path)) = self.staged.take() {
      std::fs::rename(&part, &path).with_context(|| format!("writing {}", path.display()))?;
    }
    Ok(())
  }
}

impl Write for OutputWriter {
  fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
    self.writer.write(buf)
  }

  fn flush(&mut self) -> std::io::Result<()> {
    self.writer.flush()
  }
}

impl Drop for OutputWriter {
  fn drop(&mut self) {
    if let Some((part, _)) = &self.staged
      && let Err(e) = std::fs::remove_file(part)
    {
      tracing::warn!("removing {}: {e}", part.display());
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
    Some(file @ Destination::File(_)) => {
      write_png(picture, compression, file.open()?)?.commit()?;
    }
    Some(Destination::Stdout) => write_png(picture, compression, stdout_writer)?
      .flush()
      .context("flushing the output")?,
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

  /// a fresh directory under the temp dir, removed on drop
  struct Scratch(PathBuf);

  impl Scratch {
    fn new(name: &str) -> Self {
      let dir = std::env::temp_dir().join(format!("yip-output-{name}-{}", std::process::id()));
      std::fs::create_dir_all(&dir).expect("create scratch dir");
      Self(dir)
    }

    fn entries(&self) -> Vec<std::ffi::OsString> {
      let mut names: Vec<_> = std::fs::read_dir(&self.0)
        .expect("list scratch dir")
        .map(|e| e.expect("dir entry").file_name())
        .collect();
      names.sort();
      names
    }
  }

  impl Drop for Scratch {
    fn drop(&mut self) {
      // best effort, a leftover temp dir fails nothing
      let _ = std::fs::remove_dir_all(&self.0);
    }
  }

  #[test]
  fn an_uncommitted_write_leaves_the_old_file() {
    let scratch = Scratch::new("uncommitted");
    let path = scratch.0.join("shot.png");
    std::fs::write(&path, b"old").expect("write old file");
    let mut writer = Destination::File(path.clone()).open().expect("open");
    writer.write_all(b"half a new file").expect("write");
    drop(writer);
    assert_eq!(std::fs::read(&path).expect("read"), b"old");
    assert_eq!(scratch.entries(), ["shot.png"], "the staged file is gone");
  }

  #[test]
  fn commit_replaces_the_old_file() {
    let scratch = Scratch::new("committed");
    let path = scratch.0.join("shot.png");
    std::fs::write(&path, b"old").expect("write old file");
    let mut writer = Destination::File(path.clone()).open().expect("open");
    writer.write_all(b"new").expect("write");
    writer.commit().expect("commit");
    assert_eq!(std::fs::read(&path).expect("read"), b"new");
    assert_eq!(scratch.entries(), ["shot.png"]);
  }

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
