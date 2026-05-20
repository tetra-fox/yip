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

/// where to send the PNG bytes. `Stdout` writes them to the process's stdout
/// (binary-safe. the summary line is redirected to stderr in that case).
/// `File` writes to disk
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

    /// resolve the user's CLI flags into the effective output destination:
    /// - `awrf`             -> stdout (default, pipes-friendly)
    /// - `awrf -o -`        -> stdout (explicit)
    /// - `awrf -o foo.png`  -> file
    /// - `awrf -c`          -> clipboard only (returns `None` here)
    /// - `awrf -c -o -`     -> clipboard + stdout
    /// - `awrf -c -o foo`   -> clipboard + file
    pub fn from_cli(cli: &Cli) -> Option<Destination> {
        match (cli.output.as_deref(), cli.clipboard) {
            (Some(p), _) if p.as_os_str() == STDOUT_SENTINEL => Some(Destination::Stdout),
            (Some(p), _) => Some(Destination::File(p.to_path_buf())),
            (None, true) => None,
            (None, false) => Some(Destination::Stdout),
        }
    }

    /// open a buffered writer for this destination. caller writes PNG
    /// bytes; the BufWriter flushes on Drop. stdout takes the lock for the
    /// writer's lifetime (StdoutLock<'static>) so writes don't contend.
    /// 256 KiB capacity (vs the std 8 KiB default) cuts the syscall count
    /// on mtpng's strip-sized writes by ~32x
    pub fn open(&self) -> Result<Box<dyn Write>> {
        let cap = 256 * 1024;
        match self {
            Destination::File(path) => {
                let file =
                    File::create(path).map_err(|e| anyhow!("creating {}: {e}", path.display()))?;
                Ok(Box::new(BufWriter::with_capacity(cap, file)))
            }
            Destination::Stdout => Ok(Box::new(BufWriter::with_capacity(
                cap,
                std::io::stdout().lock(),
            ))),
        }
    }
}

fn png_header(width: u32, height: u32) -> Result<Header> {
    let mut header = Header::new();
    header
        .set_size(width, height)
        .map_err(|e| anyhow!("mtpng header size: {e}"))?;
    header
        .set_color(ColorType::TruecolorAlpha, 8)
        .map_err(|e| anyhow!("mtpng header color: {e}"))?;
    Ok(header)
}

/// build encoder Options sized for the given image width.
///
/// - fast compression: screenshots aren't archival. the ~15% size bump over
///   the default level pays back ~3x in encode time, and mtpng parallelizes
///   that across all cores on top.
/// - streaming: emit one IDAT per compressed work unit. without this mtpng
///   buffers the full compressed image and writes one IDAT at the end, but
///   PNG chunk length is u32 so a single IDAT is capped at 4 GiB - 1, which
///   large stitches exceed. mtpng's finish() then reports the generic
///   "Incomplete image input" rather than the chunk-size error from the
///   worker that actually failed.
/// - chunk_size at least one filtered-row (stride+1) bytes: mtpng splits the
///   image into pixel chunks of chunk_size bytes for parallel filter+deflate,
///   computes chunks_total from total bytes and chunk_size, then assigns each
///   chunk a row range by integer division. when one filtered row is larger
///   than chunk_size, chunks_total exceeds height and some chunks get a
///   zero-row range. read_row pushes unconditionally, so the accumulator
///   never matches its zero capacity, the chunk never lands, and finish()
///   returns "Incomplete image input". raising chunk_size keeps chunks_total
///   <= height
fn png_options(width: u32) -> Result<Options<'static>> {
    let mut options = Options::new();
    options
        .set_compression_level(mtpng::CompressionLevel::Fast)
        .map_err(|e| anyhow!("mtpng compression: {e}"))?;
    options
        .set_streaming(true)
        .map_err(|e| anyhow!("mtpng streaming: {e}"))?;
    const DEFAULT_CHUNK_SIZE: usize = 256 * 1024;
    let row_bytes = (width as usize) * 4 + 1;
    let chunk_size = DEFAULT_CHUNK_SIZE.max(row_bytes);
    options
        .set_chunk_size(chunk_size)
        .map_err(|e| anyhow!("mtpng chunk size: {e}"))?;
    Ok(options)
}

