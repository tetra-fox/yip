//! live magnifier pixels, region captures over wlr-screencopy

use std::time::Duration;

use anyhow::{Result, anyhow};
use smithay_client_toolkit::reexports::calloop::LoopHandle;
use smithay_client_toolkit::reexports::calloop::timer::{TimeoutAction, Timer};
use smithay_client_toolkit::shell::WaylandSurface;
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle, WEnum, protocol::wl_shm};
use wayland_protocols_wlr::screencopy::v1::client::{
  zwlr_screencopy_frame_v1::{self, ZwlrScreencopyFrameV1},
  zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1,
};

use yip_capture::Rect;

use super::AppState;
use crate::picker::app::mark_window_dirty;

/// one in-flight live-magnifier region capture
///
/// requested around the cursor, uploaded into the placement's texture at
/// its own physical coordinates when Ready so the magnifier's
/// absolute-texel sampling works unchanged
pub(super) struct MagCapture {
  frame: ZwlrScreencopyFrameV1,
  window_idx: usize,
  /// physical texel origin the captured region uploads to
  phys_origin: (u32, u32),
  /// shm params from the Buffer event
  ///
  /// the buffer itself is created on BufferDone (or immediately pre-v3).
  /// still `None` then means the output offered no decodable format
  shm_params: Option<(u32, u32, u32, wl_shm::Format)>,
  buffer: Option<smithay_client_toolkit::shm::slot::Buffer>,
  y_invert: bool,
}

/// period of the magnifier's poll timer
const POLL_INTERVAL: Duration = Duration::from_millis(150);

/// starts the timer that keeps the magnifier tracking changing content
///
/// frame callbacks give paint-speed updates only when the compositor fires
/// them for the picker's surface, and small damage elsewhere on the output
/// may fire none. unchanged captures are skipped by a byte compare, so an idle
/// poll costs one small region copy
pub(super) fn start_poll_timer(handle: &LoopHandle<'static, AppState>) -> Result<()> {
  handle
    .insert_source(Timer::from_duration(POLL_INTERVAL), |_, (), state| {
      request_mag_capture(state);
      TimeoutAction::ToDuration(POLL_INTERVAL)
    })
    .map_err(|e| anyhow!("inserting magnifier timer into calloop: {e}"))?;
  Ok(())
}

/// requests the next magnifier region capture
///
/// does nothing while one is in flight, the magnifier is hidden or it is
/// off on the cursor's output. runs after every dispatch batch, on each
/// frame callback and on the poll timer. the Ready and Failed handlers
/// clear the in-flight slot and arm a frame callback for the next capture,
/// so captures pace themselves at about the compositor's rate. a capture
/// that can never succeed turns the magnifier off instead
pub(super) fn request_mag_capture(state: &mut AppState) {
  if state.mag_capture.is_some() || state.outcome.is_some() {
    return;
  }
  let Some(mgr) = state.screencopy_mgr.clone() else {
    return;
  };
  let Some(picker) = state.picker.as_ref() else {
    return;
  };
  if !picker.live_mag || !picker.hud_visible {
    return;
  }
  let Some(cv) = picker.cursor_vd else {
    return;
  };
  if state
    .mag_last
    .is_some_and(|t| t.elapsed() < Duration::from_millis(15))
  {
    return;
  }
  let Some(idx) = picker
    .placements
    .iter()
    .position(|p| p.logical_rect().contains(cv))
  else {
    return;
  };
  if state.windows[idx].mag_off || !picker.live_textures.get(idx).is_some_and(Option::is_some) {
    return;
  }
  let placement = &picker.placements[idx];
  let mon = placement.logical_rect();
  let (rx, ry) = placement.physical_per_logical();
  // region: the source square plus the hole pad, in output-local
  // logical coords snapped outward to integers. fractional scale can
  // shift the upload by under a pixel relative to the true grid. the
  // magnifier is a framing aid and the tooltip's readout stays exact
  let half_l =
    f64::from(picker.magnifier_viewport_pixels / 2 + crate::picker::state::MAGNIFIER_REGION_PAD)
      / rx.min(ry);
  let (cx, cy) = (cv.0 - mon.min_x, cv.1 - mon.min_y);
  let square = Rect {
    min_x: (cx - half_l).floor(),
    min_y: (cy - half_l).floor(),
    max_x: (cx + half_l).ceil(),
    max_y: (cy + half_l).ceil(),
  };
  let Some(region) = square.intersect(&Rect::from_xywh(0.0, 0.0, mon.width(), mon.height())) else {
    return;
  };
  tracing::trace!(window = idx, ?region, "magnifier capture requested");
  let Some(wl_output) = state
    .output
    .outputs()
    .find(|o| state.output.info(o).and_then(|i| i.name).as_deref() == placement.name.as_deref())
  else {
    return;
  };
  // cursor excluded: its sprite would sit exactly on the pixels being
  // magnified
  let frame = mgr.capture_output_region(
    0,
    &wl_output,
    region.min_x as i32,
    region.min_y as i32,
    region.width() as i32,
    region.height() as i32,
    &state.qh,
    (),
  );
  state.mag_capture = Some(MagCapture {
    frame,
    window_idx: idx,
    phys_origin: (
      (region.min_x * rx).round() as u32,
      (region.min_y * ry).round() as u32,
    ),
    shm_params: None,
    buffer: None,
    y_invert: false,
  });
}

