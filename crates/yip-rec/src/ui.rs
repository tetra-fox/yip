//! recording chrome: the border ring and the control panel
//!
//! the panel shows the countdown or elapsed time and has stop and abort
//! buttons. ring and panel draw into one layer surface covering the output,
//! on a thread with its own wayland connection so the capture loop never
//! blocks on ui events. the two sides talk through [`UiControl`].
//!
//! the surface anchors to all four output edges, so its physical origin is
//! exactly the output's and nothing depends on how the compositor rounds a
//! logical position at fractional scale. with wp_viewport the buffer is
//! allocated at the output's exact physical resolution, buffer pixels map 1:1
//! to hardware pixels, and the ring can sit right against the crop with no
//! bleed and no gap. it also sidesteps a Hyprland bug where a 1-logical-px
//! surface at a fractional physical offset is culled outright.
//!
//! geometry is in physical pixels. logical units come in with the configure
//! size, pointer positions and window geometry, size the ui elements, and go
//! out at the viewport destination and the input region, where the protocol
//! requires them
//!
//! full-monitor recordings have no outside space for a ring, so they
//! get a transient centered countdown overlay instead.
//! [`UiHandle::begin_recording`] waits for it to be torn down, so capture
//! starts without it.
//!
//! chrome failure is never fatal: a compositor without layer-shell
//! records fine, it just gets no on-screen controls (ctrl-c stops)

use std::os::fd::AsRawFd as _;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result};
use smithay_client_toolkit::{
  compositor::{CompositorHandler, CompositorState, Region},
  delegate_compositor, delegate_keyboard, delegate_layer, delegate_output, delegate_pointer,
  delegate_registry, delegate_seat, delegate_shm,
  output::{OutputHandler, OutputState},
  registry::{ProvidesRegistryState, RegistryState},
  registry_handlers,
  seat::{
    Capability, SeatHandler, SeatState,
    keyboard::{KeyEvent, KeyboardHandler, Keysym, Modifiers as SctkModifiers},
    pointer::{
      BTN_LEFT, CursorIcon, PointerEvent, PointerEventKind, PointerHandler, ThemeSpec,
      ThemedPointer,
    },
  },
  shell::{
    WaylandSurface,
    wlr_layer::{
      Anchor, KeyboardInteractivity, Layer, LayerShell, LayerShellHandler, LayerSurface,
      LayerSurfaceConfigure,
    },
  },
  shm::{
    Shm, ShmHandler,
    slot::{Buffer, SlotPool},
  },
};
use wayland_client::{
  Connection, EventQueue, QueueHandle,
  backend::WaylandError,
  delegate_noop,
  globals::registry_queue_init,
  protocol::{
    wl_keyboard::WlKeyboard, wl_output::WlOutput, wl_pointer::WlPointer, wl_seat::WlSeat, wl_shm,
    wl_surface::WlSurface,
  },
};
use wayland_protocols::wp::viewporter::client::{
  wp_viewport::WpViewport, wp_viewporter::WpViewporter,
};

use yip_render::overlay::{Host, integer_buffer_scale};

use super::session::{PHASE_COUNTDOWN, PHASE_DONE, PHASE_RECORDING, UiControl};
use yip_capture::OutputInfo;
use yip_render::frames::Crop;

