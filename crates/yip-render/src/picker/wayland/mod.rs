//! wayland picker backend
//!
//! a `wlr-layer-shell` OVERLAY surface per output keeps tiling compositors
//! from laying it out. built on sctk, with `wp_fractional_scale_v1`,
//! `wp_viewporter`, wlr-virtual-pointer, KWin fake input and wlr-screencopy
//! bound by hand since sctk has no modules for them. each `run` opens a `wl_display`
//! connection separate from the daemon's capture connection, for clean
//! teardown

use std::collections::HashMap;
use std::ffi::c_void;
use std::ptr::NonNull;

use anyhow::{Context, Result, anyhow, bail};
use calloop_wayland_source::WaylandSource;
use raw_window_handle::{
  RawDisplayHandle, RawWindowHandle, WaylandDisplayHandle, WaylandWindowHandle,
};
use smithay_client_toolkit::{
  compositor::CompositorState,
  output::OutputState,
  reexports::calloop::{EventLoop, LoopHandle, LoopSignal},
  registry::RegistryState,
  seat::{SeatState, pointer::ThemedPointer},
  shell::{
    WaylandSurface,
    wlr_layer::{Anchor, KeyboardInteractivity, Layer, LayerShell, LayerSurface},
  },
  shm::Shm,
};
use wayland_backend::client::ObjectId;
use wayland_client::{
  Connection, Proxy, QueueHandle, globals::registry_queue_init, protocol::wl_keyboard::WlKeyboard,
};
use wayland_protocols::wp::fractional_scale::v1::client::{
  wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1,
  wp_fractional_scale_v1::WpFractionalScaleV1,
};
use wayland_protocols::wp::pointer_warp::v1::client::wp_pointer_warp_v1::WpPointerWarpV1;
use wayland_protocols::wp::viewporter::client::{
  wp_viewport::WpViewport, wp_viewporter::WpViewporter,
};
use wayland_protocols_plasma::fake_input::client::org_kde_kwin_fake_input::OrgKdeKwinFakeInput;
use wayland_protocols_wlr::screencopy::v1::client::zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1;
use wayland_protocols_wlr::virtual_pointer::v1::client::{
  zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1,
  zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1,
};

use crate::gpu::Prewarmed;
use crate::overlay::{dispatch_error, registry_error, roundtrip_error};
use yip_capture::{Compositor, OutputCapture};

use super::app::{PickerOutcome, handle_picker_input, mark_all_dirty, mark_window_dirty};
use super::geom::Modifiers;
use super::input::{PickerInput, WheelSteps};
use super::render::{
  BackendSurface, create_picker_state, reconfigure_surface, refresh_uniforms, render_window,
};
use super::state::{PickerMode, PickerState};
use magnifier::{MagCapture, request_mag_capture};
use yip_capture::ToplevelInfo;

mod handlers;
mod magnifier;

/// how a window maps its logical size to buffer pixels
///
/// fractional when wp_viewporter and wp_fractional_scale_v1 are bound.
/// `Integer` otherwise
enum Scaling {
  Fractional {
    viewport: WpViewport,
    _fractional: WpFractionalScaleV1,
    /// preferred scale times 120, the protocol's fixed-denominator encoding
    ///
    /// `None` until the compositor sends `preferred_scale`
    scale_120: Option<u32>,
  },
  /// `set_buffer_scale(ceil(physical / logical))`, compositor downsamples
  Integer { scale: u32 },
}

struct Window {
  layer: LayerSurface,
  placement_index: usize,
  /// last surface-local logical size from a Configure event
  logical_w: u32,
  logical_h: u32,
  configured: bool,
  scaling: Scaling,
  /// last-applied `(logical_w, logical_h, scale_120_or_0)`
  ///
  /// used to skip no-op Configure / PreferredScale repeats from Hyprland
  last_applied: (u32, u32, u32),
  /// whether the last presented frame still waits on its frame callback
  ///
  /// the window renders again only after the compositor has painted the
  /// last one, so input faster than the display costs one frame per paint
  frame_pending: bool,
  /// whether the live magnifier gave up on this window's output
  ///
  /// set when its captures can never succeed: the output offers no
  /// decodable shm format, or the shared shm pool can't be created
  mag_off: bool,
}

