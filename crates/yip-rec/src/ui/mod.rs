//! recording chrome: the border ring and the control panel
//!
//! the panel shows the countdown or elapsed time and has stop and abort
//! buttons. ring and panel draw into one layer surface covering the output,
//! on a thread with its own wayland connection so the capture loop never
//! blocks on ui events. the two sides talk through [`UiControl`]
//!
//! the surface anchors to all four output edges, so its physical origin is
//! exactly the output's and nothing depends on how the compositor rounds a
//! logical position at fractional scale. with wp_viewport the buffer is
//! allocated at the output's exact physical resolution, buffer pixels map 1:1
//! to hardware pixels, and the ring can sit right against the crop with no
//! bleed and no gap. it also sidesteps a Hyprland bug where a 1-logical-px
//! surface at a fractional physical offset is culled outright
//!
//! geometry is in physical pixels. logical units come in with the configure
//! size, pointer positions and window geometry, size the ui elements, and go
//! out at the viewport destination and the input region, where the protocol
//! requires them
//!
//! full-monitor recordings have no outside space for a ring, so they
//! get a transient centered countdown overlay instead.
//! [`UiHandle::begin_recording`] waits for it to be torn down, so capture
//! starts without it
//!
//! chrome failure is never fatal: a compositor without layer-shell
//! records fine, it just gets no on-screen controls (ctrl-c stops)

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result};
use calloop::EventLoop;
use calloop_wayland_source::WaylandSource;
use smithay_client_toolkit::{
  compositor::{CompositorState, Region},
  output::OutputState,
  registry::RegistryState,
  seat::{SeatState, pointer::ThemedPointer},
  shell::{
    WaylandSurface,
    wlr_layer::{Anchor, KeyboardInteractivity, Layer, LayerShell, LayerSurface},
  },
  shm::{
    Shm,
    slot::{Buffer, SlotPool},
  },
};
use wayland_client::{
  Connection, QueueHandle, globals::registry_queue_init, protocol::wl_keyboard::WlKeyboard,
};
use wayland_protocols::wp::viewporter::client::{
  wp_viewport::WpViewport, wp_viewporter::WpViewporter,
};

use yip_render::overlay::{dispatch_error, registry_error, roundtrip_error};

use crate::session::{PHASE_COUNTDOWN, PHASE_DONE, PHASE_RECORDING, UiControl};
use draw::redraw;
use geom::Geom;
pub(crate) use geom::Rect;
use yip_capture::{Compositor, OutputInfo};
use yip_render::frames::Crop;

mod draw;
mod geom;
mod handlers;

pub(crate) enum UiMode {
  /// ring + control panel around a physical crop of the output
  Region { crop: Crop },
  /// ring + control panel around a window, allowed to overlap it
  ///
  /// on Hyprland, KWin, sway and COSMIC both follow the window's geometry.
  /// elsewhere (no compositor ipc for toplevel geometry) they stay where the
  /// window was picked
  Window {
    /// local to the primary output at pick time
    rect: Rect,
    /// the picked window's handle, for geometry lookups while following
    handle: yip_capture::WindowHandle,
  },
  /// transient centered countdown, no chrome while recording
  Fullscreen,
}

pub(crate) struct UiSpec {
  pub compositor: Compositor,
  /// every monitor
  ///
  /// the window-follow chrome re-homes its surface when the window's center
  /// crosses to another one
  pub outputs: Vec<OutputInfo>,
  /// index into `outputs` of the output the chrome starts on
  ///
  /// the recorded output, or the picked window's output
  pub primary: usize,
  pub mode: UiMode,
  /// countdown length in seconds
  pub countdown: u32,
}

pub(crate) struct UiHandle {
  pub control: Arc<UiControl>,
  thread: Option<std::thread::JoinHandle<()>>,
  /// whether the chrome is the fullscreen countdown overlay
  ///
  /// the overlay sits inside the recorded area
  overlay: bool,
}