pub(crate) enum UiMode {
  /// ring + control panel around a physical crop of the output
  Region { crop: Crop },
  /// ring + control panel around a window, allowed to overlap it
  ///
  /// on Hyprland and KWin both follow the window's geometry. elsewhere (no
  /// compositor ipc for toplevel geometry) they stay where the window was
  /// picked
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
    if let Some(t) = self.thread.take() {
      // a panic in the ui thread is discarded since chrome failure is
      // never fatal
      let _ = t.join();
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
  let thread = std::thread::Builder::new()
    .name("rec-ui".into())
    .spawn(move || {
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

// ui element sizes in logical units so apparent size holds across
// display densities. `Geom::px` scales them to physical
const PANEL_W: f64 = 148.0;
const PANEL_H: f64 = 32.0;
/// gap between the ring and the panel
const PANEL_GAP: f64 = 6.0;
const TEXT_AREA_W: f64 = 88.0;
/// (x, y, w, h) of the stop button inside the panel
const STOP_RECT: (f64, f64, f64, f64) = (88.0, 4.0, 26.0, 24.0);
/// (x, y, w, h) of the abort button inside the panel
const ABORT_RECT: (f64, f64, f64, f64) = (118.0, 4.0, 26.0, 24.0);
const OVERLAY_W: f64 = 260.0;
const OVERLAY_H: f64 = 104.0;

const COLOR_WHITE: u32 = 0xFFFF_FFFF;
const COLOR_LIGHT_BLUE: u32 = 0xFF7A_B8F5;
const COLOR_GREEN: u32 = 0xFF34_C759;
const COLOR_PANEL_BG: u32 = 0xFF1C_1C1E;
const COLOR_PANEL_OUTLINE: u32 = 0xFF3F_3F44;
const COLOR_HOVER: u32 = 0xFF34_3438;
const COLOR_TEXT: u32 = 0xFFF2_F2F2;
const COLOR_GRAY: u32 = 0xFF6A_6A6A;
const COLOR_RED: u32 = 0xFFE0_5050;

/// a rectangle in physical pixels, possibly past the output's edges
///
/// the origin is signed since windows can hang off any screen edge.
/// drawing clips
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) struct Rect {
  pub x: i32,
  pub y: i32,
  pub w: u32,
  pub h: u32,
}

impl Rect {
  const ZERO: Self = Self {
    x: 0,
    y: 0,
    w: 0,
    h: 0,
  };

  const fn contains(&self, px: f64, py: f64) -> bool {
    px >= self.x as f64
      && px < (self.x + self.w as i32) as f64
      && py >= self.y as f64
      && py < (self.y + self.h as i32) as f64
  }
}

/// chrome geometry in physical pixels
///
/// built on each configure of the surface, whose logical size gives the
/// physical-per-logical ratio that sizes ui elements. window following moves
/// the ring and panel
struct Geom {
  /// physical px per logical px, for element sizes and pointer positions
  scale: f64,
  /// wl_surface buffer scale: 1 with a viewport, else the integer scale
  buffer_scale: u32,
  /// buffer px per physical px: 1.0 with a viewport, else at least 1.0
  ratio: f64,
  /// ring line thickness
  border: u32,
  /// space between the target and the ring
  ///
  /// zero with a viewport, where buffer pixels are hardware pixels and nothing
  /// can bleed. one border width on the fallback, where the compositor's
  /// downsampling can smear a fraction of the line into the neighboring
  /// physical pixel
  gap: u32,
  ring: Vec<Rect>,
  panel: Option<Rect>,
  stop: Rect,
  abort: Rect,
  overlay: Rect,
}

fn build_geom(spec: &UiSpec, out_idx: usize, logical: (u32, u32), exact: bool) -> Geom {
  let out = &spec.outputs[out_idx];
  let (out_w, out_h) = (out.physical_width as i32, out.physical_height as i32);
  let scale = f64::from(out.physical_width) / f64::from(logical.0.max(1));
  let buffer_scale = if exact {
    1
  } else {
    integer_buffer_scale(out.physical_width, logical.0)
  };
  let ratio = f64::from(logical.0.max(1) * buffer_scale) / f64::from(out.physical_width);
  let border = to_phys(1.0, scale);
  let (ow, oh) = (to_phys(OVERLAY_W, scale), to_phys(OVERLAY_H, scale));
  let mut geom = Geom {
    scale,
    buffer_scale,
    ratio,
    border,
    gap: if exact { 0 } else { border },
    ring: Vec::new(),
    panel: None,
    stop: Rect::ZERO,
    abort: Rect::ZERO,
    overlay: Rect {
      x: (out_w - ow as i32) / 2,
      y: (out_h - oh as i32) / 2,
      w: ow,
      h: oh,
    },
  };
  let target = match &spec.mode {
    UiMode::Region { crop } => Some(Rect {
      x: crop.x as i32,
      y: crop.y as i32,
      w: crop.w,
      h: crop.h,
    }),
    UiMode::Window { rect, .. } => Some(*rect),
    UiMode::Fullscreen => None,
  };
  if let Some(target) = target {
    let allow_overlap = matches!(spec.mode, UiMode::Window { .. });
    geom.ring = geom.ring_around(&target);
    geom.panel = geom.panel_for(&target, out_w, out_h, allow_overlap);
    (geom.stop, geom.abort) = geom.buttons(geom.panel.as_ref());
  }
  geom
}

/// converts a logical length to physical px, at least one
///
/// the floor keeps a hairline visible at any scale
fn to_phys(logical: f64, scale: f64) -> u32 {
  ((logical * scale).round() as u32).max(1)
}

impl Geom {
  fn px(&self, logical: f64) -> u32 {
    to_phys(logical, self.scale)
  }

  /// returns the ring's four strips around `target`, corners included
  fn ring_around(&self, target: &Rect) -> Vec<Rect> {
    let (border, gap) = (self.border, self.gap);
    let (cx, cy) = (target.x, target.y);
    let (cw, ch) = (target.w, target.h);
    let off = (gap + border) as i32;
    let long_w = cw + 2 * (gap + border);
    let long_h = ch + 2 * (gap + border);
    vec![
      Rect {
        x: cx - off,
        y: cy - off,
        w: long_w,
        h: border,
      },
      Rect {
        x: cx - off,
        y: cy + ch as i32 + gap as i32,
        w: long_w,
        h: border,
      },
      Rect {
        x: cx - off,
        y: cy - off,
        w: border,
        h: long_h,
      },
      Rect {
        x: cx + cw as i32 + gap as i32,
        y: cy - off,
        w: border,
        h: long_h,
      },
    ]
  }

  /// places the panel for `target`: below it right-aligned, else above
  ///
  /// with no room on either side, `allow_overlap` (window recording, where the
  /// capture is the window's own buffer) puts the panel inside the target's
  /// bottom-right corner. without it (region recording, where the panel would
  /// be in the frames) the result is `None`. the panel always stays within the
  /// output
  fn panel_for(&self, target: &Rect, out_w: i32, out_h: i32, allow_overlap: bool) -> Option<Rect> {
    let (cx, cy) = (target.x, target.y);
    // clear of the ring's outer edge
    let off = (self.gap + self.border) as i32;
    let (pw, ph) = (self.px(PANEL_W), self.px(PANEL_H));
    let gap = self.px(PANEL_GAP) as i32;
    let px = (cx + target.w as i32 - pw as i32).clamp(0, (out_w - pw as i32).max(0));
    let below = cy + target.h as i32 + off + gap;
    let above = cy - off - gap - ph as i32;
    let py = if below + ph as i32 <= out_h {
      Some(below)
    } else if above >= 0 {
      Some(above)
    } else if allow_overlap {
      // inside the target's bottom-right corner, clamped on-screen
      Some((cy + target.h as i32 - ph as i32 - gap).clamp(0, (out_h - ph as i32).max(0)))
    } else {
      None
    };
    py.map(|py| Rect {
      x: px,
      y: py,
      w: pw,
      h: ph,
    })
  }

  /// moves the ring and panel to a followed window's rect on `out`
  ///
  /// returns the rects they left, or `None` when nothing moved
  fn follow(&mut self, window: &Rect, out: &OutputInfo) -> Option<Vec<Rect>> {
    let (out_w, out_h) = (out.physical_width as i32, out.physical_height as i32);
    // window mode by definition here. overlap is safe
    let panel = self.panel_for(window, out_w, out_h, true);
    let ring = self.ring_around(window);
    if panel == self.panel && ring == self.ring {
      return None;
    }
    (self.stop, self.abort) = self.buttons(panel.as_ref());
    let mut vacated = std::mem::replace(&mut self.ring, ring);
    vacated.extend(std::mem::replace(&mut self.panel, panel));
    Some(vacated)
  }

  /// returns the stop and abort hit boxes inside `panel`
  ///
  /// both are empty without a panel
  fn buttons(&self, panel: Option<&Rect>) -> (Rect, Rect) {
    let button = |r: (f64, f64, f64, f64)| {
      panel.map_or(Rect::ZERO, |p| Rect {
        x: p.x + self.px(r.0) as i32,
        y: p.y + self.px(r.1) as i32,
        w: self.px(r.2),
        h: self.px(r.3),
      })
    };
    (button(STOP_RECT), button(ABORT_RECT))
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
  // the server may still read it until it repaints without the old surface
  state.retired.extend(state.buffer.take());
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
    Some(state.host.namespace()),
    Some(&wl_output),
  );
  layer.set_anchor(Anchor::TOP | Anchor::BOTTOM | Anchor::LEFT | Anchor::RIGHT);
  layer.set_exclusive_zone(-1);
  // on-demand: esc works after the user clicks the panel; an exclusive
  // grab would steal the whole keyboard mid-recording. KWin focuses any
  // top or overlay surface that accepts focus as soon as it maps, so there
  // the chrome accepts focus only from a panel click until the keyboard
  // leaves
  layer.set_keyboard_interactivity(if is_region && state.host != Host::Kwin {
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
/// the geometry comes from Hyprland ipc or KWin's D-Bus
fn track_window(state: &mut UiState, qh: &QueueHandle<UiState>) {
  let UiMode::Window { handle, .. } = &state.spec.mode else {
    return;
  };
  let Some(desk) = &state.desk else {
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
  let Ok((wx, wy, ww, wh)) = desk.window_rect(handle) else {
    return;
  };
  // the surface re-homes when the window's center crosses monitors:
  // a layer surface binds to one output at creation, so following
  // across is destroy-and-recreate (a one-frame blink, only during a
  // crossing)
  let (cx, cy) = (wx + ww / 2.0, wy + wh / 2.0);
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
    x: ((wx - f64::from(ox)) * s).round() as i32,
    y: ((wy - f64::from(oy)) * s).round() as i32,
    w: (ww * s).round() as u32,
    h: (wh * s).round() as u32,
  };
  let Some(vacated) = geom.follow(&rect, out) else {
    return;
  };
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
  /// redrawn in place once the server releases it. one replaced while the
  /// server still holds it moves to `retired`
  buffer: Option<Buffer>,
  /// replaced buffers the server still holds
  ///
  /// dropping a `Buffer` returns its pool region to the freelist even while
  /// the server scans it out (sctk's `Slot::drop` doesn't check activity), so
  /// these wait here until their slot goes inactive
  retired: Vec<Buffer>,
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
  /// chrome pixels to blank on the next draw (the window-follow ring
  /// and panel moved away from here)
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
  host: Host,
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

/// the redraw cadence: the elapsed readout at 0.1s precision and the
/// countdown ring animation both step at it
const TICK: Duration = Duration::from_millis(100);
/// how long the compositor gets to configure the first surface
const CONFIGURE_TIMEOUT: Duration = Duration::from_secs(2);

/// sends queued requests and dispatches what arrives within `timeout`
fn dispatch_within(
  queue: &mut EventQueue<UiState>,
  state: &mut UiState,
  timeout: Duration,
) -> Result<()> {
  queue.flush().context("sending wayland requests")?;
  if let Some(guard) = queue.prepare_read() {
    let mut pfd = libc::pollfd {
      fd: guard.connection_fd().as_raw_fd(),
      events: libc::POLLIN,
      revents: 0,
    };
    let ms = i32::try_from(timeout.as_millis()).unwrap_or(i32::MAX);
    // SAFETY: one valid pollfd, whose fd the guard keeps open
    let n = unsafe { libc::poll(&mut pfd, 1, ms) };
    if n < 0 {
      let e = std::io::Error::last_os_error();
      // the stop signal's handler interrupts the wait. the caller's next
      // check sees what it set
      if e.kind() != std::io::ErrorKind::Interrupted {
        return Err(e).context("waiting on the wayland socket");
      }
    } else if n > 0 {
      match guard.read() {
        Ok(_) => {}
        // a readable socket can still hold no complete message
        Err(WaylandError::Io(e)) if e.kind() == std::io::ErrorKind::WouldBlock => {}
        Err(e) => return Err(e).context("reading wayland events"),
      }
    }
  }
  queue
    .dispatch_pending(state)
    .context("dispatching wayland events")?;
  Ok(())
}

fn ui_thread(spec: UiSpec, control: Arc<UiControl>) -> Result<()> {
  let conn = Connection::connect_to_env().context("connecting to wayland")?;
  let (globals, mut event_queue) =
    registry_queue_init::<UiState>(&conn).context("listing wayland globals")?;
  let qh: QueueHandle<UiState> = event_queue.handle();

  let registry = RegistryState::new(&globals);
  let output = OutputState::new(&globals, &qh);
  let compositor = CompositorState::bind(&globals, &qh).context("binding wl_compositor")?;
  let seat = SeatState::new(&globals, &qh);
  let shm = Shm::bind(&globals, &qh).context("binding wl_shm")?;
  let layer_shell = LayerShell::bind(&globals, &qh).context("binding zwlr_layer_shell_v1")?;
  let viewporter: Option<WpViewporter> = globals.bind(&qh, 1..=1, ()).ok();
  let host = Host::detect(&globals);
  let pool = SlotPool::new(4096, &shm).context("creating the shm pool")?;

  // only window mode asks, and detecting can cost a D-Bus round trip
  let desk = matches!(spec.mode, UiMode::Window { .. })
    .then(crate::compositor::detect)
    .flatten();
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
    retired: Vec::new(),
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
  event_queue.roundtrip(&mut state)?;
  event_queue.roundtrip(&mut state)?;

  state.viewporter = viewporter;
  let shown = show(&mut event_queue, &mut state, &qh);
  drop_surface(&mut state);
  // begin_recording returns when this thread exits and promises the
  // overlay is gone, so wait for the compositor to process the destroy
  let torn_down = event_queue
    .roundtrip(&mut state)
    .context("tearing down the chrome");
  shown?;
  torn_down?;
  Ok(())
}

/// creates the chrome surface and runs it until the chrome is finished
fn show(
  event_queue: &mut EventQueue<UiState>,
  state: &mut UiState,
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
    dispatch_within(event_queue, state, left)?;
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
      // the callback latches on the next commit; redraw commits
      // when content changed, and the empty commit covers the
      // static case
      state.needs_commit = true;
    }
    // keep while the server still holds them; drop frees the region
    state.retired.retain(|b| b.slot().has_active_buffers());
    let drew = redraw(state, phase);
    if std::mem::take(&mut state.needs_commit) && !drew {
      // nothing repainted; an empty commit still latches the
      // pending frame request
      if let Some(layer) = &state.layer {
        layer.wl_surface().commit();
      }
    }
    dispatch_within(event_queue, state, TICK)?;
  }
  Ok(())
}

/// returns the animation step that redraw dedups on
///
/// one per TICK of the countdown (ring color and digit) or of the recording
/// (elapsed readout)
fn anim_step(state: &UiState, phase: u8) -> u32 {
  let clock = match phase {
    PHASE_COUNTDOWN => state.countdown_left(),
    PHASE_RECORDING => state.recording_elapsed(),
    _ => Duration::ZERO,
  };
  (clock.as_millis() / TICK.as_millis()) as u32
}

fn redraw(state: &mut UiState, phase: u8) -> bool {
  if state.geom.is_none() || state.layer.is_none() {
    return false;
  }
  let step = anim_step(state, phase);
  if state.drawn == (phase, step) {
    return false;
  }
  state.drawn = (phase, step);
  if let Err(e) = draw(state, phase) {
    tracing::warn!("drawing chrome: {e:#}");
  }
  true
}

fn draw(state: &mut UiState, phase: u8) -> Result<()> {
  let geom = state.geom.as_ref().expect("geometry is built");
  let ratio = geom.ratio;
  let out = &state.spec.outputs[state.current_output];
  let (bw, bh) = (
    (f64::from(out.physical_width) * ratio).round() as i32,
    (f64::from(out.physical_height) * ratio).round() as i32,
  );
  let stride = bw * 4;

  // redraw in place when the server has released the attached buffer,
  // otherwise take a fresh one and retire the old so its region can't be
  // reused under the server. shm release means the content was consumed,
  // so in-place writes don't tear. KWin releases a buffer only once the
  // next one replaces it, so there every tick takes a fresh one
  let repaint_all = std::mem::take(&mut state.repaint_all);
  let reusable = state
    .buffer
    .as_ref()
    .is_some_and(|b| !b.slot().has_active_buffers());
  let fresh = repaint_all || !reusable;
  if fresh {
    let (new_buf, _) = state
      .pool
      .create_buffer(bw, bh, stride, wl_shm::Format::Argb8888)
      .context("creating the chrome buffer")?;
    if let Some(old) = state.buffer.replace(new_buf) {
      state.retired.push(old);
    }
  }
  let clear_rects = std::mem::take(&mut state.clear_rects);
  let countdown_left = state.countdown_left();
  let elapsed = state.recording_elapsed();
  let UiState {
    pool,
    spec,
    buffer,
    geom,
    layer,
    panel_pointer,
    ..
  } = state;
  let geom = geom.as_ref().expect("geometry is built");
  let buffer = buffer.as_ref().expect("a buffer is attached");
  let canvas = buffer
    .canvas(pool)
    .context("buffer canvas unavailable after release check")?;
  // the digit counts whole seconds down to 1, like the terminal's
  let digit = countdown_left.as_secs_f64().ceil() as u64;

  if fresh {
    fill(canvas, 0x0000_0000);
  }
  let mut p = Painter {
    canvas,
    width: bw as u32,
    ratio,
  };
  let mut damage: Vec<Rect> = Vec::new();
  for old in &clear_rects {
    // the window-follow chrome moved; blank where it used to be
    p.rect_clipped(old, 0x0000_0000);
    damage.push(*old);
  }
  match &spec.mode {
    UiMode::Region { .. } | UiMode::Window { .. } => {
      // ring: white -> light blue over the countdown, green while
      // recording
      let ring_color = match phase {
        PHASE_COUNTDOWN => {
          let len = spec.countdown.max(1) as f32;
          let t = 1.0 - (countdown_left.as_secs_f32() / len).min(1.0);
          lerp_color(COLOR_WHITE, COLOR_LIGHT_BLUE, t)
        }
        _ => COLOR_GREEN,
      };
      for r in &geom.ring {
        p.rect_clipped(r, ring_color);
        damage.push(*r);
      }
      if let Some(panel) = &geom.panel {
        let corner = geom.px(5.0);
        // hairline outline: outline-colored rounded rect with the
        // bg inset one physical px inside it
        p.rounded_rect(panel, corner, COLOR_PANEL_OUTLINE);
        let inner = Rect {
          x: panel.x + 1,
          y: panel.y + 1,
          w: panel.w - 2,
          h: panel.h - 2,
        };
        p.rounded_rect(&inner, corner.saturating_sub(1), COLOR_PANEL_BG);

        let area = geom.px(TEXT_AREA_W).min(panel.w);
        if phase == PHASE_COUNTDOWN {
          // the digit alone, larger: it's the whole message
          let font = geom.px(3.0);
          let text = digit.to_string();
          let tx = panel.x as u32 + area.saturating_sub(text_width(&text, font)) / 2;
          let ty = panel.y as u32 + (panel.h.saturating_sub(7 * font)) / 2;
          p.text(&text, tx, ty, font, COLOR_TEXT);
        } else {
          let total = elapsed.as_secs();
          // tenths read well early and crowd the buttons past
          // ten minutes, where they stop meaning anything
          let text = if total >= 600 {
            format!("{}:{:02}", total / 60, total % 60)
          } else {
            format!(
              "{}:{:02}.{}",
              total / 60,
              total % 60,
              elapsed.subsec_millis() / 100
            )
          };
          let font = geom.px(2.0);
          // pulsing record dot + elapsed, the pair centered in
          // the area left of the buttons. the pulse breathes at
          // ~1hz, quantized by the 10hz redraw tick
          let dot_r = geom.px(3.0);
          let dot_gap = geom.px(4.0);
          let tw = text_width(&text, font);
          let total_w = 2 * dot_r + dot_gap + tw;
          let x0 = panel.x as u32 + area.saturating_sub(total_w) / 2;
          let cy = panel.y as u32 + panel.h / 2;
          let pulse = (elapsed.as_secs_f32() * std::f32::consts::TAU).sin() * 0.5 + 0.5;
          p.circle(
            x0 + dot_r,
            cy,
            dot_r,
            lerp_color(COLOR_PANEL_BG, COLOR_RED, 0.45 + 0.55 * pulse),
          );
          let ty = panel.y as u32 + (panel.h.saturating_sub(7 * font)) / 2;
          p.text(&text, x0 + 2 * dot_r + dot_gap, ty, font, COLOR_TEXT);
        }

        let hover = *panel_pointer;
        let hovered = |r: &Rect| hover.is_some_and(|(px, py)| r.contains(px, py));
        let stop_color = if phase == PHASE_RECORDING {
          COLOR_TEXT
        } else {
          // grayed during countdown: nothing to save yet
          COLOR_GRAY
        };
        let icon = geom.px(10.0);
        for (rect, is_stop) in [(&geom.stop, true), (&geom.abort, false)] {
          if hovered(rect) {
            p.rounded_rect(rect, geom.px(4.0), COLOR_HOVER);
          }
          // icons centered in their hit boxes
          let ix = (rect.x as u32 + rect.w / 2).saturating_sub(icon / 2);
          let iy = (rect.y as u32 + rect.h / 2).saturating_sub(icon / 2);
          if is_stop {
            // filled rounded square = stop
            p.rounded_rect(
              &Rect {
                x: ix as i32,
                y: iy as i32,
                w: icon,
                h: icon,
              },
              geom.px(2.0),
              stop_color,
            );
          } else {
            p.cross(ix, iy, icon, COLOR_RED);
          }
        }
        damage.push(*panel);
      }
    }
    UiMode::Fullscreen => {
      let ov = &geom.overlay;
      let corner = geom.px(8.0);
      p.rounded_rect(ov, corner, COLOR_PANEL_OUTLINE);
      let inner = Rect {
        x: ov.x + 1,
        y: ov.y + 1,
        w: ov.w - 2,
        h: ov.h - 2,
      };
      p.rounded_rect(&inner, corner.saturating_sub(1), COLOR_PANEL_BG);
      let text = digit.to_string();
      let dfont = geom.px(8.0);
      let hfont = geom.px(2.0);
      let pad = geom.px(8.0);
      let dx = ov.x as u32 + ov.w.saturating_sub(text_width(&text, dfont)) / 2;
      p.text(&text, dx, ov.y as u32 + pad, dfont, COLOR_TEXT);
      let hint = "CTRL-C TO STOP";
      let hx = ov.x as u32 + ov.w.saturating_sub(text_width(hint, hfont)) / 2;
      p.text(
        hint,
        hx,
        ov.y as u32 + pad + 7 * dfont + pad,
        hfont,
        COLOR_GRAY,
      );
      damage.push(*ov);
    }
  }

  let layer = layer.as_ref().expect("the surface exists");
  let surface = layer.wl_surface();
  buffer
    .attach_to(surface)
    .context("attaching the chrome buffer")?;
  // a fresh buffer is zero-filled and then drawn whole, so it differs from
  // what the surface showed only in the rects this draw touched
  if repaint_all {
    surface.damage_buffer(0, 0, bw, bh);
  } else {
    for r in &damage {
      let x = (f64::from(r.x.max(0) as u32) * ratio).floor() as i32;
      let y = (f64::from(r.y.max(0) as u32) * ratio).floor() as i32;
      let w = (f64::from(r.w) * ratio).ceil() as i32 + 1;
      let h = (f64::from(r.h) * ratio).ceil() as i32 + 1;
      surface.damage_buffer(x, y, w, h);
    }
  }
  surface.commit();
  Ok(())
}

fn lerp_color(a: u32, b: u32, t: f32) -> u32 {
  let ch = |shift: u32| {
    let ca = ((a >> shift) & 0xFF) as f32;
    let cb = ((b >> shift) & 0xFF) as f32;
    ((ca + (cb - ca) * t) as u32) & 0xFF
  };
  0xFF00_0000 | (ch(16) << 16) | (ch(8) << 8) | ch(0)
}

fn fill(canvas: &mut [u8], color: u32) {
  for px in canvas.as_chunks_mut::<4>().0 {
    *px = color.to_le_bytes();
  }
}

/// fills a rect in buffer coordinates, clipped to the canvas
fn fill_rect(canvas: &mut [u8], canvas_w: u32, x: u32, y: u32, w: u32, h: u32, color: u32) {
  let bytes = color.to_le_bytes();
  // rounding to buffer px can push a rect a pixel past the right edge,
  // which would otherwise paint the start of the next row
  let w = w.min(canvas_w.saturating_sub(x));
  for row in y..y + h {
    let start = ((row * canvas_w + x) * 4) as usize;
    let end = start + (w * 4) as usize;
    let Some(slice) = canvas.get_mut(start..end) else {
      continue;
    };
    for px in slice.as_chunks_mut::<4>().0 {
      *px = bytes;
    }
  }
}

/// paints physical-pixel shapes into a buffer, routing coordinates
/// through the buffer ratio (1.0 on the viewport path)
struct Painter<'a> {
  canvas: &'a mut [u8],
  width: u32,
  ratio: f64,
}

impl Painter<'_> {
  fn rect(&mut self, x: u32, y: u32, w: u32, h: u32, color: u32) {
    let bx = (f64::from(x) * self.ratio).round() as u32;
    let by = (f64::from(y) * self.ratio).round() as u32;
    let bw = (f64::from(w) * self.ratio).round().max(1.0) as u32;
    let bh = (f64::from(h) * self.ratio).round().max(1.0) as u32;
    fill_rect(self.canvas, self.width, bx, by, bw, bh, color);
  }

  /// signed rect, clipped to the buffer (ring/panel rects may poke
  /// past the output)
  fn rect_clipped(&mut self, r: &Rect, color: u32) {
    let bh = (self.canvas.len() / 4) as u32 / self.width.max(1);
    let x0 = ((f64::from(r.x.max(0) as u32) * self.ratio).round() as u32).min(self.width);
    let y0 = ((f64::from(r.y.max(0) as u32) * self.ratio).round() as u32).min(bh);
    let x1 = (((f64::from(r.x + r.w as i32) * self.ratio).round()).max(0.0) as u32).min(self.width);
    let y1 = (((f64::from(r.y + r.h as i32) * self.ratio).round()).max(0.0) as u32).min(bh);
    if x1 > x0 && y1 > y0 {
      fill_rect(self.canvas, self.width, x0, y0, x1 - x0, y1 - y0, color);
    }
  }

  /// rounded-corner rect: full fill minus the corner pixels farther
  /// than `radius` from the corner circle centers. hard 1px edges,
  /// consistent with the ring
  fn rounded_rect(&mut self, r: &Rect, radius: u32, color: u32) {
    let (x0, y0) = (r.x.max(0) as u32, r.y.max(0) as u32);
    let rad = radius.min(r.w / 2).min(r.h / 2) as i32;
    for dy in 0..r.h as i32 {
      for dx in 0..r.w as i32 {
        let cx = if dx < rad {
          Some(rad - 1 - dx)
        } else if dx >= r.w as i32 - rad {
          Some(dx - (r.w as i32 - rad))
        } else {
          None
        };
        let cy = if dy < rad {
          Some(rad - 1 - dy)
        } else if dy >= r.h as i32 - rad {
          Some(dy - (r.h as i32 - rad))
        } else {
          None
        };
        if let (Some(cx), Some(cy)) = (cx, cy)
          && cx * cx + cy * cy >= rad * rad
        {
          continue;
        }
        self.rect(x0 + dx as u32, y0 + dy as u32, 1, 1, color);
      }
    }
  }

  fn circle(&mut self, cx: u32, cy: u32, radius: u32, color: u32) {
    let r = radius as i32;
    for dy in -r..=r {
      for dx in -r..=r {
        if dx * dx + dy * dy <= r * r {
          self.rect(
            (cx as i32 + dx).max(0) as u32,
            (cy as i32 + dy).max(0) as u32,
            1,
            1,
            color,
          );
        }
      }
    }
  }

  /// an X of two diagonals inside a size*size box
  fn cross(&mut self, x: u32, y: u32, size: u32, color: u32) {
    let thick = (size / 6).max(1) as i32;
    for dy in 0..size as i32 {
      for dx in 0..size as i32 {
        let on_main = (dx - dy).abs() < thick;
        let on_anti = (dx + dy - (size as i32 - 1)).abs() < thick;
        if on_main || on_anti {
          self.rect(x + dx as u32, y + dy as u32, 1, 1, color);
        }
      }
    }
  }

  fn text(&mut self, text: &str, x: u32, y: u32, font: u32, color: u32) {
    let mut cx = x;
    for &c in text.as_bytes() {
      let rows = glyph(c);
      for (row, bits) in rows.iter().enumerate() {
        for col in 0..5u32 {
          if (bits >> (4 - col)) & 1 != 0 {
            self.rect(cx + col * font, y + row as u32 * font, font, font, color);
          }
        }
      }
      cx += 6 * font;
    }
  }
}

/// 5x7 bitmap glyphs, 5 LSBs per row. the digit shapes match the
/// picker shader's WGSL FONT table (its own copy; the two renderers
/// share nothing else), letters exist only here for the overlay hint
const fn glyph(c: u8) -> [u8; 7] {
  match c {
    b'0' => [0x0E, 0x11, 0x13, 0x15, 0x19, 0x11, 0x0E],
    b'1' => [0x04, 0x0C, 0x04, 0x04, 0x04, 0x04, 0x0E],
    b'2' => [0x0E, 0x11, 0x01, 0x02, 0x04, 0x08, 0x1F],
    b'3' => [0x1F, 0x01, 0x02, 0x06, 0x01, 0x11, 0x0E],
    b'4' => [0x02, 0x06, 0x0A, 0x12, 0x1F, 0x02, 0x02],
    b'5' => [0x1F, 0x10, 0x1E, 0x01, 0x01, 0x11, 0x0E],
    b'6' => [0x06, 0x08, 0x10, 0x1E, 0x11, 0x11, 0x0E],
    b'7' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08],
    b'8' => [0x0E, 0x11, 0x11, 0x0E, 0x11, 0x11, 0x0E],
    b'9' => [0x0E, 0x11, 0x11, 0x0F, 0x01, 0x02, 0x0C],
    b':' => [0x00, 0x0C, 0x0C, 0x00, 0x0C, 0x0C, 0x00],
    b'.' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x0C, 0x0C],
    b'-' => [0x00, 0x00, 0x00, 0x0E, 0x00, 0x00, 0x00],
    b'C' => [0x0E, 0x11, 0x10, 0x10, 0x10, 0x11, 0x0E],
    b'T' => [0x1F, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04],
    b'R' => [0x1E, 0x11, 0x11, 0x1E, 0x14, 0x12, 0x11],
    b'L' => [0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x1F],
    b'O' => [0x0E, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
    b'S' => [0x0F, 0x10, 0x10, 0x0E, 0x01, 0x01, 0x1E],
    b'P' => [0x1E, 0x11, 0x11, 0x1E, 0x10, 0x10, 0x10],
    _ => [0; 7],
  }
}

/// physical width of `text` at `font` physical px per font pixel (5px
/// glyph + 1px spacing)
const fn text_width(text: &str, font: u32) -> u32 {
  let n = text.len() as u32;
  if n == 0 { 0 } else { n * 6 * font - font }
}

impl CompositorHandler for UiState {
  fn scale_factor_changed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlSurface, _: i32) {
  }
  fn transform_changed(
    &mut self,
    _: &Connection,
    _: &QueueHandle<Self>,
    _: &WlSurface,
    _: wayland_client::protocol::wl_output::Transform,
  ) {
  }
  fn frame(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlSurface, _: u32) {
    self.frame_due = true;
    self.frame_requested = false;
  }
  fn surface_enter(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlSurface, _: &WlOutput) {}
  fn surface_leave(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlSurface, _: &WlOutput) {}
}

impl OutputHandler for UiState {
  fn output_state(&mut self) -> &mut OutputState {
    &mut self.output
  }
  fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: WlOutput) {}
  fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: WlOutput) {}
  fn output_destroyed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: WlOutput) {}
}