impl Window {
  fn physical_size(&self) -> (u32, u32) {
    match &self.scaling {
      Scaling::Fractional {
        scale_120: Some(s120),
        ..
      } => {
        let w = ((self.logical_w as u64 * *s120 as u64) / 120) as u32;
        let h = ((self.logical_h as u64 * *s120 as u64) / 120) as u32;
        (w.max(1), h.max(1))
      }
      Scaling::Fractional {
        scale_120: None, ..
      } => (self.logical_w, self.logical_h),
      Scaling::Integer { scale } => (self.logical_w * scale, self.logical_h * scale),
    }
  }
}

struct AppState {
  registry: RegistryState,
  output: OutputState,
  compositor: CompositorState,
  seat: SeatState,
  shm: Shm,
  layer_shell: LayerShell,

  viewporter: Option<WpViewporter>,
  fractional_mgr: Option<WpFractionalScaleManagerV1>,
  /// wlr-virtual-pointer-v1 manager for arrow-key cursor nudges
  ///
  /// bound at startup. the per-seat pointer is created when the keyboard
  /// capability fires (first seat wins)
  virtual_pointer_mgr: Option<ZwlrVirtualPointerManagerV1>,
  /// OS pointer warp for arrow-key nudges
  ///
  /// pointer-warp-v1 and KWin's fake input are bound at startup, the
  /// virtual pointer once the seat is known. `None` when the compositor
  /// offers none of them
  cursor_warp: Option<WaylandWarp>,
  /// wlr-screencopy manager for the live magnifier's region reads
  ///
  /// `None` (protocol absent) means the live picker has no magnifier
  screencopy_mgr: Option<ZwlrScreencopyManagerV1>,
  /// shm pool for screencopy region buffers, created on first use
  mag_pool: Option<smithay_client_toolkit::shm::slot::SlotPool>,
  /// the in-flight magnifier capture, at most one at a time
  ///
  /// the next is requested after Ready/Failed
  mag_capture: Option<MagCapture>,
  /// completion time of the last magnifier capture
  ///
  /// an anti-spin backstop under pointer-event storms (pacing comes from
  /// frame callbacks)
  mag_last: Option<std::time::Instant>,
  /// window whose armed frame callback triggers the next capture
  ///
  /// the callback fires on the compositor's next paint of that window
  mag_frame_window: Option<usize>,
  /// last uploaded region as (window, origin, bytes)
  ///
  /// an unchanged capture skips the upload and redraw, so a static screen
  /// doesn't feed a redraw-paint-capture loop
  mag_prev: Option<(usize, (u32, u32), Vec<u8>)>,

  loop_signal: LoopSignal,
  /// calloop handle `get_keyboard_with_repeat` needs for its repeat timer
  loop_handle: LoopHandle<'static, Self>,
  /// queue handle kept for post-dispatch frame callbacks
  ///
  /// stashed so post-dispatch code (`pump_dirty`) can register
  /// `wl_surface.frame` callbacks without re-deriving the handle
  qh: QueueHandle<Self>,

  pointer: Option<ThemedPointer>,
  keyboard: Option<WlKeyboard>,
  /// window the pointer is over, from enter/leave events
  pointer_focus: Option<usize>,
  /// serial of the last pointer enter, which pointer-warp-v1 checks
  pointer_enter_serial: Option<u32>,
  modifiers: Modifiers,
  wheel: WheelSteps,

  windows: Vec<Window>,
  surface_to_window: HashMap<ObjectId, usize>,

  picker: Option<PickerState>,
  /// what the event loop returns
  ///
  /// LoopSignal::stop fires on the None->Some transition
  outcome: Option<PickerOutcome>,
}

