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
    /// resolve the user's CLI flags into the effective output destination:
    /// - `yip`             -> stdout (default, pipes-friendly)
    /// - `yip -o -`        -> stdout (explicit)
    /// - `yip -o foo.png`  -> file
    /// - `yip -c`          -> clipboard only (returns `None` here)
    /// - `yip -c -o -`     -> clipboard + stdout
    /// - `yip -c -o foo`   -> clipboard + file
    ///
    pub fn from_cli(cli: &Cli) -> Option<Self> {
        match (cli.output.as_deref(), cli.clipboard) {
            (Some(p), _) if p.as_os_str() == STDOUT_SENTINEL => Some(Self::Stdout),
            (Some(p), _) => Some(Self::File(p.to_path_buf())),
            (None, true) => None,
            (None, false) => Some(Self::Stdout),
        }
    }

    /// open a buffered writer for this destination. the BufWriter flushes
    /// on Drop. stdout takes the lock for the writer's lifetime so writes
    /// don't contend. 256 KiB capacity (vs the std 8 KiB default) cuts the
    /// syscall count on mtpng's strip-sized writes
    pub fn open(&self) -> Result<Box<dyn Write>> {
        let cap = 256 * 1024;
        match self {
            Self::File(path) => {
                let file =
                    File::create(path).map_err(|e| anyhow!("creating {}: {e}", path.display()))?;
                Ok(Box::new(BufWriter::with_capacity(cap, file)))
            }
            Self::Stdout => Ok(Box::new(BufWriter::with_capacity(
                cap,
                std::io::stdout().lock(),
            ))),
        }
    }
}

/// per-image color type. screenshots are opaque after compositing, so
/// dropping alpha (`Rgb`) is correctness-neutral and saves ~25% bytes.
/// the big-stitch streaming path passes `Rgba` instead: there the repack
/// would land on the critical path the parallel encode otherwise hides
#[derive(Copy, Clone)]
pub enum PngColor {
    Rgb,
    Rgba,
}

impl PngColor {
    const fn bytes_per_pixel(self) -> usize {
        match self {
            Self::Rgb => 3,
            Self::Rgba => 4,
        }
    }

    const fn mtpng(self) -> ColorType {
        match self {
            Self::Rgb => ColorType::Truecolor,
            Self::Rgba => ColorType::TruecolorAlpha,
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

/// project the cli's Compression onto mtpng's enum. isolated here so the
/// cli module doesn't import mtpng
const fn map_compression(c: Compression) -> mtpng::CompressionLevel {
    match c {
        Compression::Fast => mtpng::CompressionLevel::Fast,
        Compression::Default => mtpng::CompressionLevel::Default,
        Compression::High => mtpng::CompressionLevel::High,
    }
}

/// build encoder Options sized for the given image width.
///
/// - compression level: caller-chosen via `-l`, default `fast`.
/// - streaming: emit one IDAT per compressed work unit. without it mtpng
///   writes one IDAT at the end, but PNG chunk length is u32 so a single
///   IDAT caps at 4 GiB - 1, which large stitches exceed.
/// - chunk_size at least one filtered row (stride+1 bytes): mtpng splits
///   the image into chunk_size-byte chunks and assigns each a row range by
///   integer division. a row larger than chunk_size makes chunks_total
///   exceed height, leaving some chunks with a zero-row range that never
///   lands and a finish() that returns "Incomplete image input"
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

/// open an mtpng encoder, write the header, run `write_body` to emit the
/// pixel rows, then finish(). `write_png` hands the full buffer in one
/// `write_image_rows` call; the streaming stitch path hands one tile-row
/// strip at a time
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

/// repack `rgba` (4 bytes per pixel) into a fresh RGB buffer (3 bytes
/// per pixel), dropping alpha. screenshots are opaque after compositing,
/// so dropping alpha is correctness-neutral and saves a quarter of the
/// bytes the encoder compresses. rayon splits the repack across cores
fn rgba_to_rgb(rgba: &[u8]) -> Vec<u8> {
    let pixels = rgba.len() / 4;
    let mut rgb = vec![0u8; pixels * 3];
    // each rayon task handles a contiguous span. 64 Ki pixels = 256 KiB
    // read + 192 KiB write keeps the L2 set warm while giving rayon
    // enough chunks to load-balance
    const CHUNK_PIXELS: usize = 64 * 1024;
    rgba.par_chunks(CHUNK_PIXELS * 4)
        .zip(rgb.par_chunks_mut(CHUNK_PIXELS * 3))
        .for_each(|(src, dst)| {
            for (s, d) in src.as_chunks::<4>().0.iter().zip(dst.as_chunks_mut::<3>().0) {
                d[0] = s[0];
                d[1] = s[1];
                d[2] = s[2];
            }
        });
    rgb
}

/// encode `picture` as PNG into `writer`. caller picks the writer (file,
/// stdout lock, in-memory `Vec<u8>` for the daemon's binary IPC payload)
pub fn write_png<W: Write>(picture: &Picture, compression: Compression, writer: W) -> Result<()> {
    let rgb = rgba_to_rgb(&picture.rgba);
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

/// encode `picture` as PNG into `writer` through the mtpng path
pub fn write_image<W: Write>(picture: &Picture, compression: Compression, writer: W) -> Result<()> {
    write_png(picture, compression, writer)
}

pub fn save_image(picture: &Picture, compression: Compression, path: &Path) -> Result<()> {
    let file = File::create(path)?;
    // matches Destination::open's capacity; smaller would split mtpng's
    // strip writes into multiple syscalls per strip
    write_image(
        picture,
        compression,
        BufWriter::with_capacity(256 * 1024, file),
    )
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

#[cfg(test)]
mod tests {
    use super::*;

    /// 4x4 RGBA, opaque, varying so each encoder has actual data to work
    /// with. tiny on purpose -- this catches "encoder wired up wrong"
    /// regressions without spending real cpu
    fn tiny_picture() -> Picture {
        let mut rgba = Vec::with_capacity(4 * 4 * 4);
        for y in 0..4u8 {
            for x in 0..4u8 {
                rgba.extend_from_slice(&[x * 60, y * 60, (x + y) * 30, 255]);
            }
        }
        Picture {
            rgba,
            width: 4,
            height: 4,
        }
    }

    #[test]
    fn png_encodes_with_png_magic() {
        let mut bytes = Vec::new();
        write_image(&tiny_picture(), Compression::Fast, &mut bytes).expect("encode");
        assert_eq!(
            &bytes[..8],
            &[0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n']
        );
    }
}