impl SeatHandler for UiState {
  fn seat_state(&mut self) -> &mut SeatState {
    &mut self.seat
  }
  fn new_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: WlSeat) {}
  fn new_capability(
    &mut self,
    _: &Connection,
    qh: &QueueHandle<Self>,
    seat: WlSeat,
    capability: Capability,
  ) {
    match capability {
      Capability::Pointer if self.pointer.is_none() => {
        let cursor_surface = self.compositor.create_surface(qh);
        if let Ok(p) = self.seat.get_pointer_with_theme(
          qh,
          &seat,
          self.shm.wl_shm(),
          cursor_surface,
          ThemeSpec::default(),
        ) {
          self.pointer = Some(p);
        }
      }
      Capability::Keyboard if self.keyboard.is_none() => {
        if let Ok(k) = self.seat.get_keyboard(qh, &seat, None) {
          self.keyboard = Some(k);
        }
      }
      _ => {}
    }
  }
  fn remove_capability(
    &mut self,
    _: &Connection,
    _: &QueueHandle<Self>,
    _: WlSeat,
    capability: Capability,
  ) {
    match capability {
      Capability::Pointer => self.pointer = None,
      Capability::Keyboard => self.keyboard = None,
      _ => {}
    }
  }
  fn remove_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: WlSeat) {}
}

