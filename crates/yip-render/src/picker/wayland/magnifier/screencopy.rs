//! magnifier region captures over wlr-screencopy

use std::time::{Duration, Instant};

use smithay_client_toolkit::shm::slot::Buffer;
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle, WEnum, protocol::wl_shm};
use wayland_protocols_wlr::screencopy::v1::client::{
  zwlr_screencopy_frame_v1::{self, ZwlrScreencopyFrameV1},
  zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1,
};

use super::{Magnifier, Source, Target, pool, upload};
use crate::picker::wayland::AppState;

pub(super) struct Screencopy {
  mgr: ZwlrScreencopyManagerV1,
  /// the in-flight capture, at most one at a time
  ///
  /// the next is requested after Ready/Failed
  capture: Option<MagCapture>,
  /// completion time of the last capture
  ///
  /// an anti-spin backstop under pointer-event storms (pacing comes from
  /// frame callbacks)
  last: Option<Instant>,
  /// window whose armed frame callback triggers the next capture
  ///
  /// the callback fires on the compositor's next paint of that window
  frame_window: Option<usize>,
}

impl Screencopy {
  pub(super) const fn new(mgr: ZwlrScreencopyManagerV1) -> Self {
    Self {
      mgr,
      capture: None,
      last: None,
      frame_window: None,
    }
  }

  /// any callback on the armed surface means it painted, so the
  /// magnifier's own callback is spent or about to be
  pub(super) const fn painted(&mut self, window: usize) {
    if let Some(w) = self.frame_window
      && w == window
    {
      self.frame_window = None;
    }
  }
}

/// one in-flight region capture
///
/// requested around the cursor, uploaded into the placement's texture at
/// its own physical coordinates when Ready so the magnifier's
/// absolute-texel sampling works unchanged
struct MagCapture {
  frame: ZwlrScreencopyFrameV1,
  window: usize,
  /// physical texel origin the captured region uploads to
  phys_origin: (u32, u32),
  /// shm params from the Buffer event
  ///
  /// the buffer itself is created on BufferDone (or immediately pre-v3).
  /// still `None` then means the output offered no decodable format
  shm_params: Option<(u32, u32, u32, wl_shm::Format, usize)>,
  buffer: Option<Buffer>,
  y_invert: bool,
}

fn screencopy(state: &mut AppState) -> Option<&mut Screencopy> {
  match &mut state.mag.as_mut()?.source {
    Source::Screencopy(sc) => Some(sc),
    Source::Ext(_) => None,
  }
}

/// requests the next region capture
///
/// does nothing while one is in flight. the Ready and Failed handlers clear
/// the in-flight slot and arm a frame callback for the next capture, so
/// captures pace themselves at about the compositor's rate. a capture that
/// can never succeed turns the magnifier off instead
pub(super) fn request(state: &mut AppState, target: &Target) {
  let AppState {
    mag: Some(Magnifier {
      source: Source::Screencopy(sc),
      ..
    }),
    qh,
    ..
  } = state
  else {
    return;
  };
  if sc.capture.is_some()
    || sc
      .last
      .is_some_and(|t| t.elapsed() < Duration::from_millis(15))
  {
    return;
  }
  let region = target.region;
  tracing::trace!(
    window = target.window,
    ?region,
    "magnifier capture requested"
  );
  // cursor excluded: its sprite would sit exactly on the pixels being
  // magnified
  let frame = sc.mgr.capture_output_region(
    0,
    &target.wl_output,
    region.min_x as i32,
    region.min_y as i32,
    region.width() as i32,
    region.height() as i32,
    qh,
    (),
  );
  sc.capture = Some(MagCapture {
    frame,
    window: target.window,
    phys_origin: target.phys_origin(),
    shm_params: None,
    buffer: None,
    y_invert: false,
  });
}

/// writes a Ready capture into the placement texture
///
/// reorders the shm bytes to rgba and writes them at the region's own
/// physical origin
fn finish(state: &mut AppState) {
  let Some(sc) = screencopy(state) else {
    return;
  };
  let Some(cap) = sc.capture.take() else {
    return;
  };
  sc.last = Some(Instant::now());
  cap.frame.destroy();
  // the next capture waits for the compositor's next paint. the poll
  // timer covers paints that fire no frame callback
  arm_frame(state, cap.window);
  let (Some((w, h, stride, format, _)), Some(buffer)) = (cap.shm_params, cap.buffer) else {
    return;
  };
  let Some(canvas) = state
    .mag
    .as_mut()
    .and_then(|m| m.pool.as_mut())
    .and_then(|pool| buffer.canvas(pool))
  else {
    return;
  };
  let rgba = yip_capture::shm::decode_rows(canvas, w, h, stride, format, cap.y_invert)
    .expect("the buffer event admits only layouts a pool of this size decodes");
  upload(state, cap.window, cap.phys_origin, (w, h), rgba);
}