pub(crate) fn run(
  captures: Vec<OutputCapture>,
  warmed: &Prewarmed,
  tooltip_space: yip_capture::CoordinateSpace,
  initial_mode: PickerMode,
  capturer_toplevels: Vec<ToplevelInfo>,
  freeze: bool,
) -> Result<Option<crate::picker::Picked>> {
  let conn = Connection::connect_to_env().context("connecting to wayland for picker")?;
  let display_ptr = conn.backend().display_ptr() as *mut c_void;

  let (globals, mut event_queue) = registry_queue_init::<AppState>(&conn)
    .map_err(registry_error)
    .context("registry init for picker")?;
  let qh: QueueHandle<AppState> = event_queue.handle();
  let host = Compositor::detect(&globals);
  // enumerate toplevels on a worker thread so it overlaps the picker's
  // globals bind and configure roundtrips. joined just before
  // create_picker_state consumes it. the capturer-side snapshot moves into
  // the closure so rects come back with their ext identifiers bound
  let toplevels_handle = std::thread::spawn(move || {
    let rects = crate::picker::toplevels::list(host);
    crate::picker::toplevels::merge_identifiers(rects, capturer_toplevels)
  });

  let registry = RegistryState::new(&globals);
  let output = OutputState::new(&globals, &qh);
  let compositor = CompositorState::bind(&globals, &qh).context("binding wl_compositor")?;
  let seat = SeatState::new(&globals, &qh);
  let shm = Shm::bind(&globals, &qh).context("binding wl_shm")?;
  let layer_shell = LayerShell::bind(&globals, &qh)
    .context("binding zwlr_layer_shell_v1, which the picker needs")?;
  let viewporter: Option<WpViewporter> = globals.bind(&qh, 1..=1, ()).ok();
  let fractional_mgr: Option<WpFractionalScaleManagerV1> = globals.bind(&qh, 1..=1, ()).ok();
  // pointer-warp-v1 is the standard way to move the pointer within our own
  // surfaces, so it wins over the input-injection protocols
  let pointer_warp: Option<WpPointerWarpV1> = globals.bind(&qh, 1..=1, ()).ok();
  let virtual_pointer_mgr: Option<ZwlrVirtualPointerManagerV1> = if pointer_warp.is_none() {
    globals.bind(&qh, 1..=2, ()).ok()
  } else {
    None
  };
  // KWin has no wlr-virtual-pointer-v1. its fake input is restricted only
  // for sandboxed clients, and ignores requests until authenticate
  let fake_input: Option<OrgKdeKwinFakeInput> =
    if pointer_warp.is_none() && virtual_pointer_mgr.is_none() {
      globals.bind(&qh, 1..=5, ()).ok()
    } else {
      None
    };
  if let Some(fi) = &fake_input {
    fi.authenticate(
      "yip".into(),
      "move the pointer with the picker's arrow keys".into(),
    );
  }
  let screencopy_mgr: Option<ZwlrScreencopyManagerV1> = globals.bind(&qh, 1..=3, ()).ok();
  tracing::debug!(
    ?host,
    viewporter = viewporter.is_some(),
    fractional_scale = fractional_mgr.is_some(),
    pointer_warp = pointer_warp.is_some(),
    virtual_pointer = virtual_pointer_mgr.is_some(),
    fake_input = fake_input.is_some(),
    screencopy = screencopy_mgr.is_some(),
    "picker globals bound",
  );

  let event_loop: EventLoop<AppState> =
    EventLoop::try_new().context("creating calloop event loop")?;
  let loop_signal = event_loop.get_signal();
  let loop_handle = event_loop.handle();

  let mut state = AppState {
    registry,
    output,
    compositor,
    seat,
    shm,
    layer_shell,
    viewporter,
    fractional_mgr,
    virtual_pointer_mgr,
    cursor_warp: pointer_warp
      .map(WaylandWarp::PointerWarp)
      .or_else(|| fake_input.map(WaylandWarp::FakeInput)),
    screencopy_mgr,
    mag_pool: None,
    mag_capture: None,
    mag_last: None,
    mag_frame_window: None,
    mag_prev: None,
    loop_signal,
    loop_handle,
    qh: qh.clone(),
    pointer: None,
    keyboard: None,
    pointer_focus: None,
    pointer_enter_serial: None,
    modifiers: Modifiers::default(),
    wheel: WheelSteps::default(),
    windows: Vec::new(),
    surface_to_window: HashMap::new(),
    picker: None,
    outcome: None,
  };

  // the server answers the output and seat binds above with each output's
  // info and each seat's capabilities, so one roundtrip delivers them all.
  // a seat that gains a keyboard later is not waited for
  event_queue
    .roundtrip(&mut state)
    .map_err(roundtrip_error)
    .context("wayland roundtrip for outputs and seats")?;
  if state.keyboard.is_none() {
    bail!("no keyboard on the wayland seat (the picker needs one to cancel with Escape)");
  }

  let mut event_loop = event_loop;
  WaylandSource::new(conn.clone(), event_queue)
    .insert(state.loop_handle.clone())
    .map_err(|e| anyhow!("inserting WaylandSource into calloop: {e:?}"))?;
  if state.screencopy_mgr.is_some() && !freeze {
    tracing::debug!("live magnifier on, through wlr-screencopy");
    magnifier::start_poll_timer(&state.loop_handle)?;
  }

  for (i, capture) in captures.iter().enumerate() {
    let cap_name = capture
      .name
      .as_deref()
      .ok_or_else(|| anyhow!("capture {i} has no output name (can't match to wl_output)"))?;
    let wl_output = state
      .output
      .outputs()
      .find(|o| state.output.info(o).and_then(|i| i.name).as_deref() == Some(cap_name))
      .ok_or_else(|| anyhow!("no wl_output named {cap_name:?} for capture {i} (hot-unplugged?)"))?;

    let surface = state.compositor.create_surface(&qh);
    let layer = state.layer_shell.create_layer_surface(
      &qh,
      surface,
      Layer::Overlay,
      Some(crate::overlay::namespace(host)),
      Some(&wl_output),
    );
    layer.set_anchor(Anchor::TOP | Anchor::BOTTOM | Anchor::LEFT | Anchor::RIGHT);
    layer.set_keyboard_interactivity(KeyboardInteractivity::Exclusive);
    layer.set_exclusive_zone(-1);

    let scaling = if let (Some(vp), Some(fsm)) = (&state.viewporter, &state.fractional_mgr) {
      let fractional = fsm.get_fractional_scale(layer.wl_surface(), &qh, i);
      let viewport = vp.get_viewport(layer.wl_surface(), &qh, ());
      layer.wl_surface().set_buffer_scale(1);
      Scaling::Fractional {
        viewport,
        _fractional: fractional,
        scale_120: None,
      }
    } else {
      let scale =
        crate::overlay::integer_buffer_scale(capture.physical_size.0, capture.logical_size.0);
      layer.wl_surface().set_buffer_scale(scale as i32);
      Scaling::Integer { scale }
    };
    tracing::debug!(
      output = cap_name,
      fractional = matches!(scaling, Scaling::Fractional { .. }),
      "picker layer surface created",
    );

    layer.commit();

    state.surface_to_window.insert(layer.wl_surface().id(), i);
    state.windows.push(Window {
      layer,
      placement_index: i,
      logical_w: 0,
      logical_h: 0,
      configured: false,
      scaling,
      last_applied: (0, 0, 0),
      frame_pending: false,
      mag_off: false,
    });
  }

  // wait for the initial Configure on every layer surface so we know its
  // logical size (physical derives from that + scale). don't wait for
  // preferred_scale: Hyprland sometimes emits it only after the first
  // buffer commit, so blocking on it would deadlock
  drain_until(&mut event_loop, &mut state, &conn, |s| {
    !s.windows.iter().all(|w| w.configured) && s.outcome.is_none()
  })?;
  if let Some(o) = state.outcome.take() {
    // a layer surface closed before every window configured, which is
    // always Cancelled
    return finish(state, &conn, o);
  }

  let display_handle = RawDisplayHandle::Wayland(WaylandDisplayHandle::new(
    NonNull::new(display_ptr).ok_or_else(|| anyhow!("null wl_display ptr"))?,
  ));
  let mut backend_surfaces = Vec::with_capacity(state.windows.len());
  for win in &state.windows {
    let surface_ptr = win.layer.wl_surface().id().as_ptr() as *mut c_void;
    let window_handle = RawWindowHandle::Wayland(WaylandWindowHandle::new(
      NonNull::new(surface_ptr).ok_or_else(|| anyhow!("null wl_surface ptr"))?,
    ));
    backend_surfaces.push(BackendSurface {
      display_handle,
      window_handle,
      initial_size: win.physical_size(),
      placement_index: win.placement_index,
    });
  }

  // join the toplevel enumeration started at run() entry. a panic there is
  // a bug, raised here as it is under the release profile's panic = "abort"
  let toplevels = toplevels_handle
    .join()
    .unwrap_or_else(|payload| std::panic::resume_unwind(payload));
  tracing::debug!(count = toplevels.len(), "picker toplevels");

  let base = if freeze {
    super::render::PickerBase::Frozen
  } else {
    super::render::PickerBase::Live {
      magnifier: state.screencopy_mgr.is_some(),
    }
  };
  let mut picker = create_picker_state(
    captures,
    warmed,
    backend_surfaces,
    toplevels,
    tooltip_space,
    initial_mode,
    base,
  )
  .context("create_picker_state")?;
  mark_all_dirty(&mut picker);
  state.picker = Some(picker);
  pump_dirty(&mut state);

  // the callback fires after each dispatch batch: drain the dirty queue
  // and handle exit
  event_loop
    .run(None, &mut state, |s| {
      if s.outcome.is_some() {
        s.loop_signal.stop();
      }
      pump_dirty(s);
      request_mag_capture(s);
    })
    .map_err(|e| dispatch_error(&conn, e))
    .context("calloop run")?;

  let outcome = state.outcome.take().unwrap_or(PickerOutcome::Cancelled);
  finish(state, &conn, outcome)
}