impl KeyboardHandler for UiState {
  fn enter(
    &mut self,
    _: &Connection,
    _: &QueueHandle<Self>,
    _: &WlKeyboard,
    _: &WlSurface,
    _: u32,
    _: &[u32],
    _: &[Keysym],
  ) {
  }
  fn leave(
    &mut self,
    _: &Connection,
    _: &QueueHandle<Self>,
    _: &WlKeyboard,
    _: &WlSurface,
    _: u32,
  ) {
    if self.host == Host::Kwin {
      self.set_keyboard_interactivity(KeyboardInteractivity::None);
    }
  }
  fn press_key(
    &mut self,
    _: &Connection,
    _: &QueueHandle<Self>,
    _: &WlKeyboard,
    _: u32,
    event: KeyEvent,
  ) {
    if event.keysym == Keysym::Escape {
      self.request_cancel_or_stop();
    }
  }
  fn repeat_key(
    &mut self,
    _: &Connection,
    _: &QueueHandle<Self>,
    _: &WlKeyboard,
    _: u32,
    _: KeyEvent,
  ) {
  }
  fn release_key(
    &mut self,
    _: &Connection,
    _: &QueueHandle<Self>,
    _: &WlKeyboard,
    _: u32,
    _: KeyEvent,
  ) {
  }
  fn update_modifiers(
    &mut self,
    _: &Connection,
    _: &QueueHandle<Self>,
    _: &WlKeyboard,
    _: u32,
    _: SctkModifiers,
    _: smithay_client_toolkit::seat::keyboard::RawModifiers,
    _: u32,
  ) {
  }
}