/// arms one frame callback that triggers the next capture
///
/// with the empty commit that latches it, so the compositor's next paint
/// triggers the capture
fn arm_frame(state: &mut AppState, window: usize) {
  let AppState {
    mag: Some(Magnifier {
      source: Source::Screencopy(sc),
      ..
    }),
    qh,
    windows,
    outcome: None,
    ..
  } = state
  else {
    return;
  };
  if sc.frame_window.is_some() {
    return;
  }
  let Some(surface) = windows.get(window).map(|w| w.overlay.wl_surface()) else {
    return;
  };
  surface.frame(qh, surface.clone());
  surface.commit();
  sc.frame_window = Some(window);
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
    let Some(cap) = screencopy(state)
      .and_then(|sc| sc.capture.as_mut())
      // a stale frame from a capture we already abandoned
      .filter(|c| &c.frame == frame)
    else {
      return;
    };
    match event {
      zwlr_screencopy_frame_v1::Event::Buffer {
        format,
        width,
        height,
        stride,
      } => {
        // a format value the bindings don't know is one we can't decode.
        // the layout is the compositor's word, checked before any buffer
        // is sized from it
        if let WEnum::Value(format) = format
          && let Ok(size) = yip_capture::shm::pool_size(width, height, stride, format)
        {
          cap.shm_params = Some((width, height, stride, format, size));
        }
        // pre-v3 there is no BufferDone and this is the only offer, so
        // copy or give up straight away
        if frame.version() < 3 {
          copy_buffer(state);
        }
      }
      zwlr_screencopy_frame_v1::Event::BufferDone => copy_buffer(state),
      zwlr_screencopy_frame_v1::Event::Flags { flags } => {
        cap.y_invert = flags
          .into_result()
          .is_ok_and(|f| f.contains(zwlr_screencopy_frame_v1::Flags::YInvert));
      }
      zwlr_screencopy_frame_v1::Event::Ready { .. } => finish(state),
      zwlr_screencopy_frame_v1::Event::Failed => {
        // transient (output redrawing during a mode change)
        tracing::trace!("magnifier capture failed, retrying on the next paint");
        retry(state);
      }
      _ => {}
    }
  }
}

/// creates the shm buffer for the advertised params and starts the copy
///
/// gives up for the rest of the pick when the copy can never happen,
/// since a retry on every paint would only keep yip and the compositor busy
fn copy_buffer(state: &mut AppState) {
  let Some(cap) = screencopy(state).and_then(|sc| sc.capture.as_ref()) else {
    return;
  };
  let window = cap.window;
  let Some((w, h, stride, format, size)) = cap.shm_params else {
    // an output's shm formats don't change during a pick
    tracing::warn!(
      window,
      "live magnifier off on this output: no decodable shm layout"
    );
    state.windows[window].mag_off = true;
    drop_capture(state);
    return;
  };
  let Some(pool) = pool(state, size) else {
    drop_capture(state);
    return;
  };
  match pool.create_buffer(w as i32, h as i32, stride as i32, format) {
    Ok((buffer, _canvas)) => {
      let cap = screencopy(state)
        .and_then(|sc| sc.capture.as_mut())
        .expect("a capture is in flight");
      cap.frame.copy(buffer.wl_buffer());
      cap.buffer = Some(buffer);
    }
    Err(e) => {
      // growing the memfd can fail under memory pressure that passes
      tracing::debug!("magnifier shm buffer, retrying on the next paint: {e}");
      retry(state);
    }
  }
}

/// abandons the in-flight capture and retries on its window's next paint
///
/// stamps `last` like a completed capture, so the backstop paces a
/// compositor that fires no frame callback
fn retry(state: &mut AppState) {
  let Some(sc) = screencopy(state) else {
    return;
  };
  sc.last = Some(Instant::now());
  if let Some(cap) = sc.capture.take() {
    cap.frame.destroy();
    arm_frame(state, cap.window);
  }
}

/// destroys the in-flight capture without asking for another
fn drop_capture(state: &mut AppState) {
  if let Some(cap) = screencopy(state).and_then(|sc| sc.capture.take()) {
    cap.frame.destroy();
  }
}
