//! shm (`wl_shm`) capture path
//!
//! allocates a CPU-side shm pool per session, asks the compositor to memcpy
//! frames into it, then converts each session's buffer to RGBA on a rayon
//! pool. slower than dmabuf (forces a GPU->CPU readback in the compositor)
//! but works on every compositor that implements `ext-image-copy-capture-v1`
//! and needs no driver bits

use anyhow::{Context, Result, bail};
use drm_fourcc::DrmFourcc;
use rayon::prelude::*;
use smithay_client_toolkit::shm::raw::RawPool;
use wayland_client::{
  EventQueue,
  protocol::{wl_buffer, wl_shm},
};
use wayland_protocols::ext::image_copy_capture::v1::client::ext_image_copy_capture_frame_v1::ExtImageCopyCaptureFrameV1;

use crate::dmabuf::FOURCC_PREFERENCE;
use crate::{BufferTransform, Picture};

use super::{Bindings, CaptureSession, ExtCapture, State, WaylandOutput, cursor_opts, wait};

impl Bindings {
  /// captures every passed output over shm in parallel
  ///
  /// creates all sessions up front, kicks off all frames together, and waits
  /// for every ready event before teardown. multi-monitor wall time is
  /// roughly `max(per-monitor)` rather than the sum
  pub(crate) fn capture_outputs_shm(
    &self,
    ext: &ExtCapture,
    outputs: &[WaylandOutput],
    event_queue: &mut EventQueue<State>,
    state: &mut State,
    include_cursor: bool,
  ) -> Result<Vec<Picture>> {
    let opts = cursor_opts(include_cursor);
    let sessions = ext.open_output_sessions(outputs, opts, &self.qh, state);
    self.drive_shm_capture(sessions, event_queue, state)
  }

  /// runs the capture and decode loop on opened sessions
  ///
  /// shared by the output and window paths
  ///
  /// teardown runs on every exit path: the daemon keeps this connection
  /// alive and session ids repeat request to request, so a leaked session
  /// proxy from a failed capture would keep delivering events keyed by the
  /// same id and corrupt the next request
  pub(super) fn drive_shm_capture(
    &self,
    sessions: Vec<CaptureSession>,
    event_queue: &mut EventQueue<State>,
    state: &mut State,
  ) -> Result<Vec<Picture>> {
    let mut per_capture: Vec<PerShmCapture> = Vec::with_capacity(sessions.len());
    let result = self.shm_capture_inner(&sessions, event_queue, state, &mut per_capture);

    // tear down in dependency order, then a single roundtrip so the
    // compositor finishes cleanup before the next capture. without it,
    // sequential captures from the same client return empty buffers for
    // every output after the first (Hyprland)
    for p in per_capture {
      p.frame.destroy();
      p.buffer.destroy();
      // the pool destroys itself as `p` drops, after its buffer
    }
    for (_, _, session) in &sessions {
      session.destroy();
    }
    for (_, source, _) in &sessions {
      source.destroy();
    }
    let roundtrip = State::settle(event_queue, state, result.as_ref().err());
    state.sessions.clear();

    // capture error wins over a teardown roundtrip error
    let frames = result?;
    roundtrip?;
    Ok(frames)
  }