impl PointerHandler for UiState {
  fn pointer_frame(
    &mut self,
    conn: &Connection,
    _: &QueueHandle<Self>,
    _: &WlPointer,
    events: &[PointerEvent],
  ) {
    let Some(scale) = self.geom.as_ref().map(|g| g.scale) else {
      return;
    };
    for ev in events {
      // events only arrive inside the input region (the panel);
      // positions convert to the module's physical space
      let phys = (ev.position.0 * scale, ev.position.1 * scale);
      match ev.kind {
        PointerEventKind::Enter { .. } => {
          self.panel_pointer = Some(phys);
          if let Some(p) = self.pointer.as_ref() {
            // best effort; a themeless environment keeps the
            // previous cursor
            let _ = p.set_cursor(conn, CursorIcon::Pointer);
          }
        }
        PointerEventKind::Leave { .. } => self.panel_pointer = None,
        PointerEventKind::Motion { .. } => self.panel_pointer = Some(phys),
        PointerEventKind::Press { button, .. } if button == BTN_LEFT => {
          // presses only land on the panel. on KWin the chrome starts
          // accepting focus here, and KWin focuses it when that commits
          if self.host == Host::Kwin {
            self.set_keyboard_interactivity(KeyboardInteractivity::OnDemand);
          }
          let Some(geom) = self.geom.as_ref() else {
            continue;
          };
          if geom.stop.contains(phys.0, phys.1) && self.phase() == PHASE_RECORDING {
            self.control.stop.store(true, Ordering::Release);
          } else if geom.abort.contains(phys.0, phys.1) {
            self.request_abort();
          }
        }
        _ => {}
      }
    }
  }
}

