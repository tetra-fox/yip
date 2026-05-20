use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

use anyhow::{Result, anyhow};
use mtpng::{ColorType, Header, encoder::Options};
use rayon::prelude::*;

use crate::cli::{Cli, Compression, STDOUT_SENTINEL};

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

/// per-image color type. Truecolor (RGB, no alpha) is the right choice
/// when callers can repack RGBA->RGB cheaply before encode -- screenshots
/// are always opaque after compositing, so dropping alpha is correctness-
/// neutral and saves ~25% bytes through DEFLATE and in file size. on the
/// big-stitch streaming path the repack would land on the critical path
/// (encode runs in parallel with the next strip's GPU work, but the
/// repack doesn't), so callers there pass `TruecolorAlpha` and skip it
#[derive(Copy, Clone)]
pub enum PngColor {
    Rgb,
    Rgba,
}

impl PngColor {
    fn bytes_per_pixel(self) -> usize {
        match self {
            PngColor::Rgb => 3,
            PngColor::Rgba => 4,
        }
    }

    fn mtpng(self) -> ColorType {
        match self {
            PngColor::Rgb => ColorType::Truecolor,
            PngColor::Rgba => ColorType::TruecolorAlpha,
        }
    }
}

fn png_header(width: u32, height: u32, color: PngColor) -> Result<Header> {
    let mut header = Header::new();
    header
        .set_size(width, height)
        .map_err(|e| anyhow!("mtpng header size: {e}"))?;
    header
        .set_color(color.mtpng(), 8)
        .map_err(|e| anyhow!("mtpng header color: {e}"))?;
    Ok(header)
}


/// project the cli's Compression onto mtpng's enum. one-line, but isolated
/// here so the cli module doesn't import mtpng
fn map_compression(c: Compression) -> mtpng::CompressionLevel {
    match c {
        Compression::Fast => mtpng::CompressionLevel::Fast,
        Compression::Default => mtpng::CompressionLevel::Default,
        Compression::High => mtpng::CompressionLevel::High,
    }
}

/// build encoder Options sized for the given image width.
///
/// - compression level: caller-chosen via the cli `-l` flag. default is
///   `fast` (mtpng Fast / zlib level 1) because the ~15% file-size bump
///   over `default` pays back ~3x in encode time, and mtpng parallelizes
///   that across all cores on top. raise to `default` or `high` when
///   archival storage matters more than encode latency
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
fn png_options(width: u32, compression: Compression, color: PngColor) -> Result<Options<'static>> {
    let mut options = Options::new();
    options
        .set_compression_level(map_compression(compression))
        .map_err(|e| anyhow!("mtpng compression: {e}"))?;
    options
        .set_streaming(true)
        .map_err(|e| anyhow!("mtpng streaming: {e}"))?;
    const DEFAULT_CHUNK_SIZE: usize = 256 * 1024;
    // bytes-per-pixel matches the chosen color type; the +1 is mtpng's
    // filter-byte row prefix
    let row_bytes = (width as usize) * color.bytes_per_pixel() + 1;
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
pub fn write_png_streaming<W, F>(
    width: u32,
    height: u32,
    compression: Compression,
    color: PngColor,
    writer: W,
    write_body: F,
) -> Result<()>
where
    W: Write,
    F: FnOnce(&mut mtpng::encoder::Encoder<'_, W>) -> Result<()>,
{
    let header = png_header(width, height, color)?;
    let options = png_options(width, compression, color)?;
    let mut encoder = mtpng::encoder::Encoder::new(writer, &options);
    encoder
        .write_header(&header)
        .map_err(|e| anyhow!("mtpng write_header: {e}"))?;
    write_body(&mut encoder)?;
    encoder.finish().map_err(|e| anyhow!("mtpng finish: {e}"))?;
    Ok(())
}

/// encode `picture` as PNG into `writer`. caller picks the writer (file,
/// stdout lock, in-memory `Vec<u8>` for the daemon's binary IPC payload).
/// the Picture's `rgba` is repacked into a separate RGB buffer so the
/// caller's Picture stays usable for downstream consumers (clipboard etc).
/// the repack is ~3 ms on a 3x4k buffer and pays for itself ~3x in encode
/// savings
pub fn write_png<W: Write>(picture: &Picture, compression: Compression, writer: W) -> Result<()> {
    // buffered (single-output) path: repack RGBA -> RGB in parallel into a
    // fresh sequential buffer, then encode. screenshots are always opaque
    // after compositing (compositors deliver xrgb8888 with X bits == 0xff),
    // so dropping alpha is correctness-neutral and DEFLATE shrinks on 25%
    // fewer input bytes. on a single thread the repack is ~12 ms for 3x4k
    // and lands on the critical path before the encode can start; rayon
    // splits it across cores so the wall cost drops to ~2 ms
    let pixels = (picture.width as usize) * (picture.height as usize);
    let mut rgb = vec![0u8; pixels * 3];
    // chunk size in pixels. each rayon task handles a contiguous span;
    // 64 Ki pixels = 256 KiB read + 192 KiB write keeps the L2 working
    // set warm while still giving rayon enough chunks to load-balance
    const CHUNK_PIXELS: usize = 64 * 1024;
    picture
        .rgba
        .par_chunks(CHUNK_PIXELS * 4)
        .zip(rgb.par_chunks_mut(CHUNK_PIXELS * 3))
        .for_each(|(src, dst)| {
            for (s, d) in src.chunks_exact(4).zip(dst.chunks_exact_mut(3)) {
                d[0] = s[0];
                d[1] = s[1];
                d[2] = s[2];
            }
        });
    write_png_streaming(
        picture.width,
        picture.height,
        compression,
        PngColor::Rgb,
        writer,
        |encoder| {
            encoder
                .write_image_rows(&rgb)
                .map_err(|e| anyhow!("mtpng write_image_rows: {e}"))
        },
    )
}

pub fn save_png(picture: &Picture, compression: Compression, path: &Path) -> Result<()> {
    let file = File::create(path)?;
    // matches Destination::open's capacity; smaller would chunk mtpng's
    // strip writes into multiple syscalls per strip
    write_png(
        picture,
        compression,
        BufWriter::with_capacity(256 * 1024, file),
    )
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
    compression: Compression,
    stdout_writer: W,
) -> Result<()> {
    match output {
        Some(Destination::File(path)) => save_png(picture, compression, path)?,
        Some(Destination::Stdout) => write_png(picture, compression, stdout_writer)?,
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