  fn shm_capture_inner(
    &self,
    sessions: &[CaptureSession],
    event_queue: &mut EventQueue<State>,
    state: &mut State,
    per_capture: &mut Vec<PerShmCapture>,
  ) -> Result<Vec<Picture>> {
    // wait until every session has reported BufferSize / ShmFormat / Done
    wait::wait_for(
      event_queue,
      state,
      "describe its capture buffers",
      |state| {
        sessions.iter().all(|(id, _, _)| {
          let s = &state.sessions[id];
          s.done || s.failed.is_some()
        })
      },
    )?;
    for (id, _, _) in sessions {
      if let Some(reason) = state.sessions[id].failed {
        bail!("session {id} failed during negotiation: {reason:?}");
      }
    }

    for (id, _source, session) in sessions {
      let s = &state.sessions[id];
      let format = pick_format(&s.formats)
        .context("compositor offered no supported shm format (need an 8888 or 888 RGB format)")?;
      let width = s.width;
      let height = s.height;
      let stride = layout(format)
        .expect("pick_format returns only decodable formats")
        .bytes_per_pixel()
        .checked_mul(width)
        .with_context(|| format!("session {id}'s {width} pixel rows overflow a stride"))?;
      let size = pool_size(width, height, stride, format)
        .with_context(|| format!("session {id}'s announced buffer"))?;
      tracing::debug!(session = id, width, height, ?format, "shm buffer picked");

      // the compositor writes the pool only between capture() and ready,
      // and it is read only after every frame is ready
      let mut pool = RawPool::new(size, &state.shm).context("creating the shm pool")?;
      let buffer = pool.create_buffer(
        0,
        width as i32,
        height as i32,
        stride as i32,
        format,
        (),
        &self.qh,
      );
      let frame = session.create_frame(&self.qh, *id);
      frame.attach_buffer(&buffer);
      frame.damage_buffer(0, 0, width as i32, height as i32);
      frame.capture();

      per_capture.push(PerShmCapture {
        id: *id,
        width,
        height,
        stride,
        format,
        pool,
        buffer,
        frame,
      });
    }

    wait::wait_for(event_queue, state, "deliver the captured frame", |state| {
      per_capture.iter().all(|p| {
        let s = &state.sessions[&p.id];
        s.ready || s.failed.is_some()
      })
    })?;

    // pre-check failures serially so we can bail with the right session
    // id, then decode in parallel on rayon's pool. per_capture is built
    // in `sessions` order, so results come back in the caller's order
    let transforms: Vec<BufferTransform> = per_capture
      .iter()
      .map(|p| {
        let s = &state.sessions[&p.id];
        if let Some(reason) = s.failed {
          bail!("capture for session {} failed: {reason:?}", p.id);
        }
        Ok(s.buffer_transform())
      })
      .collect::<Result<_>>()?;

    let _decode = tracing::debug_span!("shm_decode", sessions = per_capture.len()).entered();
    per_capture
      .par_iter_mut()
      .zip(transforms.par_iter())
      .map(|(p, &transform)| {
        decode_to_rgba(
          p.pool.mmap(),
          p.width,
          p.height,
          p.stride,
          p.format,
          transform,
        )
      })
      .collect::<Result<Vec<_>>>()
  }
}

/// one session's in-flight shm capture, an output or a window
///
/// holds the wl proxies plus the mapped pool the compositor writes into.
/// held in a caller-owned vec so `drive_shm_capture` can destroy the proxies
/// even when the inner loop errors mid-flight
struct PerShmCapture {
  id: u32,
  width: u32,
  height: u32,
  stride: u32,
  format: wl_shm::Format,
  pool: RawPool,
  buffer: wl_buffer::WlBuffer,
  frame: ExtImageCopyCaptureFrameV1,
}

/// the 8888 formats first since every path shares them, then the 24bpp ones
/// some drivers (NVIDIA on wlroots) offer alone
fn pick_format(offered: &[wl_shm::Format]) -> Option<wl_shm::Format> {
  FOURCC_PREFERENCE
    .into_iter()
    .map(shm_format)
    .chain([wl_shm::Format::Bgr888, wl_shm::Format::Rgb888])
    .find(|p| offered.contains(p))
}

/// returns wl_shm's code for a drm fourcc
///
/// wl_shm reserves 0 and 1 for argb8888 and xrgb8888, every other code is
/// the fourcc itself
pub(super) fn shm_format(fourcc: u32) -> wl_shm::Format {
  let code = match DrmFourcc::try_from(fourcc) {
    Ok(DrmFourcc::Argb8888) => 0,
    Ok(DrmFourcc::Xrgb8888) => 1,
    _ => fourcc,
  };
  wl_shm::Format::try_from(code).expect("FOURCC_PREFERENCE holds only wl_shm formats")
}

