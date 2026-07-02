use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow};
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
    /// file extension drives encoding inference -- see
    /// [`crate::cli::Encoding::from_extension`]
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
/// encoder's tuning knobs. derived from the cli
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

/// encode `picture` into `writer` using `settings.encoding`. PNG runs
/// through the mtpng path; the rest go through their per-format encoders
/// against the RGBA->RGB repack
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

/// shared bail message for the "feature not compiled in" encoder stubs.
/// dead when every feature is on (the default), hence `allow(dead_code)`
#[allow(dead_code)]
fn bail_feature_off<T>(format: &str, feature: &str) -> Result<T> {
    anyhow::bail!(
        "{format} not compiled in (this is a --no-default-features build). \
         install via the nix package, or rebuild with `cargo install yip \
         --features {feature}` (default features cover everything)"
    )
}

/// JPEG via mozjpeg. `Compress` has no streaming writer interface, so we
/// write the whole buffer to the caller's writer at the end. mozjpeg-sys
/// vendors and static-links libjpeg-mozjpeg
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

/// PNM/PPM (P6 binary pixmap): `"P6\n{w} {h}\n255\n"` plus raw RGB bytes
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

/// QOI via the `qoi` crate. quality is ignored -- QOI is lossless. the
/// crate has no streaming API, so we copy the encoded Vec into the
/// caller's writer at the end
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

/// WebP via libwebp (lossy at `quality`). copies the encoded bytes into
/// the caller's writer at the end. libwebp-sys vendors and static-links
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

/// AVIF via `ravif`. speed=4 splits the difference on rav1e's 1-10
/// speed-vs-quality scale (matching wayshot/grim); quality 1-100 maps
/// straight through to ravif's quality target
#[cfg(feature = "avif")]
fn encode_avif<W: Write>(
    rgb: &[u8],
    width: u32,
    height: u32,
    quality: u8,
    mut writer: W,
) -> Result<()> {
    // ravif wants &[rgb::Rgb<u8>]; our &[u8] has the same layout, so
    // cast the slice view without copying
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

/// JPEG-XL via jpegxl-rs (libjxl bindings; libjxl is a runtime system
/// dep wired through package.nix buildInputs and flake.nix
/// LD_LIBRARY_PATH). the builder's `jpeg_quality(0..=100)` runs libjxl's
/// own quality-to-distance conversion (`JxlEncoderDistanceFromQuality`),
/// so `-q` maps onto JXL's Butteraugli distance dial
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
    // matches Destination::open's capacity; smaller would split mtpng's
    // strip writes into multiple syscalls per strip
    write_image(
        picture,
        settings,
        BufWriter::with_capacity(256 * 1024, file),
    )
}

/// hand `picture` to the system clipboard. on linux this spawns a
/// detached `yip clipboard-serve` helper that owns the clipboard until
/// the next copy replaces it (wayland selections die with their owner,
/// so an in-process set would be cleared the moment yip exits), and
/// returns once the helper has taken the selection. elsewhere the OS
/// stores clipboard contents and a plain set suffices
pub fn copy_to_clipboard(picture: &Picture) -> Result<()> {
    #[cfg(target_os = "linux")]
    {
        spawn_clipboard_server(picture)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let mut clipboard =
            arboard::Clipboard::new().map_err(|e| anyhow!("clipboard init: {e}"))?;
        clipboard
            .set_image(arboard::ImageData {
                width: picture.width as usize,
                height: picture.height as usize,
                bytes: picture.rgba.as_slice().into(),
            })
            .map_err(|e| anyhow!("clipboard set_image: {e}"))?;
        Ok(())
    }
}

/// clipboard-serve stdin payload: width and height as LE u32, then
/// width*height*4 rgba bytes. private to the parent/helper pair; both
/// ends are always the same binary
#[cfg(target_os = "linux")]
fn write_clipboard_payload<W: Write>(writer: &mut W, picture: &Picture) -> Result<()> {
    writer.write_all(&picture.width.to_le_bytes())?;
    writer.write_all(&picture.height.to_le_bytes())?;
    writer.write_all(&picture.rgba)?;
    writer.flush()?;
    Ok(())
}

#[cfg(target_os = "linux")]
fn read_clipboard_payload<R: std::io::Read>(reader: &mut R) -> Result<Picture> {
    let mut header = [0u8; 4];
    reader.read_exact(&mut header)?;
    let width = u32::from_le_bytes(header);
    reader.read_exact(&mut header)?;
    let height = u32::from_le_bytes(header);
    let len = (width as usize)
        .checked_mul(height as usize)
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| anyhow!("clipboard payload dimensions overflow: {width}x{height}"))?;
    let mut rgba = vec![0u8; len];
    reader.read_exact(&mut rgba)?;
    Ok(Picture {
        rgba,
        width,
        height,
    })
}