/// pump dispatches until `cond` flips false (initial-setup roundtrip)
fn drain_until<F: FnMut(&AppState) -> bool>(
  event_loop: &mut EventLoop<AppState>,
  state: &mut AppState,
  conn: &Connection,
  mut cond: F,
) -> Result<()> {
  while cond(state) {
    event_loop
      .dispatch(None, state)
      .map_err(|e| dispatch_error(conn, e))
      .context("event loop dispatch")?;
  }
  Ok(())
}

fn finish(
  mut state: AppState,
  conn: &Connection,
  outcome: PickerOutcome,
) -> Result<Option<crate::picker::Picked>> {
  // detach the stitch-only wgpu state from the picker UI. windows hold
  // wgpu surfaces that ref wl_surfaces, so the picker must drop before
  // the wayland state. None when the early-setup bail returned before
  // the picker was built
  let stitch = state
    .picker
    .take()
    .map(super::state::PickerState::into_stitch_assets);
  drop(state);
  // force-flush queued destroy requests. otherwise they sit in the send
  // buffer and Hyprland leaves the overlay on-screen until the socket
  // close races through. on Selected this dismisses the overlay before
  // the caller's gpu_stitch / capture_toplevel runs
  if let Err(e) = conn.flush() {
    tracing::warn!("flushing the overlay teardown: {e}");
  }
  match outcome {
    PickerOutcome::Continue => unreachable!("Continue never escapes route_input"),
    PickerOutcome::Cancelled => Ok(None),
    PickerOutcome::Selected { rect, handle } => {
      let stitch = stitch.expect("Selected only fires after the picker is built");
      Ok(Some(crate::picker::Picked {
        stitch,
        rect,
        handle,
      }))
    }
    PickerOutcome::Error(e) => Err(e),
  }
}

