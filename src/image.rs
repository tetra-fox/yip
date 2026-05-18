use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

use anyhow::{Result, anyhow};
use mtpng::{ColorType, Header, encoder::Options};

use crate::cli::{Cli, STDOUT_SENTINEL};

pub struct Picture {
    pub rgba: Vec<u8>,
    pub width: u32,
    pub height: u32,
}

/// Where to send the PNG bytes. `Stdout` writes them to the process's stdout
/// (binary-safe; the summary line is redirected to stderr in that case).
/// `File` writes to disk.
#[derive(Clone, Debug)]
pub enum Destination {
    Stdout,
    File(PathBuf),
}

impl Destination {
    pub fn display(&self) -> String {
        match self {
            Destination::Stdout => "<stdout>".to_string(),
            Destination::File(p) => p.display().to_string(),
        }
    }

    /// Resolve the user's CLI flags into the effective output destination:
    /// - `tinysnap`             -> stdout (default; pipes-friendly)
    /// - `tinysnap -o -`        -> stdout (explicit)
    /// - `tinysnap -o foo.png`  -> file
    /// - `tinysnap -c`          -> clipboard only (returns `None` here)
    /// - `tinysnap -c -o -`     -> clipboard + stdout
    /// - `tinysnap -c -o foo`   -> clipboard + file
    pub fn from_cli(cli: &Cli) -> Option<Destination> {
        match (cli.output.as_deref(), cli.clipboard) {
            (Some(p), _) if p.as_os_str() == STDOUT_SENTINEL => Some(Destination::Stdout),
            (Some(p), _) => Some(Destination::File(p.to_path_buf())),
            (None, true) => None,
            (None, false) => Some(Destination::Stdout),
        }
    }
}

/// Encode `picture` as PNG into `writer`. Caller picks the writer (file,
/// stdout lock, in-memory `Vec<u8>` for the daemon's binary IPC payload).
pub fn write_png<W: Write>(picture: &Picture, writer: W) -> Result<()> {
    let mut header = Header::new();
    header
        .set_size(picture.width, picture.height)
        .map_err(|e| anyhow!("mtpng header size: {e}"))?;
    header
        .set_color(ColorType::TruecolorAlpha, 8)
        .map_err(|e| anyhow!("mtpng header color: {e}"))?;

    // Fast compression — screenshots are not archival; the ~15% size bump
    // over the default level pays back ~3x in encode time, and mtpng then
    // parallelizes that across all cores on top.
    let mut options = Options::new();
    options
        .set_compression_level(mtpng::CompressionLevel::Fast)
        .map_err(|e| anyhow!("mtpng compression: {e}"))?;

    let mut encoder = mtpng::encoder::Encoder::new(writer, &options);
    encoder
        .write_header(&header)
        .map_err(|e| anyhow!("mtpng write_header: {e}"))?;
    encoder
        .write_image_rows(&picture.rgba)
        .map_err(|e| anyhow!("mtpng write_image_rows: {e}"))?;
    encoder.finish().map_err(|e| anyhow!("mtpng finish: {e}"))?;
    Ok(())
}

pub fn save_png(picture: &Picture, path: &Path) -> Result<()> {
    let file = File::create(path)?;
    write_png(picture, BufWriter::new(file))
}

/// Hand `picture`'s raw RGBA bytes to the system clipboard via arboard.
pub fn copy_to_clipboard(picture: &Picture) -> Result<()> {
    let mut clipboard = arboard::Clipboard::new().map_err(|e| anyhow!("clipboard init: {e}"))?;
    clipboard
        .set_image(arboard::ImageData {
            width: picture.width as usize,
            height: picture.height as usize,
            bytes: picture.rgba.as_slice().into(),
        })
        .map_err(|e| anyhow!("clipboard set_image: {e}"))?;
    Ok(())
}

/// Send `picture` to its destinations. The PNG bytes go to `output` (file
/// path or stdout); the clipboard set is independent. `stdout_writer` is
/// only consumed on `Destination::Stdout` — one-shot passes a locked
/// stdout, the daemon passes a `&mut Vec<u8>` so the bytes can ride back
/// through IPC.
pub fn write_outputs<W: Write>(
    picture: &Picture,
    output: Option<&Destination>,
    clipboard: bool,
    stdout_writer: W,
) -> Result<()> {
    match output {
        Some(Destination::File(path)) => save_png(picture, path)?,
        Some(Destination::Stdout) => write_png(picture, stdout_writer)?,
        None => {}
    }
    if clipboard {
        copy_to_clipboard(picture)?;
    }
    Ok(())
}

/// Human-readable summary of what `write_outputs` produced — goes to stdout
/// (or stderr when stdout is the PNG byte stream).
pub fn output_summary(picture: &Picture, output: Option<&Destination>, clipboard: bool) -> String {
    let dims = format!("{}x{}", picture.width, picture.height);
    match (output, clipboard) {
        (Some(d), true) => format!("wrote {} ({dims}) + clipboard", d.display()),
        (Some(d), false) => format!("wrote {} ({dims})", d.display()),
        (None, true) => format!("copied to clipboard ({dims})"),
        // unreachable in practice — callers normalize Cli to ensure at least
        // one destination is set — but render something sensible just in case
        (None, false) => format!("captured {dims} (no destination)"),
    }
}
