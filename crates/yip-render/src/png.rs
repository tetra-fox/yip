//! PNG encoding through mtpng

use std::io::Write;

use anyhow::{Context, Result, bail};
use mtpng::{ColorType, Header, encoder::Options};
use postcard_schema::Schema;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};

use yip_capture::Picture;

/// PNG compression level, one per level mtpng distinguishes
///
/// names mirror mtpng's enum
#[derive(Copy, Clone, Debug, Default, Serialize, Deserialize, Schema, clap::ValueEnum)]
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

/// PNG color type of an encoded image
///
/// `Rgb` saves ~25% bytes and is lossless only when every pixel is opaque,
/// which a stitch with gaps isn't (gaps have alpha 0). the big-stitch streaming
/// path always passes `Rgba`, since there the repack would land on the critical
/// path the parallel encode otherwise hides
#[derive(Copy, Clone, Debug)]
pub enum PngColor {
  Rgb,
  Rgba,
}

impl PngColor {
  const fn mtpng(self) -> ColorType {
    match self {
      Self::Rgb => ColorType::Truecolor,
      Self::Rgba => ColorType::TruecolorAlpha,
    }
  }
}

/// refuses sizes past PNG's limit of 2^31 - 1 pixels per side
///
/// PNG stores each side as a u32. mtpng doesn't enforce the limit. stitches
/// check it before rendering, so an oversized rect fails before any allocation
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
    .context("setting the PNG size")?;
  header
    .set_color(color.mtpng(), 8)
    .context("setting the PNG color type")?;
  Ok(header)
}

/// builds the mtpng encoder options
///
/// streaming emits one IDAT per compressed work unit. without it mtpng writes
/// one IDAT at the end, but a PNG chunk length is a u32, so a single IDAT caps
/// at 4 GiB - 1, which large stitches exceed
fn png_options(compression: Compression) -> Result<Options<'static>> {
  let mut options = Options::new();
  options
    .set_compression_level(compression.mtpng())
    .context("setting the PNG compression level")?;
  options
    .set_streaming(true)
    .context("enabling PNG streaming")?;
  Ok(options)
}

/// encodes a PNG whose pixel rows `write_body` emits
///
/// hands the writer back unflushed, for the caller to flush or commit.
///
/// writes the header, runs `write_body`, then finishes the stream. [`write_png`]
/// hands the full buffer in one `write_image_rows` call, and the streaming
/// stitch path hands one tile-row strip at a time
#[tracing::instrument(
  level = "debug",
  name = "png_encode",
  skip_all,
  fields(width = width, height = height, %compression, ?color)
)]
pub fn write_png_streaming<W, F>(
  width: u32,
  height: u32,
  compression: Compression,
  color: PngColor,
  writer: W,
  write_body: F,
) -> Result<W>
where
  W: Write,
  F: FnOnce(&mut mtpng::encoder::Encoder<'_, W>) -> Result<()>,
{
  let header = png_header(width, height, color)?;
  let options = png_options(compression)?;
  let mut encoder = mtpng::encoder::Encoder::new(writer, &options);
  encoder
    .write_header(&header)
    .context("writing the PNG header")?;
  write_body(&mut encoder)?;
  encoder.finish().context("finishing the PNG")
}

/// repacks `rgba` (4 bytes per pixel) into fresh RGB (3 bytes per pixel)
///
/// `None` when any pixel isn't fully opaque, since dropping its alpha would
/// change the image. rayon splits the repack across cores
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

/// encodes `picture` as PNG into `writer` and hands the writer back
///
/// RGB when every pixel is opaque, RGBA otherwise. the caller picks the writer
/// (file, stdout lock, in-memory `Vec<u8>` for the daemon's binary IPC payload)
pub fn write_png<W: Write>(picture: &Picture, compression: Compression, writer: W) -> Result<W> {
  let rgb = opaque_rgb(&picture.rgba);
  let (color, rows) = match &rgb {
    Some(rgb) => (PngColor::Rgb, rgb.as_slice()),
    None => (PngColor::Rgba, picture.rgba.as_slice()),
  };
  tracing::debug!(?color, "png color type chosen");
  write_png_streaming(
    picture.width,
    picture.height,
    compression,
    color,
    writer,
    |encoder| encoder.write_image_rows(rows).context("writing PNG rows"),
  )
}

#[cfg(test)]
mod tests {
  use super::*;

  /// 4x4 opaque RGBA with varying pixels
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

  /// offset of IHDR's color type byte
  ///
  /// 8 signature + 4 length + 4 "IHDR" + 4 width + 4 height + 1 bit depth
  const IHDR_COLOR_TYPE: usize = 25;

  #[test]
  fn opaque_picture_encodes_as_rgb() {
    let mut bytes = Vec::new();
    write_png(&tiny_picture(), Compression::Fast, &mut bytes).expect("a 4x4 picture encodes");
    assert_eq!(bytes[IHDR_COLOR_TYPE], 2);
  }

  #[test]
  fn transparent_pixel_keeps_alpha() {
    // a stitch gap: one pixel with alpha 0 among opaque ones
    let mut picture = tiny_picture();
    picture.rgba[3] = 0;
    let mut bytes = Vec::new();
    write_png(&picture, Compression::Fast, &mut bytes).expect("a 4x4 picture encodes");
    assert_eq!(bytes[IHDR_COLOR_TYPE], 6);
  }

  #[test]
  fn header_rejects_sides_past_png_limit() {
    assert!(png_header(1 << 31, 1, PngColor::Rgba).is_err());
    assert!(png_header(1, 1 << 31, PngColor::Rgba).is_err());
  }
}