impl UiHandle {
  /// enters the recording phase
  ///
  /// with the fullscreen countdown overlay this waits for the ui thread to
  /// exit, which it does once the compositor has processed the overlay's
  /// destroy. no frame composited after this returns shows the overlay
  pub(crate) fn begin_recording(&mut self) {
    self.control.phase.store(PHASE_RECORDING, Ordering::Release);
    if self.overlay {
      self.join();
    }
  }

  /// signals the thread to tear down and waits for it
  ///
  /// drop does the same. this exists for eager teardown at a known point
  pub(crate) fn shutdown(mut self) {
    self.finish();
  }

  fn finish(&mut self) {
    self.control.phase.store(PHASE_DONE, Ordering::Release);
    self.join();
  }

  fn join(&mut self) {
    // a panic in the ui thread only warns since chrome failure is never fatal
    if let Some(t) = self.thread.take()
      && t.join().is_err()
    {
      tracing::warn!("recording ui thread panicked");
    }
  }
}

impl Drop for UiHandle {
  fn drop(&mut self) {
    self.finish();
  }
}

pub(crate) fn spawn(spec: UiSpec) -> UiHandle {
  let control = Arc::new(UiControl::new());
  let thread_control = control.clone();
  let overlay = matches!(spec.mode, UiMode::Fullscreen);
  let mode = match spec.mode {
    UiMode::Region { .. } => "region",
    UiMode::Window { .. } => "window",
    UiMode::Fullscreen => "fullscreen",
  };
  let span = tracing::debug_span!("chrome", mode);
  let thread = std::thread::Builder::new()
    .name("rec-ui".into())
    .spawn(move || {
      let _chrome = span.entered();
      if let Err(e) = ui_thread(spec, thread_control) {
        tracing::warn!("recording ui unavailable: {e:#}");
      }
    });
  let thread = match thread {
    Ok(t) => Some(t),
    Err(e) => {
      tracing::warn!("recording ui unavailable: {e}");
      None
    }
  };
  UiHandle {
    control,
    thread,
    overlay,
  }
}

/// moves the chrome to a new surface on output `target`
///
/// replaces any previous surface, which window following needs across
/// monitors. on error the previous surface stays as it was. the new surface
/// has no geometry until its configure arrives
fn rehome_surface(state: &mut UiState, qh: &QueueHandle<UiState>, target: usize) -> Result<()> {
  let name = state.spec.outputs[target]
    .name
    .as_deref()
    .context("the output has no name to find its wl_output by")?;
  let wl_output = state
    .output
    .outputs()
    .find(|o| state.output.info(o).and_then(|i| i.name).as_deref() == Some(name))
    .with_context(|| format!("no wl_output named {name:?}"))?;
  // input region set to the panel's rect after geometry lands. empty
  // until then so nothing is intercepted
  let empty = Region::new(&state.compositor)?;

  drop_surface(state);
  state.geom = None;
  state.buffer = None;
  state.drawn = (u8::MAX, u32::MAX);
  state.clear_rects.clear();
  state.frame_requested = false;
  state.current_output = target;

  let is_region = matches!(
    state.spec.mode,
    UiMode::Region { .. } | UiMode::Window { .. }
  );
  let surface = state.compositor.create_surface(qh);
  let layer = state.layer_shell.create_layer_surface(
    qh,
    surface,
    Layer::Overlay,
    Some(yip_render::overlay::namespace(state.host)),
    Some(&wl_output),
  );
  layer.set_anchor(Anchor::TOP | Anchor::BOTTOM | Anchor::LEFT | Anchor::RIGHT);
  layer.set_exclusive_zone(-1);
  // on-demand: esc works after the user clicks the panel. an exclusive
  // grab would steal the whole keyboard mid-recording. KWin focuses any
  // top or overlay surface that accepts focus as soon as it maps, so there
  // the chrome accepts focus only from a panel click until the keyboard
  // leaves
  layer.set_keyboard_interactivity(if is_region && state.host != Compositor::Kwin {
    KeyboardInteractivity::OnDemand
  } else {
    KeyboardInteractivity::None
  });
  layer.wl_surface().set_input_region(Some(empty.wl_region()));
  if let Some(vp) = &state.viewporter {
    // exact-physical path: buffer at the output's native resolution,
    // viewport maps it onto the surface's logical size
    state.viewport = Some(vp.get_viewport(layer.wl_surface(), qh, ()));
  }
  layer.commit();
  state.layer = Some(layer);
  tracing::debug!(output = ?state.spec.outputs[target].name, "chrome surface created");
  Ok(())
}

