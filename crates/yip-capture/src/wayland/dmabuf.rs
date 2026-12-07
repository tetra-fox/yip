//! dmabuf capture path over linux-dmabuf-v1
//!
//! allocates a buffer via gbm on the compositor's DRM render node, wraps it
//! as a wl_buffer through linux-dmabuf-v1, and hands the fd back to the
//! caller (`DmabufHandle`) for the picker/stitch to import as a wgpu texture
//! without touching the pixels
//!
//! `drive_dmabuf_capture` returns `Ok(None)`, and the caller retries via
//! shm, when:
//! - a session names no DRM device, or the sessions sit on different devices
//! - no (fourcc, modifier) pair overlaps the driver's
//! - gbm can't open the device, or the allocation fails or has more than
//!   one plane
//! - the compositor rejects the buffer at capture time

use std::os::fd::AsFd;

use anyhow::{Context, Result, anyhow, bail};
use wayland_client::{EventQueue, QueueHandle, protocol::wl_buffer};
use wayland_protocols::ext::image_copy_capture::v1::client::ext_image_copy_capture_frame_v1::ExtImageCopyCaptureFrameV1;
use wayland_protocols::wp::linux_dmabuf::zv1::client::{
  zwp_linux_buffer_params_v1, zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1,
};

use crate::BufferTransform;
use crate::dmabuf::{Allocator as DmabufAllocator, DmabufHandle, pick_dmabuf_format};

use super::{Bindings, CaptureSession, State};

/// one session's dmabuf capture result, an output or a window
///
/// holds the dmabuf handle from a successful capture plus the frame's
/// transform, which the gpu upload undoes
pub(crate) struct DmabufCapture {
  pub handle: DmabufHandle,
  pub transform: BufferTransform,
}