/// renders the dirty windows whose last frame the compositor has painted
///
/// runs after each dispatch batch. a window still waiting on its frame
/// callback keeps its changes for the callback's batch
fn pump_dirty(state: &mut AppState) {
  let AppState {
    picker: Some(picker),
    windows,
    qh,
    outcome,
    ..
  } = state
  else {
    return;
  };
  refresh_uniforms(picker, |idx| !windows[idx].frame_pending);
  let dirty = std::mem::take(&mut picker.dirty);
  for idx in dirty {
    let window = &mut windows[idx];
    if window.frame_pending {
      mark_window_dirty(&mut picker.dirty, idx);
      continue;
    }
    // the callback paces this window, and a running tween advances on it.
    // user_data = surface clone so CompositorHandler::frame knows which
    // window. render_window's present() commits this surface right after,
    // so the frame request lands on that commit
    let surface = window.layer.wl_surface().clone();
    surface.frame(qh, surface.clone());
    match render_window(picker, idx) {
      Ok(presented) => window.frame_pending = presented,
      Err(e) => {
        *outcome = Some(PickerOutcome::Error(e));
        return;
      }
    }
  }
}

fn route_input(state: &mut AppState, input: PickerInput) {
  let Some(picker) = state.picker.as_mut() else {
    return;
  };
  let outcome = handle_picker_input(picker, input);
  if let Some(delta) = picker.pending_nudge.take() {
    warp_cursor(state, delta);
  }
  if !matches!(outcome, PickerOutcome::Continue) {
    state.outcome = Some(outcome);
    state.loop_signal.stop();
  }
}

