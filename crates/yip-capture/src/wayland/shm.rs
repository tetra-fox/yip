//! shm (`wl_shm`) capture path
//!
//! allocates a CPU-side memfd per output, asks the compositor to memcpy
//! frames into it, then converts each output's buffer to RGBA on a rayon
//! pool. slower than dmabuf (forces a GPU->CPU readback in the compositor)
//! but works on every compositor that implements `ext-image-copy-capture-v1`
//! and needs no driver bits

use std::ffi::CString;
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};

use anyhow::{Context, Result, bail};
use drm_fourcc::DrmFourcc;
use memmap2::Mmap;
use rayon::prelude::*;
use wayland_client::{
  EventQueue,
  protocol::{wl_buffer, wl_shm, wl_shm_pool},
};
use wayland_protocols::ext::image_copy_capture::v1::client::ext_image_copy_capture_frame_v1::ExtImageCopyCaptureFrameV1;

use crate::NAME;
use crate::dmabuf::FOURCC_PREFERENCE;
use crate::{BufferTransform, Picture};

use super::{Bindings, CaptureSession, ExtCapture, State, WaylandOutput, cursor_opts};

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
  /// takes a list of already-opened sessions, shared by the per-output and
  /// per-toplevel paths
  ///
  /// teardown runs on every exit path: the daemon keeps this connection
  /// alive and session ids (wl_output global_names) repeat request to
  /// request, so a leaked session proxy from a failed capture would keep
  /// delivering events keyed by the same id and corrupt the next request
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
    for p in &per_capture {
      p.frame.destroy();
      p.buffer.destroy();
      p.pool.destroy();
    }
    for (_, _, session) in &sessions {
      session.destroy();
    }
    for (_, source, _) in &sessions {
      source.destroy();
    }
    drop(per_capture);
    let roundtrip = event_queue.roundtrip(state);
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
    while sessions.iter().any(|(id, _, _)| {
      let s = &state.sessions[id];
      !s.done && s.failed.is_none()
    }) {
      event_queue.blocking_dispatch(state)?;
    }
    for (id, _, _) in sessions {
      if let Some(reason) = state.sessions[id].failed {
        bail!("session {id} failed during negotiation: {reason:?}");
      }
    }

    for (id, _source, session) in sessions {
      let s = &state.sessions[id];
      if s.width == 0 || s.height == 0 {
        bail!("compositor advertised zero-sized buffer for session {id}");
      }
      let format = pick_format(&s.formats)
        .context("compositor offered no supported shm format (need ARGB/XRGB/ABGR/XBGR 8888)")?;
      let width = s.width;
      let height = s.height;
      let stride = width * 4;
      let size = (stride as usize) * (height as usize);

      let fd = create_memfd(&format!("{NAME}-frame"), size)?;
      // SAFETY: the fd is a fresh memfd shared only with the compositor,
      // which writes it only between capture() and ready. the map is read
      // only after every frame is ready
      let mmap = unsafe { Mmap::map(&fd)? };
      let pool = self.shm.create_pool(fd.as_fd(), size as i32, &self.qh, ());
      let buffer = pool.create_buffer(
        0,
        width as i32,
        height as i32,
        stride as i32,
        format,
        &self.qh,
        (),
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
        size,
        mmap,
        pool,
        buffer,
        frame,
      });
    }

    while per_capture.iter().any(|p| {
      let s = &state.sessions[&p.id];
      !s.ready && s.failed.is_none()
    }) {
      event_queue.blocking_dispatch(state)?;
    }

    // pre-check failures serially so we can bail with the right session
    // id, then decode in parallel on rayon's pool. per_capture is built
    // in `outputs` order, so the slice index is the output index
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

    per_capture
      .par_iter()
      .zip(transforms.par_iter())
      .map(|(p, &transform)| {
        decode_to_rgba(
          &p.mmap[..p.size],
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

/// one output's in-flight shm capture
///
/// holds the wl proxies plus the mapped memfd the compositor writes into.
/// held in a caller-owned vec so `drive_shm_capture` can destroy the proxies
/// even when the inner loop errors mid-flight
struct PerShmCapture {
  id: u32,
  width: u32,
  height: u32,
  stride: u32,
  format: wl_shm::Format,
  size: usize,
  mmap: Mmap,
  pool: wl_shm_pool::WlShmPool,
  buffer: wl_buffer::WlBuffer,
  frame: ExtImageCopyCaptureFrameV1,
}

fn pick_format(offered: &[wl_shm::Format]) -> Option<wl_shm::Format> {
  FOURCC_PREFERENCE
    .into_iter()
    .map(shm_format)
    .find(|p| offered.contains(p))
}

/// returns wl_shm's code for a drm fourcc
///
/// wl_shm reserves 0 and 1 for argb8888 and xrgb8888, every other code is
/// the fourcc itself
fn shm_format(fourcc: u32) -> wl_shm::Format {
  let code = match DrmFourcc::try_from(fourcc) {
    Ok(DrmFourcc::Argb8888) => 0,
    Ok(DrmFourcc::Xrgb8888) => 1,
    _ => fourcc,
  };
  wl_shm::Format::try_from(code).expect("FOURCC_PREFERENCE holds only wl_shm formats")
}

pub(super) fn create_memfd(name: &str, size: usize) -> Result<OwnedFd> {
  let cname = CString::new(name)?;
  // SAFETY: cname is a valid nul-terminated string that outlives the call
  let raw = unsafe { libc::memfd_create(cname.as_ptr(), libc::MFD_CLOEXEC) };
  if raw < 0 {
    bail!("memfd_create: {}", std::io::Error::last_os_error());
  }
  // SAFETY: raw is a just-created fd that nothing else owns
  let fd = unsafe { OwnedFd::from_raw_fd(raw) };
  // SAFETY: fd is a valid open fd for the whole call
  let r = unsafe { libc::ftruncate(fd.as_raw_fd(), size as libc::off_t) };
  if r < 0 {
    bail!("ftruncate: {}", std::io::Error::last_os_error());
  }
  Ok(fd)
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

/// converts shm rows to RGBA in buffer orientation
///
/// bottom row first when `y_invert`. wl_shm formats are little-endian, so
/// the in-memory byte order reverses the format name (Argb8888 -> B, G, R, A
/// in memory). alpha comes out 0xff for every format, since the GPU stitch
/// drops it too and one capture must not differ by path. the format branch
/// is hoisted out of the per-pixel loop so each inner loop auto-vectorizes
fn decode_rows(
  data: &[u8],
  width: u32,
  height: u32,
  stride: u32,
  format: wl_shm::Format,
  y_invert: bool,
) -> Result<Vec<u8>> {
  let w = width as usize;
  let h = height as usize;
  let row_bytes = w * 4;
  let stride = stride as usize;
  let mut rgba = vec![0u8; h * row_bytes];

  let src_row_of = |y: usize| -> usize {
    let sy = if y_invert { h - 1 - y } else { y };
    sy * stride
  };

  match format {
    wl_shm::Format::Argb8888 | wl_shm::Format::Xrgb8888 => {
      for y in 0..h {
        let src = &data[src_row_of(y)..src_row_of(y) + row_bytes];
        let dst = &mut rgba[y * row_bytes..(y + 1) * row_bytes];
        for (s, d) in src
          .as_chunks::<4>()
          .0
          .iter()
          .zip(dst.as_chunks_mut::<4>().0)
        {
          d[0] = s[2];
          d[1] = s[1];
          d[2] = s[0];
          d[3] = 0xff;
        }
      }
    }
    wl_shm::Format::Abgr8888 | wl_shm::Format::Xbgr8888 => {
      // memory order is already R, G, B, A. copy whole rows, then force alpha
      for y in 0..h {
        let src = &data[src_row_of(y)..src_row_of(y) + row_bytes];
        let dst = &mut rgba[y * row_bytes..(y + 1) * row_bytes];
        dst.copy_from_slice(src);
        for px in dst.as_chunks_mut::<4>().0 {
          px[3] = 0xff;
        }
      }
    }
    other => bail!("unsupported shm format: {other:?}"),
  }
  Ok(rgba)
}

#[cfg(test)]
mod tests {
  use super::*;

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
}