/// converts a shm buffer to on-screen RGBA
///
/// the buffer is the compositor's. decoding undoes `transform`, so the RGBA
/// is the image as it shows on screen
pub(super) fn decode_to_rgba(
  data: &[u8],
  width: u32,
  height: u32,
  stride: u32,
  format: wl_shm::Format,
  transform: BufferTransform,
) -> Result<Picture> {
  let m = transform.mapping();
  // a bare y-mirror only reorders rows, which the row decode does for free
  if !m.swap_axes && !m.mirror_x {
    let rgba = decode_rows(data, width, height, stride, format, m.mirror_y)?;
    return Ok(Picture {
      rgba,
      width,
      height,
    });
  }
  let buffer = decode_rows(data, width, height, stride, format, false)?;
  let buffer_px = buffer.as_chunks::<4>().0;
  let (sw, sh) = transform.screen_size((width, height));
  let mut rgba = vec![0u8; buffer.len()];
  for (i, d) in rgba.as_chunks_mut::<4>().0.iter_mut().enumerate() {
    let (x, y) = (i as u32 % sw, i as u32 / sw);
    let (bx, by) = transform.buffer_pixel(x, y, (width, height));
    *d = buffer_px[(by * width + bx) as usize];
  }
  Ok(Picture {
    rgba,
    width: sw,
    height: sh,
  })
}

/// decodes the on-screen rect `region` of a whole-output shm buffer to RGBA
///
/// `region` is `(x, y, w, h)` in on-screen pixels and must lie on screen.
/// only the buffer rows and columns under it are read, so a small region of
/// a large output stays cheap
pub fn decode_region(
  data: &[u8],
  buffer_size: (u32, u32),
  stride: u32,
  format: wl_shm::Format,
  transform: BufferTransform,
  (x, y, w, h): (u32, u32, u32, u32),
) -> Result<Vec<u8>> {
  let Some(bytes_per_pixel) = bytes_per_pixel(format) else {
    bail!("unsupported shm format: {format:?}");
  };
  let (sw, sh) = transform.screen_size(buffer_size);
  let fits = |start: u32, len: u32, end: u32| start.checked_add(len).is_some_and(|e| e <= end);
  if w == 0 || h == 0 || !fits(x, w, sw) || !fits(y, h, sh) {
    bail!("region {x},{y} {w}x{h} is not on the {sw}x{sh} screen");
  }
  // a transform maps a rect to a rect, so the corners bound the buffer rect
  let corners = [
    (x, y),
    (x + w - 1, y),
    (x, y + h - 1),
    (x + w - 1, y + h - 1),
  ]
  .map(|(cx, cy)| transform.buffer_pixel(cx, cy, buffer_size));
  let bx = corners.iter().map(|c| c.0).min().expect("four corners");
  let by = corners.iter().map(|c| c.1).min().expect("four corners");
  let bw = corners.iter().map(|c| c.0).max().expect("four corners") - bx + 1;
  let bh = corners.iter().map(|c| c.1).max().expect("four corners") - by + 1;
  let offset = by as usize * stride as usize + bx as usize * bytes_per_pixel as usize;
  let rows_data = data.get(offset..).with_context(|| {
    format!(
      "region {x},{y} {w}x{h} starts past the {}-byte shm buffer",
      data.len()
    )
  })?;
  let rows = decode_rows(rows_data, bw, bh, stride, format, false)?;
  if transform == BufferTransform::Normal {
    return Ok(rows);
  }
  let rows_px = rows.as_chunks::<4>().0;
  let mut rgba = vec![0u8; w as usize * h as usize * 4];
  for (i, d) in rgba.as_chunks_mut::<4>().0.iter_mut().enumerate() {
    let (px, py) = (x + i as u32 % w, y + i as u32 / w);
    let (qx, qy) = transform.buffer_pixel(px, py, buffer_size);
    *d = rows_px[((qy - by) * bw + (qx - bx)) as usize];
  }
  Ok(rgba)
}

/// whether [`decode_rows`] reads this format
pub const fn decodes(format: wl_shm::Format) -> bool {
  layout(format).is_some()
}

