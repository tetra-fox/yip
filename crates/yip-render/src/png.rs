//! PNG encoding through mtpng

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;

use anyhow::{Result, anyhow, bail};
use mtpng::{ColorType, Header, encoder::Options};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};

use yip_capture::Picture;

/// PNG compression level, exposing exactly the three buckets mtpng can
/// actually distinguish. names mirror mtpng's enum
#[derive(Copy, Clone, Debug, Default, Serialize, Deserialize, clap::ValueEnum)]
pub enum Compression {
  /// fastest encode, ~15% larger files than `default` (zlib level 1)
  #[default]
  Fast,
  /// zlib's default balance (level 6). ~3x slower encode than `fast`
  Default,
  /// smallest files, ~5-10x slower than `fast` (zlib level 9)
  High,
}

impl std::fmt::Display for Compression {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.write_str(match self {
      Self::Fast => "fast",
      Self::Default => "default",
      Self::High => "high",
    })
  }
}

impl Compression {
  const fn mtpng(self) -> mtpng::CompressionLevel {
    match self {
      Self::Fast => mtpng::CompressionLevel::Fast,
      Self::Default => mtpng::CompressionLevel::Default,
      Self::High => mtpng::CompressionLevel::High,
    }
  }
}

/// per-image color type. `Rgb` saves ~25% bytes and is lossless only
/// when every pixel is opaque, which a stitch with gaps isn't (gaps have
/// alpha 0). the big-stitch streaming path always passes `Rgba`: there
/// the repack would land on the critical path the parallel encode
/// otherwise hides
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

/// PNG stores each side as a u32 but caps it at 2^31 - 1, a limit mtpng
/// doesn't enforce. stitches check it before rendering, so an oversized
/// rect fails before any allocation
pub(crate) fn ensure_encodable(width: u32, height: u32) -> Result<()> {
  const MAX_SIDE: u32 = i32::MAX as u32;
  if width > MAX_SIDE || height > MAX_SIDE {
    bail!("{width}x{height} is larger than PNG allows ({MAX_SIDE} pixels per side)");
  }
  Ok(())
}

fn png_header(width: u32, height: u32, color: PngColor) -> Result<Header> {
  ensure_encodable(width, height)?;
  let mut header = Header::new();
  header
    .set_size(width, height)
    .map_err(|e| anyhow!("mtpng header size: {e}"))?;
  header
    .set_color(color.mtpng(), 8)
    .map_err(|e| anyhow!("mtpng header color: {e}"))?;
  Ok(header)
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
    .set_compression_level(compression.mtpng())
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
/// per pixel), or `None` when any pixel isn't fully opaque, since
/// dropping its alpha would change the image. rayon splits the repack
/// across cores
fn opaque_rgb(rgba: &[u8]) -> Option<Vec<u8>> {
  let pixels = rgba.len() / 4;
  let mut rgb = vec![0u8; pixels * 3];
  // each rayon task handles a contiguous span. 64 Ki pixels = 256 KiB
  // read + 192 KiB write keeps the L2 set warm while giving rayon
  // enough chunks to load-balance
  const CHUNK_PIXELS: usize = 64 * 1024;
  let opaque = rgba
    .par_chunks(CHUNK_PIXELS * 4)
    .zip(rgb.par_chunks_mut(CHUNK_PIXELS * 3))
    .all(|(src, dst)| {
      let mut opaque = true;
      for (s, d) in src
        .as_chunks::<4>()
        .0
        .iter()
        .zip(dst.as_chunks_mut::<3>().0)
      {
        d[0] = s[0];
        d[1] = s[1];
        d[2] = s[2];
        opaque &= s[3] == u8::MAX;
      }
      opaque
    });
  opaque.then_some(rgb)
}

/// encode `picture` as PNG into `writer`, as RGB when every pixel is
/// opaque and RGBA otherwise. caller picks the writer (file, stdout lock,
/// in-memory `Vec<u8>` for the daemon's binary IPC payload)
pub fn write_png<W: Write>(picture: &Picture, compression: Compression, writer: W) -> Result<()> {
  let rgb = opaque_rgb(&picture.rgba);
  let (color, rows) = match &rgb {
    Some(rgb) => (PngColor::Rgb, rgb.as_slice()),
    None => (PngColor::Rgba, picture.rgba.as_slice()),
  };
  write_png_streaming(
    picture.width,
    picture.height,
    compression,
    color,
    writer,
    |encoder| {
      encoder
        .write_image_rows(rows)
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

  /// IHDR's color type byte: 8 signature + 4 length + 4 "IHDR" + 4 width
  /// + 4 height + 1 bit depth
  const IHDR_COLOR_TYPE: usize = 25;

  #[test]
  fn opaque_picture_encodes_as_rgb() {
    let mut bytes = Vec::new();
    write_png(&tiny_picture(), Compression::Fast, &mut bytes).expect("encode");
    assert_eq!(bytes[IHDR_COLOR_TYPE], 2);
  }

  #[test]
  fn transparent_pixel_keeps_alpha() {
    // a stitch gap: one pixel with alpha 0 among opaque ones
    let mut picture = tiny_picture();
    picture.rgba[3] = 0;
    let mut bytes = Vec::new();
    write_png(&picture, Compression::Fast, &mut bytes).expect("encode");
    assert_eq!(bytes[IHDR_COLOR_TYPE], 6);
  }

  #[test]
  fn header_rejects_sides_past_png_limit() {
    assert!(png_header(1 << 31, 1, PngColor::Rgba).is_err());
    assert!(png_header(1, 1 << 31, PngColor::Rgba).is_err());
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