impl LayerShellHandler for UiState {
  fn closed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &LayerSurface) {
    // the compositor took the surface away. recording continues without
    // chrome, and nothing draws to the dead surface
    drop_surface(self);
  }
  fn configure(
    &mut self,
    _: &Connection,
    _: &QueueHandle<Self>,
    layer: &LayerSurface,
    configure: LayerSurfaceConfigure,
    _serial: u32,
  ) {
    let logical = (configure.new_size.0.max(1), configure.new_size.1.max(1));
    if let Some(vp) = &self.viewport {
      vp.set_destination(logical.0 as i32, logical.1 as i32);
    }
    let geom = build_geom(
      &self.spec,
      self.current_output,
      logical,
      self.viewport.is_some(),
    );
    // set before the first attach, so no buffer is read at the wrong scale
    layer
      .wl_surface()
      .set_buffer_scale(geom.buffer_scale as i32);
    self.geom = Some(geom);
    // force a repaint even if phase/step haven't moved
    self.drawn = (u8::MAX, u32::MAX);
    self.repaint_all = true;
  }
}

impl ShmHandler for UiState {
  fn shm_state(&mut self) -> &mut Shm {
    &mut self.shm
  }
}

impl ProvidesRegistryState for UiState {
  fn registry(&mut self) -> &mut RegistryState {
    &mut self.registry
  }
  registry_handlers!(OutputState, SeatState);
}

