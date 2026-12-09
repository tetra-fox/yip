//! magnifier pixels from an ext-image-copy-capture session per output
//!
//! each session captures its whole output into one of two shm buffers in
//! turn. the last ready one stays readable while the next capture waits,
//! which it does until the output's content changes, so the region around
//! a moved cursor shows from the last ready frame without waiting on one

use std::collections::HashMap;
use std::time::Instant;

use smithay_client_toolkit::shm::slot::Buffer;
use wayland_client::globals::GlobalList;
use wayland_client::{Connection, Dispatch, QueueHandle, WEnum, protocol::wl_shm};
use wayland_protocols::ext::image_capture_source::v1::client::{
  ext_image_capture_source_v1::ExtImageCaptureSourceV1,
  ext_output_image_capture_source_manager_v1::ExtOutputImageCaptureSourceManagerV1,
};
use wayland_protocols::ext::image_copy_capture::v1::client::{
  ext_image_copy_capture_frame_v1::{self, ExtImageCopyCaptureFrameV1},
  ext_image_copy_capture_manager_v1::{ExtImageCopyCaptureManagerV1, Options},
  ext_image_copy_capture_session_v1::{self, ExtImageCopyCaptureSessionV1},
};

use yip_capture::BufferTransform;

use super::{Magnifier, POLL_INTERVAL, Source, Target, pool, upload};
use crate::picker::wayland::AppState;

pub(super) struct Ext {
  sources: ExtOutputImageCaptureSourceManagerV1,
  capture: ExtImageCopyCaptureManagerV1,
  /// by picker window, opened when the cursor first reaches its output
  sessions: HashMap<usize, Session>,
}

impl Ext {
  pub(super) fn bind(globals: &GlobalList, qh: &QueueHandle<AppState>) -> Option<Self> {
    Some(Self {
      sources: globals.bind(qh, 1..=1, ()).ok()?,
      capture: globals.bind(qh, 1..=1, ()).ok()?,
      sessions: HashMap::new(),
    })
  }
}

struct Session {
  source: ExtImageCaptureSourceV1,
  session: ExtImageCopyCaptureSessionV1,
  /// the buffer constraints, complete once `constraints_done`
  buffer_size: (u32, u32),
  formats: Vec<wl_shm::Format>,
  constraints_done: bool,
  /// allocated on the first capture after the constraints are complete
  buffers: Vec<SessionBuffer>,
  /// the buffer holding the last ready frame
  front: Option<Front>,
  in_flight: Option<InFlight>,
  /// when the last capture failed, which holds off the next one a poll
  /// interval so a failing compositor doesn't keep yip busy. new
  /// constraints lift it
  failed_at: Option<Instant>,
  /// the region and front generation last decoded, which a repeat request
  /// skips
  decoded: Option<((u32, u32, u32, u32), u64)>,
}

struct SessionBuffer {
  buffer: Buffer,
  stride: u32,
  format: wl_shm::Format,
  /// damage the next capture into this buffer must report
  ///
  /// what changed since it was last captured, while the other buffer took
  /// the frames. the whole buffer before its first capture
  owed: Option<Damage>,
}

#[derive(Clone, Copy)]
struct Front {
  buffer: usize,
  transform: BufferTransform,
  generation: u64,
}

struct InFlight {
  frame: ExtImageCopyCaptureFrameV1,
  buffer: usize,
  transform: BufferTransform,
  damage: Option<Damage>,
}

/// a damage bounding box in buffer pixels, `(x0, y0, x1, y1)` exclusive
///
/// a bounding box over-reports, which the protocol allows: the compositor
/// copies at least what's reported
#[derive(Clone, Copy)]
struct Damage(i32, i32, i32, i32);

impl Damage {
  fn union(a: Option<Self>, b: Self) -> Self {
    match a {
      None => b,
      Some(a) => Self(a.0.min(b.0), a.1.min(b.1), a.2.max(b.2), a.3.max(b.3)),
    }
  }
}

fn ext(state: &mut AppState) -> Option<&mut Ext> {
  match &mut state.mag.as_mut()?.source {
    Source::Ext(ext) => Some(ext),
    Source::Screencopy(_) => None,
  }
}