/// open an mtpng encoder for an RGBA8 image, write the header, run
/// `write_body` to emit the pixel rows, then close it out with finish().
/// callers fill `write_body` with one or more `write_image_rows` calls -
/// `write_png` hands the full buffer in one go, the streaming stitch path
/// hands one tile-row strip at a time
pub fn write_png_streaming<W, F>(width: u32, height: u32, writer: W, write_body: F) -> Result<()>
where
    W: Write,
    F: FnOnce(&mut mtpng::encoder::Encoder<'_, W>) -> Result<()>,
{
    let header = png_header(width, height)?;
    let options = png_options(width)?;
    let mut encoder = mtpng::encoder::Encoder::new(writer, &options);
    encoder
        .write_header(&header)
        .map_err(|e| anyhow!("mtpng write_header: {e}"))?;
    write_body(&mut encoder)?;
    encoder.finish().map_err(|e| anyhow!("mtpng finish: {e}"))?;
    Ok(())
}

/// encode `picture` as PNG into `writer`. caller picks the writer (file,
/// stdout lock, in-memory `Vec<u8>` for the daemon's binary IPC payload)
pub fn write_png<W: Write>(picture: &Picture, writer: W) -> Result<()> {
    write_png_streaming(picture.width, picture.height, writer, |encoder| {
        encoder
            .write_image_rows(&picture.rgba)
            .map_err(|e| anyhow!("mtpng write_image_rows: {e}"))
    })
}

pub fn save_png(picture: &Picture, path: &Path) -> Result<()> {
    let file = File::create(path)?;
    // matches Destination::open's capacity; smaller would chunk mtpng's
    // strip writes into multiple syscalls per strip
    write_png(picture, BufWriter::with_capacity(256 * 1024, file))
}

/// hand `picture`'s raw RGBA bytes to the system clipboard via arboard.
/// one-shot helper: builds a fresh `Clipboard`, sets, drops. for the
/// daemon, which holds a warmed handle across requests, use
/// [`set_clipboard_image`] directly
pub fn copy_to_clipboard(picture: &Picture) -> Result<()> {
    let mut clipboard = arboard::Clipboard::new().map_err(|e| anyhow!("clipboard init: {e}"))?;
    set_clipboard_image(&mut clipboard, picture)
}

/// set `picture` on a pre-built clipboard handle. lets the daemon reuse
/// one `arboard::Clipboard` across requests instead of paying the
/// `Clipboard::new()` wayland-probe cost (~10-50 ms) per invocation
pub fn set_clipboard_image(clipboard: &mut arboard::Clipboard, picture: &Picture) -> Result<()> {
    clipboard
        .set_image(arboard::ImageData {
            width: picture.width as usize,
            height: picture.height as usize,
            bytes: picture.rgba.as_slice().into(),
        })
        .map_err(|e| anyhow!("clipboard set_image: {e}"))?;
    Ok(())
}

/// write `picture`'s PNG bytes to `output` (file path or stdout). clipboard
/// handling is the caller's job: the one-shot path follows up with
/// [`copy_to_clipboard`]; the daemon uses its warmed handle via
/// [`set_clipboard_image`]. `stdout_writer` is only consumed on
/// `Destination::Stdout` -- one-shot passes a locked stdout, the daemon
/// passes a `&mut Vec<u8>` so the bytes can ride back through IPC
pub fn write_outputs<W: Write>(
    picture: &Picture,
    output: Option<&Destination>,
    stdout_writer: W,
) -> Result<()> {
    match output {
        Some(Destination::File(path)) => save_png(picture, path)?,
        Some(Destination::Stdout) => write_png(picture, stdout_writer)?,
        None => {}
    }
    Ok(())
}

/// human-readable summary of what `write_outputs` produced -- goes to stdout
/// (or stderr when stdout is the PNG byte stream)
pub fn output_summary(
    width: u32,
    height: u32,
    output: Option<&Destination>,
    clipboard: bool,
) -> String {
    let dims = format!("{width}x{height}");
    match (output, clipboard) {
        (Some(d), true) => format!("wrote {} ({dims}) + clipboard", d.display()),
        (Some(d), false) => format!("wrote {} ({dims})", d.display()),
        (None, true) => format!("copied to clipboard ({dims})"),
        // unreachable in practice - callers normalize Cli to ensure at least
        // one destination is set - but render something sensible just in case
        (None, false) => format!("captured {dims} (no destination)"),
    }
}
