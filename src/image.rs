use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

use anyhow::{Result, anyhow};
use mtpng::{ColorType, Header, encoder::Options};
use rayon::prelude::*;

use crate::cli::{Cli, Compression, Encoding, STDOUT_SENTINEL};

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

impl Destination {
    pub fn display(&self) -> String {
        match self {
            Destination::Stdout => "<stdout>".to_string(),
            Destination::File(p) => p.display().to_string(),
        }
    }

    /// resolve the user's CLI flags into the effective output destination:
    /// - `yip`             -> stdout (default, pipes-friendly)
    /// - `yip -o -`        -> stdout (explicit)
    /// - `yip -o foo.png`  -> file
    /// - `yip -c`          -> clipboard only (returns `None` here)
    /// - `yip -c -o -`     -> clipboard + stdout
    /// - `yip -c -o foo`   -> clipboard + file
    ///
    /// file extension drives encoding inference -- see
    /// [`crate::cli::Encoding::from_extension`]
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

/// per-image color type. truecolor (RGB, no alpha) is the right choice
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

/// repack `rgba` (4 bytes per pixel) into a fresh RGB buffer (3 bytes
/// per pixel), dropping alpha. screenshots are always opaque after
/// compositing (compositors deliver xrgb8888 with X bits == 0xff), so
/// dropping alpha is correctness-neutral and saves a quarter of the
/// bytes the encoder has to compress. on a single thread the repack is
/// ~12 ms for 3x4k and lands on the critical path before the encode
/// can start; rayon splits it across cores so the wall cost drops to
/// ~2 ms
fn rgba_to_rgb(rgba: &[u8]) -> Vec<u8> {
    let pixels = rgba.len() / 4;
    let mut rgb = vec![0u8; pixels * 3];
    // chunk size in pixels. each rayon task handles a contiguous span;
    // 64 Ki pixels = 256 KiB read + 192 KiB write keeps the L2 working
    // set warm while still giving rayon enough chunks to load-balance
    const CHUNK_PIXELS: usize = 64 * 1024;
    rgba.par_chunks(CHUNK_PIXELS * 4)
        .zip(rgb.par_chunks_mut(CHUNK_PIXELS * 3))
        .for_each(|(src, dst)| {
            for (s, d) in src.chunks_exact(4).zip(dst.chunks_exact_mut(3)) {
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

/// settings the buffered-encode path needs: which encoder, plus that
/// encoder's tuning knob. derived once from the cli; the daemon
/// receives the cli on the wire so the same struct serializes its way
/// across the IPC boundary
#[derive(Copy, Clone, Debug)]
pub struct EncodeSettings {
    pub encoding: Encoding,
    pub compression: Compression,
    pub quality: u8,
}

impl EncodeSettings {
    pub fn from_cli(cli: &Cli) -> Self {
        Self {
            encoding: cli.effective_encoding(),
            compression: cli.compression,
            quality: cli.effective_quality(),
        }
    }
}

/// encode `picture` into `writer` using the encoder named by
/// `settings.encoding`. PNG runs through the existing mtpng path; the
/// rest go through the `image` crate's per-format encoders against the
/// RGBA->RGB repack
pub fn write_image<W: Write>(picture: &Picture, settings: EncodeSettings, writer: W) -> Result<()> {
    if settings.encoding == Encoding::Png {
        return write_png(picture, settings.compression, writer);
    }
    let rgb = rgba_to_rgb(&picture.rgba);
    encode_buffered(
        &rgb,
        picture.width,
        picture.height,
        settings.encoding,
        settings.quality,
        writer,
    )
}

fn encode_buffered<W: Write>(
    rgb: &[u8],
    width: u32,
    height: u32,
    encoding: Encoding,
    quality: u8,
    writer: W,
) -> Result<()> {
    match encoding {
        Encoding::Jpeg => encode_jpeg(rgb, width, height, quality, writer),
        Encoding::Pnm => encode_pnm(rgb, width, height, writer),
        Encoding::Qoi => encode_qoi(rgb, width, height, writer),
        Encoding::Webp => encode_webp(rgb, width, height, quality, writer),
        Encoding::Avif => encode_avif(rgb, width, height, quality, writer),
        Encoding::Jxl => encode_jxl(rgb, width, height, quality, writer),
        Encoding::Png => unreachable!("png dispatched above write_image's match"),
    }
}

/// shared bail message for every "feature not compiled in" stub. used
/// by encode_jpeg / encode_pnm / encode_qoi / encode_webp /
/// encode_avif / encode_jxl when their respective cargo feature is
/// off. dead when every feature is enabled (default config), which is
/// why `allow(dead_code)` -- the function exists for the slim-build
/// cases where at least one feature is off
#[allow(dead_code)]
fn bail_feature_off<T>(format: &str, feature: &str) -> Result<T> {
    anyhow::bail!(
        "{format} not compiled in (this is a --no-default-features build). \
         install via the nix package, or rebuild with `cargo install yip \
         --features {feature}` (default features cover everything)"
    )
}

/// JPEG via mozjpeg. mozjpeg's safe-rust `Compress` writes the entire
/// JPEG to its internal buffer (no streaming writer interface), so we
/// hand the bytes to the caller's writer once at the end. mozjpeg-sys
/// vendors libjpeg-mozjpeg and static-links the result
#[cfg(feature = "jpeg")]
fn encode_jpeg<W: Write>(
    rgb: &[u8],
    width: u32,
    height: u32,
    quality: u8,
    mut writer: W,
) -> Result<()> {
    let mut compress = mozjpeg::Compress::new(mozjpeg::ColorSpace::JCS_RGB);
    compress.set_size(width as usize, height as usize);
    compress.set_quality(quality as f32);
    let mut started = compress
        .start_compress(Vec::with_capacity((width as usize) * (height as usize)))
        .map_err(|e| anyhow!("mozjpeg start_compress: {e}"))?;
    started
        .write_scanlines(rgb)
        .map_err(|e| anyhow!("mozjpeg write_scanlines: {e}"))?;
    let buf = started
        .finish()
        .map_err(|e| anyhow!("mozjpeg finish: {e}"))?;
    writer.write_all(&buf)?;
    Ok(())
}

#[cfg(not(feature = "jpeg"))]
fn encode_jpeg<W: Write>(
    _rgb: &[u8],
    _width: u32,
    _height: u32,
    _quality: u8,
    _writer: W,
) -> Result<()> {
    bail_feature_off("JPEG", "jpeg")
}

/// PNM/PPM (P6 binary pixmap). format is `"P6\n{w} {h}\n255\n"` plus
/// raw RGB bytes. simple enough to write inline rather than pull in a
/// crate just for this
#[cfg(feature = "pnm")]
fn encode_pnm<W: Write>(rgb: &[u8], width: u32, height: u32, mut writer: W) -> Result<()> {
    write!(writer, "P6\n{width} {height}\n255\n")?;
    writer.write_all(rgb)?;
    Ok(())
}

#[cfg(not(feature = "pnm"))]
fn encode_pnm<W: Write>(_rgb: &[u8], _w: u32, _h: u32, _writer: W) -> Result<()> {
    bail_feature_off("PNM", "pnm")
}

/// QOI via the `qoi` crate. quality is ignored -- QOI is lossless and
/// has no compression dial. the crate writes the full QOI byte stream
/// into an owned Vec which we copy into the caller's writer at the
/// end (no streaming API exists upstream)
#[cfg(feature = "qoi")]
fn encode_qoi<W: Write>(rgb: &[u8], width: u32, height: u32, mut writer: W) -> Result<()> {
    let encoded = qoi::encode_to_vec(rgb, width, height).map_err(|e| anyhow!("qoi encode: {e}"))?;
    writer.write_all(&encoded)?;
    Ok(())
}

#[cfg(not(feature = "qoi"))]
fn encode_qoi<W: Write>(_rgb: &[u8], _w: u32, _h: u32, _writer: W) -> Result<()> {
    bail_feature_off("QOI", "qoi")
}

/// WebP via libwebp (lossy at `quality`). `webp::Encoder` returns a
/// `WebPMemory` owning the encoded bytes; we copy them into the
/// caller's writer at the end. libwebp-sys vendors + static-links
#[cfg(feature = "webp")]
fn encode_webp<W: Write>(
    rgb: &[u8],
    width: u32,
    height: u32,
    quality: u8,
    mut writer: W,
) -> Result<()> {
    let encoded = webp::Encoder::from_rgb(rgb, width, height).encode(quality as f32);
    writer.write_all(&encoded)?;
    Ok(())
}

#[cfg(not(feature = "webp"))]
fn encode_webp<W: Write>(
    _rgb: &[u8],
    _width: u32,
    _height: u32,
    _quality: u8,
    _writer: W,
) -> Result<()> {
    bail_feature_off("WebP", "webp")
}

/// AVIF via `ravif`. wraps the RGB byte buffer in a borrowed `Img`
/// view (no copy), runs the encoder, and hands the resulting bytes to
/// the caller's writer. speed=4 is the dial wayshot and grim picked,
/// splitting the difference on rav1e's 1-10 speed-vs-quality scale;
/// quality 1-100 maps straight through to ravif's internal quality
/// target
#[cfg(feature = "avif")]
fn encode_avif<W: Write>(
    rgb: &[u8],
    width: u32,
    height: u32,
    quality: u8,
    mut writer: W,
) -> Result<()> {
    // ravif wants RGB pixels as &[rgb::Rgb<u8>]. our buffer is &[u8]
    // with three bytes per pixel laid out the same way, so we
    // bytemuck-cast through a slice view without copying
    let rgb_pixels: &[rgb::Rgb<u8>] = bytemuck::cast_slice(rgb);
    let img = ravif::Img::new(rgb_pixels, width as usize, height as usize);
    let encoded = ravif::Encoder::new()
        .with_quality(quality as f32)
        .with_speed(4)
        .encode_rgb(img)
        .map_err(|e| anyhow!("avif encode: {e}"))?;
    writer.write_all(&encoded.avif_file)?;
    Ok(())
}

#[cfg(not(feature = "avif"))]
fn encode_avif<W: Write>(
    _rgb: &[u8],
    _width: u32,
    _height: u32,
    _quality: u8,
    _writer: W,
) -> Result<()> {
    bail_feature_off("AVIF", "avif")
}

/// JPEG-XL via jpegxl-rs (libjxl bindings -- libjxl is a runtime
/// system dep, wired through package.nix buildInputs and flake.nix
/// LD_LIBRARY_PATH). JXL's main quality dial is "distance"
/// (Butteraugli), where 0.0 is mathematically lossless, 1.0 is
/// visually lossless, and up to ~15.0 trades quality for size. the
/// builder's `jpeg_quality(0..=100)` runs libjxl's own
/// quality-to-distance conversion (`JxlEncoderDistanceFromQuality`)
/// so the user's `-q` lands wherever libjxl thinks it should
#[cfg(feature = "jxl")]
fn encode_jxl<W: Write>(
    rgb: &[u8],
    width: u32,
    height: u32,
    quality: u8,
    mut writer: W,
) -> Result<()> {
    let mut encoder = jpegxl_rs::encoder_builder()
        .jpeg_quality(quality as f32)
        .build()
        .map_err(|e| anyhow!("jxl encoder build: {e}"))?;
    let buf = encoder
        .encode::<u8, u8>(rgb, width, height)
        .map_err(|e| anyhow!("jxl encode: {e}"))?;
    writer.write_all(&buf.data)?;
    Ok(())
}

#[cfg(not(feature = "jxl"))]
fn encode_jxl<W: Write>(
    _rgb: &[u8],
    _width: u32,
    _height: u32,
    _quality: u8,
    _writer: W,
) -> Result<()> {
    bail_feature_off("JPEG-XL", "jxl")
}

pub fn save_image(picture: &Picture, settings: EncodeSettings, path: &Path) -> Result<()> {
    let file = File::create(path)?;
    // matches Destination::open's capacity; smaller would chunk mtpng's
    // strip writes into multiple syscalls per strip
    write_image(
        picture,
        settings,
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

/// write `picture`'s encoded bytes to `output` (file path or stdout).
/// clipboard handling is the caller's job: the one-shot path follows up
/// with [`copy_to_clipboard`]; the daemon uses its warmed handle via
/// [`set_clipboard_image`]. `stdout_writer` is only consumed on
/// `Destination::Stdout` -- one-shot passes a locked stdout, the daemon
/// passes a `&mut Vec<u8>` so the bytes can ride back through IPC
pub fn write_outputs<W: Write>(
    picture: &Picture,
    output: Option<&Destination>,
    settings: EncodeSettings,
    stdout_writer: W,
) -> Result<()> {
    match output {
        Some(Destination::File(path)) => save_image(picture, settings, path)?,
        Some(Destination::Stdout) => write_image(picture, settings, stdout_writer)?,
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

    fn encode_to_vec(picture: &Picture, encoding: Encoding) -> Vec<u8> {
        let mut out = Vec::new();
        write_image(
            picture,
            EncodeSettings {
                encoding,
                compression: Compression::Fast,
                quality: 90,
            },
            &mut out,
        )
        .expect("encode");
        out
    }

    #[allow(dead_code)]
    fn assert_feature_off_error(encoding: Encoding) {
        let pic = tiny_picture();
        let mut out = Vec::new();
        let err = write_image(
            &pic,
            EncodeSettings {
                encoding,
                compression: Compression::Fast,
                quality: 90,
            },
            &mut out,
        )
        .expect_err("expected error with feature off");
        assert!(err.to_string().contains("not compiled in"), "got: {err}");
    }

    #[test]
    fn png_encodes_with_png_magic() {
        let bytes = encode_to_vec(&tiny_picture(), Encoding::Png);
        assert_eq!(
            &bytes[..8],
            &[0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n']
        );
    }

    #[cfg(feature = "jpeg")]
    #[test]
    fn jpeg_encodes_with_soi_marker() {
        // SOI is two bytes: 0xFF 0xD8
        let bytes = encode_to_vec(&tiny_picture(), Encoding::Jpeg);
        assert_eq!(&bytes[..2], &[0xFF, 0xD8]);
    }

    #[cfg(not(feature = "jpeg"))]
    #[test]
    fn jpeg_without_feature_bails() {
        assert_feature_off_error(Encoding::Jpeg);
    }

    #[cfg(feature = "pnm")]
    #[test]
    fn pnm_encodes_with_p6_magic() {
        let bytes = encode_to_vec(&tiny_picture(), Encoding::Pnm);
        assert_eq!(&bytes[..3], b"P6\n");
    }

    #[cfg(not(feature = "pnm"))]
    #[test]
    fn pnm_without_feature_bails() {
        assert_feature_off_error(Encoding::Pnm);
    }

    #[cfg(feature = "qoi")]
    #[test]
    fn qoi_encodes_with_qoif_magic() {
        let bytes = encode_to_vec(&tiny_picture(), Encoding::Qoi);
        assert_eq!(&bytes[..4], b"qoif");
    }

    #[cfg(not(feature = "qoi"))]
    #[test]
    fn qoi_without_feature_bails() {
        assert_feature_off_error(Encoding::Qoi);
    }

    #[cfg(feature = "webp")]
    #[test]
    fn webp_encodes_with_riff_webp_magic() {
        let bytes = encode_to_vec(&tiny_picture(), Encoding::Webp);
        assert_eq!(&bytes[..4], b"RIFF");
        assert_eq!(&bytes[8..12], b"WEBP");
    }

    #[cfg(not(feature = "webp"))]
    #[test]
    fn webp_without_feature_bails() {
        assert_feature_off_error(Encoding::Webp);
    }

    #[cfg(feature = "avif")]
    #[test]
    fn avif_encodes_with_ftyp_avif_brand() {
        // AVIF is an HEIF brand; the file starts with an ISOBMFF
        // `ftyp` box. bytes 4..8 are "ftyp", major brand at 8..12 is "avif"
        let bytes = encode_to_vec(&tiny_picture(), Encoding::Avif);
        assert_eq!(&bytes[4..8], b"ftyp");
        assert_eq!(&bytes[8..12], b"avif");
    }

    #[cfg(not(feature = "avif"))]
    #[test]
    fn avif_without_feature_bails() {
        assert_feature_off_error(Encoding::Avif);
    }

    #[cfg(feature = "jxl")]
    #[test]
    fn jxl_encodes_with_jxl_signature() {
        // JPEG-XL "naked codestream" starts with FF 0A. JXL inside an
        // ISOBMFF container starts with 0x00 0x00 0x00 0x0C 'J' 'X' 'L'
        // ' '. accept either
        let bytes = encode_to_vec(&tiny_picture(), Encoding::Jxl);
        let codestream = bytes.starts_with(&[0xFF, 0x0A]);
        let container = bytes.starts_with(&[0x00, 0x00, 0x00, 0x0C, b'J', b'X', b'L', b' ']);
        assert!(
            codestream || container,
            "unexpected JXL prefix: {:?}",
            &bytes[..16.min(bytes.len())]
        );
    }

    #[cfg(not(feature = "jxl"))]
    #[test]
    fn jxl_without_feature_bails() {
        let pic = tiny_picture();
        let mut out = Vec::new();
        let err = write_image(
            &pic,
            EncodeSettings {
                encoding: Encoding::Jxl,
                compression: Compression::Fast,
                quality: 90,
            },
            &mut out,
        )
        .expect_err("expected error without jxl feature");
        assert!(err.to_string().contains("not compiled in"), "got: {err}");
    }
}