/// a format's in-memory byte order
///
/// wl_shm formats are little-endian, so the in-memory order reverses the
/// format name (Argb8888 -> B, G, R, A)
#[derive(Clone, Copy)]
enum Layout {
  Bgrx,
  Rgbx,
  Bgr,
  Rgb,
}

impl Layout {
  const fn bytes_per_pixel(self) -> u32 {
    match self {
      Self::Bgrx | Self::Rgbx => 4,
      Self::Bgr | Self::Rgb => 3,
    }
  }
}

/// returns how many bytes one pixel of `format` takes in a shm row, `None`
/// for formats [`decode_rows`] can't read
pub fn bytes_per_pixel(format: wl_shm::Format) -> Option<u32> {
  layout(format).map(Layout::bytes_per_pixel)
}

/// `None` for formats [`decode_rows`] can't read
const fn layout(format: wl_shm::Format) -> Option<Layout> {
  match format {
    wl_shm::Format::Argb8888 | wl_shm::Format::Xrgb8888 => Some(Layout::Bgrx),
    wl_shm::Format::Abgr8888 | wl_shm::Format::Xbgr8888 => Some(Layout::Rgbx),
    wl_shm::Format::Rgb888 => Some(Layout::Bgr),
    wl_shm::Format::Bgr888 => Some(Layout::Rgb),
    _ => None,
  }
}

/// returns the bytes a `width` x `height` image of `format` spans at
/// `stride`, which [`decode_rows`] needs `data` to hold
///
/// 0 when either size is 0. fails on a format [`decodes`] rejects, a stride
/// shorter than a row, or a span past `usize`
pub(crate) fn span(width: u32, height: u32, stride: u32, format: wl_shm::Format) -> Result<usize> {
  layout_span(width, height, stride, format).map(|(_, span)| span)
}

/// returns the wl_shm pool size for a buffer the compositor announced
///
/// a zero size or a stride shorter than a row is a protocol error once it
/// reaches `create_pool` or `create_buffer`, and a format decode can't read
/// would only waste the copy. a layout that passes has a stride of at least
/// one row and a pool that fits the i32 `create_pool` takes, so width, height
/// and stride fit `create_buffer`'s i32s too, and [`decode_rows`] can read a
/// pool of this size
pub fn pool_size(width: u32, height: u32, stride: u32, format: wl_shm::Format) -> Result<usize> {
  if width == 0 || height == 0 {
    bail!("the compositor announced a {width}x{height} shm buffer");
  }
  span(width, height, stride, format)?;
  let size = i32::try_from(u64::from(stride) * u64::from(height))
    .with_context(|| format!("a {stride}x{height} buffer is too large for a wl_shm pool"))?;
  Ok(size as usize)
}

/// [`span`] plus the layout it read the format as
fn layout_span(
  width: u32,
  height: u32,
  stride: u32,
  format: wl_shm::Format,
) -> Result<(Layout, usize)> {
  let Some(layout) = layout(format) else {
    bail!("unsupported shm format: {format:?}");
  };
  if width == 0 || height == 0 {
    return Ok((layout, 0));
  }
  let row = u64::from(width) * u64::from(layout.bytes_per_pixel());
  if u64::from(stride) < row {
    bail!("shm stride {stride} is too short for {width} pixels of {format:?}");
  }
  // the last row needs only its pixels, not a whole stride
  (u64::from(height) - 1)
    .checked_mul(u64::from(stride))
    .and_then(|n| n.checked_add(row))
    .and_then(|n| usize::try_from(n).ok())
    .map(|span| (layout, span))
    .with_context(|| format!("a {width}x{height} shm buffer with stride {stride} overflows"))
}