/// destroys the chrome surface
///
/// a dropped wayland-client proxy sends no destroy request, so the viewport
/// is destroyed explicitly, before the surface it scales
fn drop_surface(state: &mut UiState) {
  if let Some(vp) = state.viewport.take() {
    vp.destroy();
  }
  state.layer = None;
}

/// sets the surface's input region to the panel
///
/// clicks outside the panel fall through to the desktop. the panel takes
/// pointer input, and keyboard focus when clicked. re-run whenever the panel
/// moves
fn apply_input_region(state: &mut UiState) -> Result<()> {
  state.input_region_stale = false;
  let Some(layer) = state.layer.as_ref() else {
    return Ok(());
  };
  let Some(geom) = state.geom.as_ref() else {
    return Ok(());
  };
  let region = Region::new(&state.compositor)?;
  if let Some(panel) = &geom.panel {
    // physical -> logical, rounded outward so the whole panel is
    // clickable
    let scale = geom.scale;
    let lx = (f64::from(panel.x.max(0) as u32) / scale).floor() as i32;
    let ly = (f64::from(panel.y.max(0) as u32) / scale).floor() as i32;
    let lw = (f64::from(panel.w) / scale).ceil() as i32 + 1;
    let lh = (f64::from(panel.h) / scale).ceil() as i32 + 1;
    region.add(lx, ly, lw, lh);
  }
  layer
    .wl_surface()
    .set_input_region(Some(region.wl_region()));
  layer.commit();
  Ok(())
}

/// moves the chrome along with the recorded window's geometry
///
/// the geometry comes from the compositor's ipc
fn track_window(state: &mut UiState, qh: &QueueHandle<UiState>) {
  let UiMode::Window { handle, .. } = &state.spec.mode else {
    return;
  };
  let Some(desk) = &mut state.desk else {
    return;
  };
  if state
    .last_track_poll
    .is_some_and(|t| t.elapsed() < Duration::from_millis(30))
  {
    return;
  }
  state.last_track_poll = Some(Instant::now());
  if state.geom.is_none() {
    return;
  }
  // an error means the window closed or the compositor can't say. the chrome
  // stays where it was
  let window = match desk.window_rect(handle) {
    Ok(window) => window,
    Err(e) => {
      tracing::trace!("no window geometry: {e:#}");
      return;
    }
  };
  // the surface re-homes when the window's center crosses monitors:
  // a layer surface binds to one output at creation, so following
  // across is destroy-and-recreate (a one-frame blink, only during a
  // crossing)
  let (cx, cy) = window.center();
  let target = state
    .spec
    .outputs
    .iter()
    .position(|o| o.contains_logical(cx, cy));
  if target != state.failed_home {
    state.failed_home = None;
  }
  if let Some(target) = target
    && target != state.current_output
    && state.failed_home.is_none()
  {
    tracing::debug!(
      from = ?state.spec.outputs[state.current_output].name,
      to = ?state.spec.outputs[target].name,
      "window crossed outputs, re-homing the chrome"
    );
    match rehome_surface(state, qh, target) {
      // geometry rebuilds on the new surface's configure. placement
      // happens on the next track tick
      Ok(()) => return,
      // the chrome keeps following from the output it is on, where the
      // panel clamps on-screen and stays usable
      Err(e) => {
        tracing::warn!("moving chrome to another output: {e:#}");
        state.failed_home = Some(target);
      }
    }
  }
  let Some(geom) = state.geom.as_mut() else {
    return;
  };
  let out = &state.spec.outputs[state.current_output];
  let (ox, oy) = (out.logical_x, out.logical_y);
  let s = geom.scale;
  // signed on purpose: a window hanging off the top or left of the
  // output has negative local coords, and clamping them here invents
  // a phantom window whose placement lands nowhere near the real one
  let rect = Rect {
    x: ((window.min_x - f64::from(ox)) * s).round() as i32,
    y: ((window.min_y - f64::from(oy)) * s).round() as i32,
    w: (window.width() * s).round() as u32,
    h: (window.height() * s).round() as u32,
  };
  let Some(vacated) = geom.follow(&rect, out) else {
    return;
  };
  tracing::trace!(?rect, "chrome followed the window");
  // blank everything at its old spot on the next draw and repaint at
  // the new one. the input region moves with the panel
  state.clear_rects.extend(vacated);
  state.drawn = (u8::MAX, u32::MAX);
  state.input_region_stale = true;
}