/// re-evaluates a window's physical buffer dims after a resize or rescale
///
/// runs after a Configure or PreferredScale event. no-op when nothing
/// changed
fn apply_scaling_change(state: &mut AppState, idx: usize) {
  // PreferredScale can arrive before the first Configure (Hyprland
  // does). logical_w/h are still 0 then and wp_viewport.set_destination
  // (0, 0) is a fatal protocol error. the scale is already stored, so
  // wait for the Configure handler to re-enter here with a real size
  if !state.windows[idx].configured {
    return;
  }
  let scale_120 = match &state.windows[idx].scaling {
    Scaling::Fractional { scale_120, .. } => scale_120.unwrap_or(0),
    Scaling::Integer { .. } => 0,
  };
  let snapshot = (
    state.windows[idx].logical_w,
    state.windows[idx].logical_h,
    scale_120,
  );
  if state.windows[idx].last_applied == snapshot {
    return;
  }
  state.windows[idx].last_applied = snapshot;

  let win = &state.windows[idx];
  let (phys_w, phys_h) = win.physical_size();
  tracing::debug!(
    window = idx,
    logical_w = win.logical_w,
    logical_h = win.logical_h,
    scale_120,
    phys_w,
    phys_h,
    "picker surface scaled",
  );
  if let Scaling::Fractional { viewport, .. } = &win.scaling {
    viewport.set_destination(win.logical_w as i32, win.logical_h as i32);
  }
  if let Some(picker) = state.picker.as_mut() {
    let cfg = &mut picker.windows[idx].config;
    if cfg.width != phys_w || cfg.height != phys_h {
      cfg.width = phys_w;
      cfg.height = phys_h;
      reconfigure_surface(picker, idx);
    }
    // pixel_size follows the surface size
    picker.windows[idx].stale = true;
    mark_window_dirty(&mut picker.dirty, idx);
  }
}

/// how the picker moves the OS pointer along with arrow-key nudges
///
/// all take wl_fixed_t (24.8) coordinates, so sub-pixel nudges on HiDPI hit
/// exact pixels and the compositor's Motion echo matches `cursor_vd`
enum WaylandWarp {
  /// pointer-warp-v1, to a position on one of our surfaces
  PointerWarp(WpPointerWarpV1),
  /// wlr-virtual-pointer-v1's relative `motion` (wlroots, Hyprland)
  VirtualPointer(ZwlrVirtualPointerV1),
  /// `org_kde_kwin_fake_input`'s relative `pointer_motion` (KWin)
  FakeInput(OrgKdeKwinFakeInput),
}

/// moves the OS pointer by an arrow-key nudge of `delta` VD pixels, to the
/// picker's `cursor_vd`
fn warp_cursor(state: &AppState, (dx, dy): (f64, f64)) {
  match &state.cursor_warp {
    Some(WaylandWarp::PointerWarp(warp)) => {
      let (Some(picker), Some(pointer), Some(serial)) = (
        state.picker.as_ref(),
        state.pointer.as_ref(),
        state.pointer_enter_serial,
      ) else {
        // before the pointer first enters a picker surface the compositor
        // would reject the warp anyway
        return;
      };
      let Some((x, y)) = picker.cursor_vd else {
        return;
      };
      // the nudge is clamped to the desktop, so some window holds it
      let Some(window) = state.windows.iter().find(|w| {
        let p = &picker.placements[w.placement_index];
        let (ox, oy) = (f64::from(p.logical_origin.0), f64::from(p.logical_origin.1));
        (ox..ox + f64::from(p.logical_size.0)).contains(&x)
          && (oy..oy + f64::from(p.logical_size.1)).contains(&y)
      }) else {
        return;
      };
      let origin = picker.placements[window.placement_index].logical_origin;
      warp.warp_pointer(
        window.layer.wl_surface(),
        pointer.pointer(),
        x - f64::from(origin.0),
        y - f64::from(origin.1),
        serial,
      );
    }
    Some(WaylandWarp::VirtualPointer(vp)) => {
      // the time field is monotonic-ms per protocol, but sway/Hyprland
      // ignore it for relative motion, so 0 is fine
      vp.motion(0, dx, dy);
      vp.frame();
    }
    Some(WaylandWarp::FakeInput(fi)) => fi.pointer_motion(dx, dy),
    None => {}
  }
}