/// converts shm rows to RGBA in buffer orientation
///
/// bottom row first when `y_invert`. alpha comes out 0xff for every format,
/// since the GPU stitch drops it too and one capture must not differ by
/// path. fails on a format [`decodes`] rejects, or when `data` and `stride`
/// can't hold `height` rows of `width` pixels
pub fn decode_rows(
  data: &[u8],
  width: u32,
  height: u32,
  stride: u32,
  format: wl_shm::Format,
  y_invert: bool,
) -> Result<Vec<u8>> {
  let (layout, needed) = layout_span(width, height, stride, format)?;
  let w = width as usize;
  let h = height as usize;
  let stride = stride as usize;
  let src_bytes = w * layout.bytes_per_pixel() as usize;
  if needed == 0 {
    return Ok(Vec::new());
  }
  if data.len() < needed {
    bail!(
      "shm buffer holds {} bytes, a {width}x{height} {format:?} image with stride {stride} needs {needed}",
      data.len()
    );
  }
  let mut rgba = vec![0u8; h * w * 4];
  for (y, dst) in rgba.chunks_exact_mut(w * 4).enumerate() {
    let sy = if y_invert { h - 1 - y } else { y };
    let src = &data[sy * stride..][..src_bytes];
    match layout {
      Layout::Bgrx => swizzle::<4>(src, dst, [2, 1, 0]),
      Layout::Rgbx => swizzle::<4>(src, dst, [0, 1, 2]),
      Layout::Bgr => swizzle::<3>(src, dst, [2, 1, 0]),
      Layout::Rgb => swizzle::<3>(src, dst, [0, 1, 2]),
    }
  }
  Ok(rgba)
}