struct UiState {
  registry: RegistryState,
  output: OutputState,
  compositor: CompositorState,
  seat: SeatState,
  shm: Shm,
  layer_shell: LayerShell,
  pool: SlotPool,

  spec: UiSpec,
  control: Arc<UiControl>,

  layer: Option<LayerSurface>,
  viewport: Option<WpViewport>,
  /// chrome geometry, `None` until the current surface's configure
  geom: Option<Geom>,
  /// the attached shm buffer
  ///
  /// redrawn in place once the server releases it. a dropped buffer the
  /// server still holds keeps its pool region until the release
  buffer: Option<Buffer>,
  /// the next draw starts from an empty buffer and damages all of it
  ///
  /// set whenever geometry is built: the surface has shown nothing yet, or a
  /// reconfigure moved the chrome with no clear rects for where it was
  repaint_all: bool,

  pointer: Option<ThemedPointer>,
  keyboard: Option<WlKeyboard>,
  /// pointer position in physical px while over the panel
  panel_pointer: Option<(f64, f64)>,

  /// last drawn (phase, animation step), to skip no-op redraws
  drawn: (u8, u32),
  /// chrome pixels to blank on the next draw
  ///
  /// the window-follow ring and panel moved away from here
  clear_rects: Vec<Rect>,
  /// the input region no longer matches the panel position
  input_region_stale: bool,
  /// a wl_surface.frame callback fired since the last track
  ///
  /// the compositor painted, so the followed window may have moved
  frame_due: bool,
  /// a frame callback is registered and has not fired yet
  frame_requested: bool,
  /// a queued frame request still needs a commit to latch
  needs_commit: bool,
  /// last window-geometry poll, for rate-limiting
  ///
  /// the frame callback can fire at 60 Hz or more, and each query serializes
  /// every client of the compositor's ipc socket. unthrottled polling starves
  /// other ipc users, this thread included
  last_track_poll: Option<Instant>,
  /// index into spec.outputs of the surface's current home
  current_output: usize,
  /// the output a re-home failed for
  ///
  /// not retried while the window stays on it, so a failure warns once per
  /// crossing
  failed_home: Option<usize>,
  viewporter: Option<WpViewporter>,
  /// read once from this connection's registry and reused by every re-home
  host: Compositor,
  /// the compositor's introspection, `None` when the chrome can't follow
  ///
  /// without it the chrome stays where the window was picked
  desk: Option<Box<dyn crate::compositor::CompositorInfo>>,
}

impl UiState {
  fn phase(&self) -> u8 {
    self.control.phase.load(Ordering::Acquire)
  }

  /// returns the time left in the countdown on the session's clock
  ///
  /// the whole countdown until the session starts it
  fn countdown_left(&self) -> Duration {
    let whole = Duration::from_secs(self.spec.countdown.into());
    self
      .control
      .countdown_end
      .get()
      .map_or(whole, |end| end.saturating_duration_since(Instant::now()))
  }

  /// returns the time since the instant video frame 0 stands for
  ///
  /// zero until the encoder starts
  fn recording_elapsed(&self) -> Duration {
    self
      .control
      .recording_start
      .get()
      .map_or(Duration::ZERO, Instant::elapsed)
  }