impl Bindings {
  /// captures already-opened sessions into fresh dmabufs
  ///
  /// runs the negotiation, allocation and capture loop against a list of
  /// already-opened sessions, each into a freshly-allocated dmabuf.
  /// all-or-nothing: if any session lacks dmabuf or any gbm allocation
  /// fails, returns `Ok(None)` so the caller falls back to shm.
  /// protocol/dispatch errors propagate as `Err`
  ///
  /// `driver_modifiers` queries the driver's supported modifiers for a
  /// fourcc, passed in as a closure so the capture trait stays decoupled
  /// from wgpu
  ///
  /// teardown runs on every exit path (success, shm fallback, error):
  /// the daemon reuses this connection and the session ids, so leaked
  /// proxies from a failed attempt would poison later requests
  pub(super) fn drive_dmabuf_capture(
    &self,
    linux_dmabuf: &ZwpLinuxDmabufV1,
    sessions: Vec<CaptureSession>,
    event_queue: &mut EventQueue<State>,
    state: &mut State,
    driver_modifiers: &dyn Fn(u32) -> Vec<u64>,
  ) -> Result<Option<Vec<DmabufCapture>>> {
    let mut per_capture: Vec<PerDmabufCapture> = Vec::with_capacity(sessions.len());
    let result = self.dmabuf_capture_inner(
      linux_dmabuf,
      &sessions,
      event_queue,
      state,
      driver_modifiers,
      &mut per_capture,
    );

    for p in &per_capture {
      p.frame.destroy();
      p.buffer.destroy();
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
    let captures = result?;
    roundtrip?;
    Ok(captures)
  }

  /// runs the capture loop behind `drive_dmabuf_capture`
  ///
  /// `Ok(None)` = negotiation rejected the dmabuf attempt (caller falls
  /// back to shm), `Err` = protocol-level failure. the caller tears down
  /// either way
  fn dmabuf_capture_inner(
    &self,
    linux_dmabuf: &ZwpLinuxDmabufV1,
    sessions: &[CaptureSession],
    event_queue: &mut EventQueue<State>,
    state: &mut State,
    driver_modifiers: &dyn Fn(u32) -> Vec<u64>,
    per_capture: &mut Vec<PerDmabufCapture>,
  ) -> Result<Option<Vec<DmabufCapture>>> {
    // phase 1: negotiate. await Done on each session, collect each
    // session's (dmabuf_device, dmabuf_formats)
    while sessions.iter().any(|(id, _, _)| {
      let s = &state.sessions[id];
      !s.done && s.failed.is_none()
    }) {
      event_queue.blocking_dispatch(state)?;
    }
    for (id, _, _) in sessions {
      if let Some(reason) = state.sessions[id].failed {
        bail!("session {id} failed during dmabuf negotiation: {reason:?}");
      }
    }

    // decide whether every session can go dmabuf. require a single
    // dev_t across all sessions, and pick one (fourcc, modifier-
    // intersection) per session
    let mut chosen: Vec<(u64, u32, Vec<u64>)> = Vec::with_capacity(sessions.len());
    let mut common_dev: Option<u64> = None;
    for (id, _, _) in sessions {
      let s = &state.sessions[id];
      let Some(dev) = s.dmabuf_device else {
        tracing::debug!(
          session = id,
          "session names no dmabuf device, falling back to shm"
        );
        return Ok(None);
      };
      if let Some(prev) = common_dev
        && prev != dev
      {
        // multi-GPU layout: importing dmabufs from a different
        // render node into wgpu's gpu isn't handled, fall back to shm
        tracing::debug!(
          session = id,
          dev = format_args!("{dev:#x}"),
          other_dev = format_args!("{prev:#x}"),
          "sessions on different drm devices, falling back to shm",
        );
        return Ok(None);
      }
      common_dev = Some(dev);
      let Some((fourcc, mods)) = pick_dmabuf_format(&s.dmabuf_formats, driver_modifiers) else {
        if tracing::enabled!(tracing::Level::DEBUG) {
          let advertised: Vec<String> = s
            .dmabuf_formats
            .iter()
            .map(|(f, m)| {
              format!(
                "fourcc={:#x} mods=[{}]",
                f,
                m.iter()
                  .map(|m| format!("{m:#x}"))
                  .collect::<Vec<_>>()
                  .join(", ")
              )
            })
            .collect();
          tracing::debug!(
            session = id,
            advertised = advertised.join("; "),
            "no (fourcc, modifier) overlap, falling back to shm",
          );
        }
        return Ok(None);
      };
      if tracing::enabled!(tracing::Level::DEBUG) {
        tracing::debug!(
          session = id,
          width = s.width,
          height = s.height,
          dev = format_args!("{dev:#x}"),
          fourcc = format!("{fourcc:#x}"),
          intersection_mods = mods
            .iter()
            .map(|m| format!("{m:#x}"))
            .collect::<Vec<_>>()
            .join(", "),
          "dmabuf picked format",
        );
      }
      chosen.push((dev, fourcc, mods));
    }

    // phase 2: allocate per-session dmabufs via gbm, wrap as wl_buffer
    // via linux-dmabuf params, attach to a frame, fire capture
    let dev = common_dev.expect("at least one session implies a dev_t");
    let allocator = match DmabufAllocator::from_dev_t(dev) {
      Ok(a) => a,
      Err(e) => {
        tracing::warn!("dmabuf allocator init failed, falling back to shm: {e:#}");
        return Ok(None);
      }
    };

    for ((id, _source, session), (_dev, fourcc, mods)) in sessions.iter().zip(chosen.iter()) {
      let s = &state.sessions[id];
      if s.width == 0 || s.height == 0 {
        bail!("compositor advertised zero-sized dmabuf for session {id}");
      }
      let width = s.width;
      let height = s.height;
      let (handle, buffer) = match allocate_wl_buffer(
        &allocator,
        linux_dmabuf,
        &self.qh,
        width,
        height,
        *fourcc,
        mods,
      ) {
        Ok(pair) => pair,
        Err(e) => {
          tracing::warn!("dmabuf buffer for session {id} failed, falling back to shm: {e:#}");
          return Ok(None);
        }
      };

      let frame = session.create_frame(&self.qh, *id);
      frame.attach_buffer(&buffer);
      frame.damage_buffer(0, 0, width as i32, height as i32);
      frame.capture();

      per_capture.push(PerDmabufCapture {
        id: *id,
        handle,
        buffer,
        frame,
      });
    }

    if tracing::enabled!(tracing::Level::TRACE) {
      for p in per_capture.iter() {
        let advertised = &state.sessions[&p.id].dmabuf_formats;
        let chosen_mods: &[u64] = advertised
          .iter()
          .find(|(f, _)| *f == p.handle.fourcc)
          .map_or(&[], |(_, m)| m);
        tracing::trace!(
          session = p.id,
          fourcc = format!("{:#x}", p.handle.fourcc),
          chosen_mod = format!("{:#x}", p.handle.modifier),
          stride = p.handle.stride,
          offset = p.handle.offset,
          advertised_mods = chosen_mods
            .iter()
            .map(|m| format!("{m:#x}"))
            .collect::<Vec<_>>()
            .join(", "),
          "dmabuf attach",
        );
      }
    }

    // phase 3: await Ready on every frame
    while per_capture.iter().any(|p| {
      let s = &state.sessions[&p.id];
      !s.ready && s.failed.is_none()
    }) {
      event_queue.blocking_dispatch(state)?;
    }
    // capture-side failure (compositor rejected our dmabuf) is
    // recoverable: teardown cleans up and the shm path retries. only
    // protocol-level failures bail
    for p in per_capture.iter() {
      if let Some(reason) = state.sessions[&p.id].failed {
        tracing::warn!(
            session = p.id,
            reason = ?reason,
            "compositor rejected dmabuf, falling back to shm",
        );
        return Ok(None);
      }
    }

    // drain per_capture, moving each fd into a DmabufHandle and
    // destroying its frame/buffer. the vec is empty afterwards, so the
    // caller's teardown loop has nothing left to do
    let mut results: Vec<DmabufCapture> = Vec::with_capacity(per_capture.len());
    for p in per_capture.drain(..) {
      let transform = state.sessions[&p.id].buffer_transform();
      p.frame.destroy();
      p.buffer.destroy();
      results.push(DmabufCapture {
        handle: p.handle,
        transform,
      });
    }
    Ok(Some(results))
  }
}

/// one session's in-flight dmabuf capture, an output or a window
///
/// held in a caller-owned vec so `drive_dmabuf_capture` can destroy the
/// proxies on fallback or error. the success path drains it
struct PerDmabufCapture {
  id: u32,
  handle: DmabufHandle,
  buffer: wl_buffer::WlBuffer,
  frame: ExtImageCopyCaptureFrameV1,
}

/// allocates a gbm buffer and wraps it as a wl_buffer
///
/// the compositor writes into the wl_buffer. returns it with the description
/// the gpu imports it by. single-plane layouts only. every capture path that
/// hands the compositor a dmabuf goes through here
pub(super) fn allocate_wl_buffer(
  allocator: &DmabufAllocator,
  linux_dmabuf: &ZwpLinuxDmabufV1,
  qh: &QueueHandle<State>,
  width: u32,
  height: u32,
  fourcc: u32,
  modifiers: &[u64],
) -> Result<(DmabufHandle, wl_buffer::WlBuffer)> {
  let bo = allocator
    .allocate(width, height, fourcc, modifiers)
    .with_context(|| format!("gbm allocate {width}x{height} fourcc={fourcc:#x}"))?;
  if bo.plane_count() != 1 {
    bail!(
      "gbm allocated {} planes for fourcc={fourcc:#x}, and only single-plane buffers are handled",
      bo.plane_count()
    );
  }
  let stride = bo.stride_for_plane(0);
  let offset = bo.offset(0);
  let modifier: u64 = bo.modifier().into();
  let fd_for_wayland = bo.fd_for_plane(0).map_err(|e| anyhow!("gbm fd: {e}"))?;
  // a second fd to the same memory for the gpu import. dmabuf memory is
  // kernel-refcounted through its fds, so it outlives the bo
  let fd_for_import = bo.fd_for_plane(0).map_err(|e| anyhow!("gbm fd: {e}"))?;
  let params = linux_dmabuf.create_params(qh, ());
  params.add(
    fd_for_wayland.as_fd(),
    0,
    offset,
    stride,
    (modifier >> 32) as u32,
    (modifier & 0xFFFF_FFFF) as u32,
  );
  let buffer = params.create_immed(
    width as i32,
    height as i32,
    fourcc,
    zwp_linux_buffer_params_v1::Flags::empty(),
    qh,
    (),
  );
  params.destroy();
  // wayland dupped fd_for_wayland when it sent the request. it and the bo
  // drop here, leaving the compositor's dup and fd_for_import
  Ok((
    DmabufHandle {
      fd: fd_for_import,
      width,
      height,
      stride,
      offset,
      fourcc,
      modifier,
    },
    buffer,
  ))
}