/// shows the region around the cursor from the last ready frame, and keeps
/// one capture in flight on the cursor's output
pub(super) fn request(state: &mut AppState, target: &Target) {
  let window = target.window;
  let AppState {
    mag:
      Some(Magnifier {
        source:
          Source::Ext(Ext {
            sources,
            capture,
            sessions,
          }),
        ..
      }),
    qh,
    ..
  } = state
  else {
    return;
  };
  let session = sessions.entry(window).or_insert_with(|| {
    tracing::debug!(window, "magnifier capture session opened");
    let source = sources.create_source(&target.wl_output, qh, ());
    // cursor excluded: its sprite would sit exactly on the pixels being
    // magnified
    let session = capture.create_session(&source, Options::empty(), qh, window);
    Session {
      source,
      session,
      buffer_size: (0, 0),
      formats: Vec::new(),
      constraints_done: false,
      buffers: Vec::new(),
      front: None,
      in_flight: None,
      failed_at: None,
      decoded: None,
    }
  });
  if !session.constraints_done {
    return;
  }
  if session.buffers.is_empty() && !allocate(state, window) {
    return;
  }
  start_capture(state, window);
  show_region(state, target);
}

/// allocates the session's two buffers, false when it can't
fn allocate(state: &mut AppState, window: usize) -> bool {
  let Some(session) = ext(state).and_then(|e| e.sessions.get(&window)) else {
    return false;
  };
  let (w, h) = session.buffer_size;
  let Some((format, bytes_per_pixel)) = session
    .formats
    .iter()
    .find_map(|&f| Some((f, yip_capture::shm::bytes_per_pixel(f)?)))
  else {
    // an output's shm formats don't change during a pick
    tracing::warn!(
      window,
      "live magnifier off on this output: no decodable shm format"
    );
    close(state, window);
    return false;
  };
  // the size is the compositor's word, checked before a buffer is sized from it
  let layout = w.checked_mul(bytes_per_pixel).and_then(|stride| {
    let size = yip_capture::shm::pool_size(w, h, stride, format).ok()?;
    Some((stride, size))
  });
  let Some((stride, size)) = layout else {
    tracing::warn!(
      window,
      width = w,
      height = h,
      "live magnifier off on this output: no shm pool fits its buffer"
    );
    close(state, window);
    return false;
  };
  let Some(pool) = pool(state, size * 2) else {
    close(state, window);
    return false;
  };
  let mut buffers = Vec::with_capacity(2);
  for _ in 0..2 {
    match pool.create_buffer(w as i32, h as i32, stride as i32, format) {
      Ok((buffer, _canvas)) => buffers.push(SessionBuffer {
        buffer,
        stride,
        format,
        owed: Some(Damage(0, 0, w as i32, h as i32)),
      }),
      Err(e) => {
        // growing the memfd can fail under memory pressure that passes
        tracing::debug!("magnifier shm buffer, retrying on the next request: {e}");
        return false;
      }
    }
  }
  ext(state)
    .and_then(|e| e.sessions.get_mut(&window))
    .expect("the session exists")
    .buffers = buffers;
  true
}

/// captures into the buffer that isn't the front, unless a capture is
/// already in flight
fn start_capture(state: &mut AppState, window: usize) {
  let AppState {
    mag: Some(Magnifier {
      source: Source::Ext(ext),
      ..
    }),
    qh,
    ..
  } = state
  else {
    return;
  };
  let Some(session) = ext.sessions.get_mut(&window) else {
    return;
  };
  if session.in_flight.is_some()
    || session
      .failed_at
      .is_some_and(|t| t.elapsed() < POLL_INTERVAL)
  {
    return;
  }
  let index = session.front.map_or(0, |f| 1 - f.buffer);
  let buffer = &mut session.buffers[index];
  let frame = session.session.create_frame(qh, window);
  frame.attach_buffer(buffer.buffer.wl_buffer());
  if let Some(Damage(x0, y0, x1, y1)) = buffer.owed.take() {
    frame.damage_buffer(x0, y0, x1 - x0, y1 - y0);
  }
  frame.capture();
  session.in_flight = Some(InFlight {
    frame,
    buffer: index,
    transform: BufferTransform::Normal,
    damage: None,
  });
}

/// decodes the cursor's region from the front buffer and uploads it
fn show_region(state: &mut AppState, target: &Target) {
  let window = target.window;
  let Some(mag) = state.mag.as_mut() else {
    return;
  };
  let (Source::Ext(ext), Some(pool)) = (&mut mag.source, mag.pool.as_mut()) else {
    return;
  };
  let Some(session) = ext.sessions.get_mut(&window) else {
    return;
  };
  let Some(front) = session.front else {
    return;
  };
  let (sw, sh) = front.transform.screen_size(session.buffer_size);
  let (x, y) = target.phys_origin();
  if x >= sw || y >= sh {
    return;
  }
  let w = ((target.region.width() * target.scale.0).round() as u32).min(sw - x);
  let h = ((target.region.height() * target.scale.1).round() as u32).min(sh - y);
  let region = (x, y, w, h);
  if session.decoded == Some((region, front.generation)) {
    return;
  }
  let buffer = &session.buffers[front.buffer];
  let Some(canvas) = buffer.buffer.canvas(pool) else {
    return;
  };
  let rgba = match yip_capture::shm::decode_region(
    canvas,
    session.buffer_size,
    buffer.stride,
    buffer.format,
    front.transform,
    region,
  ) {
    Ok(rgba) => rgba,
    Err(e) => {
      tracing::debug!("decoding the magnifier region: {e:#}");
      return;
    }
  };
  session.decoded = Some((region, front.generation));
  upload(state, window, (x, y), (w, h), rgba);
}