  /// whether the chrome has nothing left to show
  ///
  /// true once the recording ended, or once it started when the chrome is the
  /// countdown overlay, which would be in the frames
  fn finished(&self) -> bool {
    match self.phase() {
      PHASE_DONE => true,
      PHASE_RECORDING => matches!(self.spec.mode, UiMode::Fullscreen),
      _ => false,
    }
  }

  /// cancels during the countdown and stops (saves) while recording
  ///
  /// esc runs it
  fn request_cancel_or_stop(&self) {
    match self.phase() {
      PHASE_COUNTDOWN => self.control.cancel.store(true, Ordering::Release),
      PHASE_RECORDING => self.control.stop.store(true, Ordering::Release),
      _ => {}
    }
  }

  /// switches the chrome's keyboard interactivity in a commit of its own
  ///
  /// the attached buffer stays as it is
  fn set_keyboard_interactivity(&self, interactivity: KeyboardInteractivity) {
    if let Some(layer) = &self.layer {
      layer.set_keyboard_interactivity(interactivity);
      layer.commit();
    }
  }

  fn request_abort(&self) {
    match self.phase() {
      PHASE_COUNTDOWN => self.control.cancel.store(true, Ordering::Release),
      PHASE_RECORDING => self.control.abort.store(true, Ordering::Release),
      _ => {}
    }
  }
}

/// the redraw cadence
///
/// the elapsed readout at 0.1s precision and the countdown ring animation
/// both step at it
const TICK: Duration = Duration::from_millis(100);
/// how long the compositor gets to configure the first surface
const CONFIGURE_TIMEOUT: Duration = Duration::from_secs(2);

fn ui_thread(spec: UiSpec, control: Arc<UiControl>) -> Result<()> {
  let conn = Connection::connect_to_env().context("connecting to wayland")?;
  let (globals, mut event_queue) = registry_queue_init::<UiState>(&conn)
    .map_err(registry_error)
    .context("listing wayland globals")?;
  let qh: QueueHandle<UiState> = event_queue.handle();

  let registry = RegistryState::new(&globals);
  let output = OutputState::new(&globals, &qh);
  let compositor = CompositorState::bind(&globals, &qh).context("binding wl_compositor")?;
  let seat = SeatState::new(&globals, &qh);
  let shm = Shm::bind(&globals, &qh).context("binding wl_shm")?;
  // a fullscreen toplevel can't stand in on GNOME: mutter backs every
  // fullscreen window that isn't opaque with black, which would cover the
  // recording
  let layer_shell = LayerShell::bind(&globals, &qh)
    .context("binding zwlr_layer_shell_v1, which the recording ui needs. stop with Ctrl-C")?;
  let viewporter: Option<WpViewporter> = globals.bind(&qh, 1..=1, ()).ok();
  let host = spec.compositor;
  let pool = SlotPool::new(4096, &shm).context("creating the shm pool")?;

  // only window mode asks, and detecting can cost a D-Bus round trip
  let desk = matches!(spec.mode, UiMode::Window { .. })
    .then(|| crate::compositor::detect(host))
    .flatten();
  tracing::debug!(
    ?host,
    viewporter = viewporter.is_some(),
    follows_window = desk.is_some(),
    "chrome connected"
  );
  let current_output = spec.primary;
  let mut state = UiState {
    registry,
    output,
    compositor,
    seat,
    shm,
    layer_shell,
    pool,
    spec,
    control,
    layer: None,
    viewport: None,
    geom: None,
    buffer: None,
    repaint_all: false,
    pointer: None,
    keyboard: None,
    panel_pointer: None,
    drawn: (u8::MAX, u32::MAX),
    clear_rects: Vec::new(),
    input_region_stale: false,
    frame_due: false,
    frame_requested: false,
    needs_commit: false,
    last_track_poll: None,
    current_output,
    failed_home: None,
    viewporter: None,
    host,
    desk,
  };

  // two roundtrips: globals list, then per-output metadata (names)
  event_queue
    .roundtrip(&mut state)
    .map_err(roundtrip_error)
    .context("reading wayland globals")?;
  event_queue
    .roundtrip(&mut state)
    .map_err(roundtrip_error)
    .context("reading output metadata")?;

  state.viewporter = viewporter;
  let mut event_loop: EventLoop<UiState> =
    EventLoop::try_new().context("creating the chrome's event loop")?;
  WaylandSource::new(conn.clone(), event_queue)
    .insert(event_loop.handle())
    .map_err(|e| std::io::Error::from(e.error))
    .context("watching the wayland socket")?;
  let shown = show(&mut event_loop, &mut state, &conn, &qh);
  drop_surface(&mut state);
  // begin_recording returns when this thread exits and promises the
  // overlay is gone, so wait for the compositor to process the destroy
  let torn_down = conn.roundtrip().context("tearing down the chrome");
  shown?;
  torn_down?;
  Ok(())
}