/// writes a Ready capture into the placement texture
///
/// reorders the shm bytes to rgba and writes them at the region's own
/// physical origin
fn finish_mag_capture(state: &mut AppState) {
  let Some(cap) = state.mag_capture.take() else {
    return;
  };
  state.mag_last = Some(std::time::Instant::now());
  cap.frame.destroy();
  // the next capture waits for the compositor's next paint. the poll
  // timer covers paints that fire no frame callback
  arm_mag_frame(state, cap.window_idx);
  let (Some((w, h, stride, format)), Some(buffer), Some(pool), Some(picker)) = (
    cap.shm_params,
    cap.buffer,
    state.mag_pool.as_mut(),
    state.picker.as_mut(),
  ) else {
    return;
  };
  let Some(canvas) = buffer.canvas(pool) else {
    return;
  };
  let rgba = yip_capture::shm::decode_rows(canvas, w, h, stride, format, cap.y_invert)
    .expect("the buffer event admits only decodable formats");
  // unchanged pixels: skip the upload and the redraw it would force,
  // so our own commit doesn't turn a static screen into a
  // paint-capture-paint loop
  let key = (cap.window_idx, cap.phys_origin);
  if state
    .mag_prev
    .as_ref()
    .is_some_and(|(i, o, prev)| (*i, *o) == key && *prev == rgba)
  {
    tracing::trace!("magnifier capture unchanged");
    return;
  }
  let Some(Some(texture)) = picker.live_textures.get(cap.window_idx) else {
    return;
  };
  // clip to the texture (rounding at fractional scale can poke one
  // texel past the edge)
  let tw = texture.width();
  let th = texture.height();
  if cap.phys_origin.0 >= tw || cap.phys_origin.1 >= th {
    return;
  }
  let up_w = w.min(tw - cap.phys_origin.0);
  let up_h = h.min(th - cap.phys_origin.1);
  picker.queue.write_texture(
    wgpu::TexelCopyTextureInfo {
      texture,
      mip_level: 0,
      origin: wgpu::Origin3d {
        x: cap.phys_origin.0,
        y: cap.phys_origin.1,
        z: 0,
      },
      aspect: wgpu::TextureAspect::All,
    },
    &rgba,
    wgpu::TexelCopyBufferLayout {
      offset: 0,
      bytes_per_row: Some(w * 4),
      rows_per_image: Some(h),
    },
    wgpu::Extent3d {
      width: up_w,
      height: up_h,
      depth_or_array_layers: 1,
    },
  );
  mark_window_dirty(&mut picker.dirty, cap.window_idx);
  state.mag_prev = Some((key.0, key.1, rgba));
}

/// arms one frame callback that triggers the next magnifier capture
///
/// with the empty commit that latches it, so the compositor's next paint
/// triggers the capture
fn arm_mag_frame(state: &mut AppState, window_idx: usize) {
  if state.mag_frame_window.is_some() || state.outcome.is_some() {
    return;
  }
  let Some(window) = state.windows.get(window_idx) else {
    return;
  };
  let surface = window.layer.wl_surface().clone();
  surface.frame(&state.qh, surface.clone());
  surface.commit();
  state.mag_frame_window = Some(window_idx);
}

impl Dispatch<ZwlrScreencopyManagerV1, ()> for AppState {
  fn event(
    _: &mut Self,
    _: &ZwlrScreencopyManagerV1,
    _: <ZwlrScreencopyManagerV1 as Proxy>::Event,
    (): &(),
    _: &Connection,
    _: &QueueHandle<Self>,
  ) {
  }
}