/// closes the window's session and turns the magnifier off on its output
fn close(state: &mut AppState, window: usize) {
  state.windows[window].mag_off = true;
  if let Some(session) = ext(state).and_then(|e| e.sessions.remove(&window)) {
    if let Some(f) = session.in_flight {
      f.frame.destroy();
    }
    session.session.destroy();
    session.source.destroy();
  }
}

impl Dispatch<ExtImageCopyCaptureSessionV1, usize> for AppState {
  fn event(
    state: &mut Self,
    proxy: &ExtImageCopyCaptureSessionV1,
    event: ext_image_copy_capture_session_v1::Event,
    &window: &usize,
    _: &Connection,
    _: &QueueHandle<Self>,
  ) {
    use ext_image_copy_capture_session_v1::Event;
    if matches!(event, Event::Stopped) {
      tracing::debug!(window, "magnifier capture session stopped");
      close(state, window);
      return;
    }
    let Some(session) = ext(state)
      .and_then(|e| e.sessions.get_mut(&window))
      .filter(|s| &s.session == proxy)
    else {
      return;
    };
    // a constraint after done starts a new set, after a resize or mode
    // change. buffers sized for the old one can't be captured into, and the
    // frame in flight goes with them so its late events don't index the new
    // list and the compositor stops writing into slots the new buffers reuse
    if session.constraints_done && !matches!(event, Event::Done) {
      if let Some(f) = session.in_flight.take() {
        f.frame.destroy();
      }
      session.constraints_done = false;
      session.formats.clear();
      session.buffers.clear();
      session.front = None;
      session.decoded = None;
    }
    match event {
      Event::BufferSize { width, height } => session.buffer_size = (width, height),
      Event::ShmFormat {
        format: WEnum::Value(format),
      } => session.formats.push(format),
      Event::Done => {
        session.constraints_done = true;
        session.failed_at = None;
        super::request_mag_capture(state);
      }
      _ => {}
    }
  }
}

impl Dispatch<ExtImageCopyCaptureFrameV1, usize> for AppState {
  fn event(
    state: &mut Self,
    proxy: &ExtImageCopyCaptureFrameV1,
    event: ext_image_copy_capture_frame_v1::Event,
    &window: &usize,
    _: &Connection,
    _: &QueueHandle<Self>,
  ) {
    use ext_image_copy_capture_frame_v1::Event;
    let Some(session) = ext(state).and_then(|e| e.sessions.get_mut(&window)) else {
      return;
    };
    let Some(in_flight) = session.in_flight.as_mut().filter(|f| &f.frame == proxy) else {
      return;
    };
    match event {
      Event::Transform {
        transform: WEnum::Value(t),
      } => in_flight.transform = t.into(),
      Event::Damage {
        x,
        y,
        width,
        height,
      } => {
        in_flight.damage = Some(Damage::union(
          in_flight.damage,
          Damage(x, y, x + width, y + height),
        ));
      }
      Event::Ready => {
        let done = session.in_flight.take().expect("matched above");
        done.frame.destroy();
        // the other buffer missed this frame's changes
        let other = &mut session.buffers[1 - done.buffer];
        if let Some(d) = done.damage {
          other.owed = Some(Damage::union(other.owed, d));
        }
        let generation = session.front.map_or(0, |f| f.generation + 1);
        session.front = Some(Front {
          buffer: done.buffer,
          transform: done.transform,
          generation,
        });
        super::request_mag_capture(state);
      }
      Event::Failed { reason } => {
        let done = session.in_flight.take().expect("matched above");
        done.frame.destroy();
        // the buffer's contents are undefined now, so it owes everything
        let (w, h) = session.buffer_size;
        session.buffers[done.buffer].owed = Some(Damage(0, 0, w as i32, h as i32));
        tracing::trace!(window, ?reason, "magnifier capture failed");
        session.failed_at = Some(Instant::now());
      }
      _ => {}
    }
  }
}

wayland_client::delegate_noop!(AppState: ExtOutputImageCaptureSourceManagerV1);
wayland_client::delegate_noop!(AppState: ExtImageCaptureSourceV1);
wayland_client::delegate_noop!(AppState: ExtImageCopyCaptureManagerV1);