/// writes one row of `N`-byte pixels as opaque RGBA, reading R, G, B from
/// the byte positions in `rgb`
fn swizzle<const N: usize>(src: &[u8], dst: &mut [u8], rgb: [usize; 3]) {
  for (s, d) in src
    .as_chunks::<N>()
    .0
    .iter()
    .zip(dst.as_chunks_mut::<4>().0)
  {
    *d = [s[rgb[0]], s[rgb[1]], s[rgb[2]], 0xff];
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use wayland_client::protocol::wl_shm::Format;

  #[test]
  fn pool_size_rejects_layouts_wl_shm_refuses() {
    let argb = Format::Argb8888;
    assert!(pool_size(0, 10, 400, argb).is_err());
    assert!(pool_size(100, 0, 400, argb).is_err());
    // fits u64 but not the i32 create_pool takes
    assert!(pool_size(1 << 20, 1 << 12, 4 << 20, argb).is_err());
    // shorter than a row, which create_buffer refuses
    assert!(pool_size(100, 10, 0, argb).is_err());
    assert!(pool_size(100, 10, 399, argb).is_err());
  }

  #[test]
  fn pool_size_rejects_formats_decode_cant_read() {
    // hyprland announces this for window shares on a 10-bit output
    assert!(pool_size(100, 10, 400, Format::Xbgr2101010).is_err());
  }

  #[test]
  fn pool_size_accepts_padded_rows() {
    assert_eq!(pool_size(100, 10, 512, Format::Argb8888).unwrap(), 5120);
    assert_eq!(pool_size(100, 10, 300, Format::Rgb888).unwrap(), 3000);
  }

  // a 2x1 opaque Abgr8888 buffer passes bytes through, so each pixel is its tag
  const A: [u8; 4] = [1, 1, 1, 0xff];
  const B: [u8; 4] = [2, 2, 2, 0xff];

  fn decode(transform: BufferTransform) -> Picture {
    let data = [A, B].concat();
    decode_to_rgba(&data, 2, 1, 8, wl_shm::Format::Abgr8888, transform).unwrap()
  }

  #[test]
  fn rotated_buffer_decodes_upright() {
    // the buffer is the screen turned 90 degrees counter-clockwise, so the
    // screen is one column with the buffer's left pixel on top
    let p = decode(BufferTransform::Rotate90);
    assert_eq!((p.width, p.height), (1, 2));
    assert_eq!(p.rgba, [A, B].concat());

    let p = decode(BufferTransform::Rotate270);
    assert_eq!((p.width, p.height), (1, 2));
    assert_eq!(p.rgba, [B, A].concat());
  }

  #[test]
  fn mirrored_buffer_decodes_unmirrored() {
    let p = decode(BufferTransform::Flipped);
    assert_eq!((p.width, p.height), (2, 1));
    assert_eq!(p.rgba, [B, A].concat());
  }

  #[test]
  fn decode_drops_alpha() {
    // one pixel of B, G, R, A = 0x10, 0x20, 0x30, 0x80 with 4 bytes of row padding
    let argb = [0x10, 0x20, 0x30, 0x80, 0, 0, 0, 0];
    let rgba = decode_to_rgba(
      &argb,
      1,
      1,
      8,
      wl_shm::Format::Argb8888,
      BufferTransform::Normal,
    )
    .unwrap()
    .rgba;
    assert_eq!(rgba, [0x30, 0x20, 0x10, 0xff]);
    let abgr = [0x30, 0x20, 0x10, 0x80, 0, 0, 0, 0];
    let rgba = decode_to_rgba(
      &abgr,
      1,
      1,
      8,
      wl_shm::Format::Abgr8888,
      BufferTransform::Normal,
    )
    .unwrap()
    .rgba;
    assert_eq!(rgba, [0x30, 0x20, 0x10, 0xff]);
  }

  #[test]
  fn region_decode_matches_whole_decode() {
    // a 3x2 buffer whose pixels are tagged by index, under every transform
    let px: Vec<[u8; 4]> = (0..6).map(|i| [i, i, i, 0xff]).collect();
    let data = px.concat();
    for transform in [
      BufferTransform::Normal,
      BufferTransform::Rotate90,
      BufferTransform::Rotate180,
      BufferTransform::Rotate270,
      BufferTransform::Flipped,
      BufferTransform::Flipped90,
      BufferTransform::Flipped180,
      BufferTransform::Flipped270,
    ] {
      let whole = decode_to_rgba(&data, 3, 2, 12, wl_shm::Format::Abgr8888, transform).unwrap();
      let region = (1, 0, whole.width - 1, 2);
      let got = decode_region(
        &data,
        (3, 2),
        12,
        wl_shm::Format::Abgr8888,
        transform,
        region,
      )
      .unwrap();
      let want: Vec<u8> = (0..2)
        .flat_map(|y| {
          let row = (y * whole.width + 1) as usize * 4;
          whole.rgba[row..row + (whole.width as usize - 1) * 4].to_vec()
        })
        .collect();
      assert_eq!(got, want, "{transform:?}");
    }
  }

  #[test]
  fn decode_24bpp() {
    // two pixels, R, G, B = (0x30, 0x20, 0x10) and (0x60, 0x50, 0x40), and
    // 2 bytes of row padding
    let want = [0x30, 0x20, 0x10, 0xff, 0x60, 0x50, 0x40, 0xff];
    let rgb888 = [0x10, 0x20, 0x30, 0x40, 0x50, 0x60, 0, 0];
    let rgba = decode_rows(&rgb888, 2, 1, 8, wl_shm::Format::Rgb888, false).unwrap();
    assert_eq!(rgba, want);
    let bgr888 = [0x30, 0x20, 0x10, 0x60, 0x50, 0x40, 0, 0];
    let rgba = decode_rows(&bgr888, 2, 1, 8, wl_shm::Format::Bgr888, false).unwrap();
    assert_eq!(rgba, want);
  }

  #[test]
  fn decode_rejects_layouts_it_cant_read() {
    let data = [0u8; 8];
    let abgr = wl_shm::Format::Abgr8888;
    // stride shorter than a row
    assert!(decode_rows(&data, 4, 1, 8, abgr, false).is_err());
    // a second row past the end of the data
    assert!(decode_rows(&data, 2, 2, 8, abgr, false).is_err());
    assert!(decode_rows(&data, 1, 2, u32::MAX, abgr, false).is_err());
    // the last row needs only its own pixels
    assert_eq!(decode_rows(&data, 1, 2, 4, abgr, false).unwrap().len(), 8);
    assert_eq!(decode_rows(&data, 0, 1, 8, abgr, false).unwrap(), []);
    let region = (u32::MAX, 0, 2, 1);
    assert!(decode_region(&data, (2, 1), 8, abgr, BufferTransform::Normal, region).is_err());
  }
}