impl Dispatch<ZwlrScreencopyFrameV1, ()> for AppState {
  fn event(
    state: &mut Self,
    frame: &ZwlrScreencopyFrameV1,
    event: <ZwlrScreencopyFrameV1 as Proxy>::Event,
    (): &(),
    _: &Connection,
    _: &QueueHandle<Self>,
  ) {
    // a stale frame from a capture we already abandoned
    if state.mag_capture.as_ref().map(|c| &c.frame) != Some(frame) {
      return;
    }
    match event {
      zwlr_screencopy_frame_v1::Event::Buffer {
        format,
        width,
        height,
        stride,
      } => {
        // a format value the bindings don't know is one we can't decode
        if let WEnum::Value(format) = format
          && yip_capture::shm::decodes(format)
        {
          let cap = state
            .mag_capture
            .as_mut()
            .expect("a magnifier capture is in flight");
          cap.shm_params = Some((width, height, stride, format));
        }
        // pre-v3 there is no BufferDone and this is the only offer, so
        // copy or give up straight away
        if frame.version() < 3 {
          copy_mag_buffer(state);
        }
      }
      zwlr_screencopy_frame_v1::Event::BufferDone => copy_mag_buffer(state),
      zwlr_screencopy_frame_v1::Event::Flags { flags } => {
        let cap = state
          .mag_capture
          .as_mut()
          .expect("a magnifier capture is in flight");
        cap.y_invert = flags
          .into_result()
          .is_ok_and(|f| f.contains(zwlr_screencopy_frame_v1::Flags::YInvert));
      }
      zwlr_screencopy_frame_v1::Event::Ready { .. } => finish_mag_capture(state),
      zwlr_screencopy_frame_v1::Event::Failed => {
        // transient (output redrawing during a mode change)
        tracing::trace!("magnifier capture failed, retrying on the next paint");
        retry_mag_capture(state);
      }
      _ => {}
    }
  }
}

/// creates the shm buffer for the advertised params and starts the copy
///
/// gives up for the rest of the pick when the copy can never happen,
/// since a retry on every paint would only keep yip and the compositor busy
fn copy_mag_buffer(state: &mut AppState) {
  let Some(cap) = state.mag_capture.as_mut() else {
    return;
  };
  let window = cap.window_idx;
  let Some((w, h, stride, format)) = cap.shm_params else {
    // an output's shm formats don't change during a pick
    tracing::warn!(
      window,
      "live magnifier off on this output: no decodable shm format"
    );
    state.windows[window].mag_off = true;
    drop_mag_capture(state);
    return;
  };
  if state.mag_pool.is_none() {
    match smithay_client_toolkit::shm::slot::SlotPool::new(
      (stride * h).max(4096) as usize,
      &state.shm,
    ) {
      Ok(pool) => state.mag_pool = Some(pool),
      Err(e) => {
        tracing::warn!("live magnifier off: creating its shm pool: {e}");
        turn_mag_off_everywhere(state);
        return;
      }
    }
  }
  let pool = state.mag_pool.as_mut().expect("the shm pool exists");
  match pool.create_buffer(w as i32, h as i32, stride as i32, format) {
    Ok((buffer, _canvas)) => {
      cap.frame.copy(buffer.wl_buffer());
      cap.buffer = Some(buffer);
    }
    Err(e) => {
      // growing the memfd can fail under memory pressure that passes
      tracing::debug!("magnifier shm buffer, retrying on the next paint: {e}");
      retry_mag_capture(state);
    }
  }
}

/// turns the magnifier off on every output, for a shared shm pool failure
fn turn_mag_off_everywhere(state: &mut AppState) {
  for window in &mut state.windows {
    window.mag_off = true;
  }
  drop_mag_capture(state);
}

/// abandons the in-flight capture and retries on its window's next paint
///
/// stamps `mag_last` like a completed capture, so the backstop paces a
/// compositor that fires no frame callback
fn retry_mag_capture(state: &mut AppState) {
  if let Some(cap) = state.mag_capture.take() {
    cap.frame.destroy();
    arm_mag_frame(state, cap.window_idx);
  }
  state.mag_last = Some(std::time::Instant::now());
}

/// destroys the in-flight capture without asking for another
fn drop_mag_capture(state: &mut AppState) {
  if let Some(cap) = state.mag_capture.take() {
    cap.frame.destroy();
  }
}