/// creates the chrome surface and runs it until the chrome is finished
fn show(
  event_loop: &mut EventLoop<UiState>,
  state: &mut UiState,
  conn: &Connection,
  qh: &QueueHandle<UiState>,
) -> Result<()> {
  rehome_surface(state, qh, state.current_output)?;

  // pump until the first configure builds geometry, then draw
  let deadline = Instant::now() + CONFIGURE_TIMEOUT;
  while state.geom.is_none() && !state.finished() {
    if state.layer.is_none() {
      anyhow::bail!("the compositor closed the chrome surface before configuring it");
    }
    let left = deadline.saturating_duration_since(Instant::now());
    if left.is_zero() {
      anyhow::bail!("the compositor never configured the chrome surface");
    }
    event_loop
      .dispatch(left, state)
      .map_err(|e| dispatch_error(conn, e))
      .context("dispatching wayland events")?;
  }
  apply_input_region(state)?;

  while !state.finished() {
    let phase = state.phase();
    // track at the display's paint cadence: a moving window causes
    // paints, each paint fires our frame callback, and we re-poll
    // its geometry then. the TICK wait below still bounds
    // the readout tick when the screen is static
    let tracking = matches!(state.spec.mode, UiMode::Window { .. }) && state.desk.is_some();
    if tracking && std::mem::take(&mut state.frame_due) {
      track_window(state, qh);
      if state.input_region_stale {
        // best effort: a failed region rebuild leaves the old one
        if let Err(e) = apply_input_region(state) {
          tracing::warn!("moving panel input region: {e:#}");
        }
      }
    }
    if tracking
      && !state.frame_requested
      && let Some(layer) = &state.layer
    {
      let surface = layer.wl_surface();
      surface.frame(qh, surface.clone());
      state.frame_requested = true;
      // the callback latches on the next commit. redraw commits
      // when content changed, and the empty commit covers the
      // static case
      state.needs_commit = true;
    }
    let drew = redraw(state, phase);
    if std::mem::take(&mut state.needs_commit) && !drew {
      // nothing repainted. an empty commit still latches the
      // pending frame request
      if let Some(layer) = &state.layer {
        layer.wl_surface().commit();
      }
    }
    event_loop
      .dispatch(TICK, state)
      .map_err(|e| dispatch_error(conn, e))
      .context("dispatching wayland events")?;
  }
  Ok(())
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn begin_recording_waits_for_the_overlay_teardown() {
    let control = Arc::new(UiControl::new());
    let torn_down = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let thread = {
      let (control, torn_down) = (control.clone(), torn_down.clone());
      // stands in for the ui thread: it tears the overlay down some time
      // after it sees the recording phase
      std::thread::spawn(move || {
        while control.phase.load(Ordering::Acquire) == PHASE_COUNTDOWN {
          std::thread::yield_now();
        }
        std::thread::sleep(Duration::from_millis(50));
        torn_down.store(true, Ordering::Release);
      })
    };
    let mut handle = UiHandle {
      control,
      thread: Some(thread),
      overlay: true,
    };
    handle.begin_recording();
    assert!(torn_down.load(Ordering::Acquire));
  }
}