delegate_compositor!(UiState);
delegate_output!(UiState);
delegate_seat!(UiState);
delegate_keyboard!(UiState);
delegate_pointer!(UiState);
delegate_layer!(UiState);
delegate_registry!(UiState);
delegate_shm!(UiState);
delegate_noop!(UiState: WpViewporter);
delegate_noop!(UiState: WpViewport);

#[cfg(test)]
mod tests {
  use super::*;

  fn window_spec(rect: Rect) -> UiSpec {
    UiSpec {
      outputs: vec![OutputInfo {
        id: 0,
        name: Some("DP-1".into()),
        logical_x: 0,
        logical_y: 0,
        logical_width: 2560,
        logical_height: 1440,
        physical_width: 3840,
        physical_height: 2160,
      }],
      primary: 0,
      mode: UiMode::Window {
        rect,
        handle: yip_capture::WindowHandle::Kwin {
          uuid: "window".into(),
        },
      },
      countdown: 3,
    }
  }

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

  #[test]
  fn follow_keeps_the_configured_chrome_for_a_still_window() {
    let rect = Rect {
      x: 300,
      y: 200,
      w: 1200,
      h: 800,
    };
    let spec = window_spec(rect);
    for exact in [true, false] {
      let mut geom = build_geom(&spec, 0, (2560, 1440), exact);
      assert_eq!(geom.follow(&rect, &spec.outputs[0]), None, "exact {exact}");
    }
  }

  #[test]
  fn fill_rect_clips_columns_past_the_right_edge() {
    // 4x2 canvas, a rect from column 2 running 4 columns past the edge
    let mut canvas = [0u8; 4 * 4 * 2];
    fill_rect(&mut canvas, 4, 2, 0, 4, 1, 0xFFFF_FFFF);
    let px: Vec<u32> = canvas
      .as_chunks::<4>()
      .0
      .iter()
      .map(|p| u32::from_le_bytes(*p))
      .collect();
    assert_eq!(px, [0, 0, !0, !0, 0, 0, 0, 0]);
  }
}