/// spawn the detached `yip clipboard-serve` helper and pipe `picture` to
/// it, then block until the helper's readiness byte says the clipboard
/// selection is being served. reporting success any earlier would lie:
/// the helper PNG-encodes before it can take the selection, and for big
/// captures that gap is long enough for the user to paste stale content.
/// after the byte, the helper owns the clipboard until another process
/// takes the selection, the same lifecycle as wl-copy's forked server
#[cfg(target_os = "linux")]
fn spawn_clipboard_server(picture: &Picture) -> Result<()> {
    use std::process::{Command, Stdio};
    let exe = std::env::current_exe().context("resolving own binary for clipboard-serve")?;
    let mut child = Command::new(exe)
        .arg("clipboard-serve")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        // the helper outlives this process; there is nowhere for its
        // diagnostics to go once the launching terminal is gone
        .stderr(Stdio::null())
        .spawn()
        .context("spawning clipboard-serve helper")?;
    let mut stdin = child.stdin.take().expect("stdin was piped");
    write_clipboard_payload(&mut stdin, picture).context("handing image to clipboard-serve")?;
    drop(stdin);
    // EOF instead of the byte means the helper died before taking the
    // selection (no data-control protocol, encode failure); surface that
    // instead of printing a summary that claims the copy happened
    let mut ready = [0u8; 1];
    std::io::Read::read_exact(child.stdout.as_mut().expect("stdout was piped"), &mut ready)
        .context("clipboard-serve helper exited before taking the clipboard")?;
    // reap from a parked thread. the one-shot exits before the helper and
    // init adopts it, but the daemon lives on, and an unreaped helper
    // would sit as a zombie in its process table after every copy
    std::thread::spawn(move || {
        // exit status intentionally unobserved: once the helper serves the
        // clipboard there is no channel left to report its failures on
        let _ = child.wait();
    });
    Ok(())
}

/// body of the hidden `yip clipboard-serve` subcommand: read the payload
/// from stdin, PNG-encode it, take the clipboard selection, signal
/// readiness on stdout, then serve paste requests until another process
/// replaces the selection. same shape as wl-copy's default forked mode
#[cfg(target_os = "linux")]
pub fn clipboard_serve() -> Result<()> {
    use wl_clipboard_rs::copy::{MimeType, Options, Source};
    // detach from the launching session so signals aimed at that
    // terminal's jobs can't kill the clipboard later. a freshly spawned
    // child is never a process-group leader, so this can't fail
    unsafe { libc::setsid() };
    let picture = read_clipboard_payload(&mut std::io::stdin().lock())?;
    // encode here rather than letting a clipboard crate do it: the parent
    // blocks on the readiness byte, so encode time is the -c latency the
    // caller sees, and mtpng's parallel fast level beats the image
    // crate's single-threaded encoder by an order of magnitude
    let mut png = Vec::new();
    write_png(&picture, Compression::Fast, &mut png)?;
    drop(picture);
    let mut opts = Options::new();
    opts.foreground(true);
    let prepared = opts
        .prepare_copy(
            Source::Bytes(png.into_boxed_slice()),
            MimeType::Specific(String::from("image/png")),
        )
        .map_err(|e| anyhow!("clipboard prepare: {e}"))?;
    // the selection request is queued; serve()'s first dispatch flushes
    // it. signaling here leaves the same hair-width handoff wl-copy's
    // fork does, after the expensive part (the encode) is already done
    let mut stdout = std::io::stdout();
    stdout.write_all(b"r")?;
    stdout.flush()?;
    prepared
        .serve()
        .map_err(|e| anyhow!("clipboard serve: {e}"))?;
    Ok(())
}

/// write `picture`'s encoded bytes to `output` (file path or stdout).
/// clipboard handling is the caller's job. `stdout_writer` is only
/// consumed on `Destination::Stdout`: one-shot passes a locked stdout,
/// the daemon passes a `&mut Vec<u8>` so the bytes ride back through IPC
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

    #[cfg(target_os = "linux")]
    #[test]
    fn clipboard_payload_roundtrip() {
        // the parent/helper stdin protocol: a corrupted header or short
        // read would silently truncate the served image
        let pic = tiny_picture();
        let mut buf = Vec::new();
        write_clipboard_payload(&mut buf, &pic).unwrap();
        let out = read_clipboard_payload(&mut std::io::Cursor::new(buf)).unwrap();
        assert_eq!((out.width, out.height), (pic.width, pic.height));
        assert_eq!(out.rgba, pic.rgba);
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
