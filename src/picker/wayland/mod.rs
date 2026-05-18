//! Wayland-direct picker backend.
//!
//! Uses wlr-layer-shell on the OVERLAY layer so the picker behaves as an
//! overlay panel (same surface role as a notification daemon or status bar)
//! rather than a tilable window — tiling compositors leave layer surfaces
//! out of their layout, so showing the picker doesn't reshuffle the user's
//! windows.
//!
//! Built on `smithay-client-toolkit`: it provides the LayerShell + Seat +
//! Keyboard (with built-in OS-style key repeat) + Pointer + Output plumbing
//! we'd otherwise hand-roll. We add `wp_fractional_scale_v1` +
//! `wp_viewporter` manually because sctk 0.19 doesn't ship them.
//!
//! One fresh `wl_display` connection per `run` call; the daemon's capture
//! connection is *not* shared. Cost is a few µs of socket setup; benefit is
//! total isolation between event queues and a clean teardown.

pub(super) mod toplevels;

use std::collections::HashMap;
use std::ffi::c_void;
use std::ptr::NonNull;

use anyhow::{Context, Result, anyhow};
use raw_window_handle::{
    RawDisplayHandle, RawWindowHandle, WaylandDisplayHandle, WaylandWindowHandle,
};
use smithay_client_toolkit::{
    compositor::{CompositorHandler, CompositorState},
    delegate_compositor, delegate_keyboard, delegate_layer, delegate_output, delegate_pointer,
    delegate_registry, delegate_seat, delegate_shm,
    output::{OutputHandler, OutputState},
    reexports::{
        calloop::{EventLoop, LoopHandle, LoopSignal},
        calloop_wayland_source::WaylandSource,
    },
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
    shm::{Shm, ShmHandler},
};
use wayland_backend::client::ObjectId;
use wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle, delegate_noop,
    globals::registry_queue_init,
    protocol::{wl_keyboard::WlKeyboard, wl_output::WlOutput, wl_pointer::WlPointer,
               wl_seat::WlSeat, wl_surface::WlSurface},
};
use wayland_protocols::wp::fractional_scale::v1::client::{
    wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1,
    wp_fractional_scale_v1::{self, WpFractionalScaleV1},
};
use wayland_protocols::wp::viewporter::client::{
    wp_viewport::WpViewport, wp_viewporter::WpViewporter,
};

use super::OutputCapture;
use super::app::{PickerOutcome, handle_picker_input, mark_all_dirty, mark_window_dirty};
use super::geom::Modifiers;
use super::input::{PickerButton, PickerInput, PickerKey};
use super::render::{
    BackendSurface, PickerState, Prewarmed, create_picker_state, reconfigure_surface,
    render_window,
};
use crate::NAME;
use crate::image::Picture;

/// How we ask the compositor to scale our buffer onto the display. We
/// always prefer the crisp fractional path; only fall back to integer
/// buffer_scale if the compositor lacks wp_viewporter or wp_fractional_scale.
enum Scaling {
    /// Primary path: buffer at native physical pixels, `wp_viewport` maps
    /// 1:1 to a logical-sized destination. Zero scaling step at display
    /// time on fractional-scale outputs.
    Fractional {
        viewport: WpViewport,
        _fractional: WpFractionalScaleV1,
        /// `scale × 120` (the protocol's fixed-denominator encoding). `None`
        /// until the compositor sends `preferred_scale`. We render at logical
        /// dims in the meantime; the next event fires `apply_scaling_change`
        /// which reconfigures wgpu to physical dims.
        scale_120: Option<u32>,
    },
    /// Fallback: `wl_surface.set_buffer_scale(N)` with `N = ceil(physical /
    /// logical)`. Buffer is oversampled, compositor downsamples.
    Integer { scale: u32 },
}

struct Window {
    layer: LayerSurface,
    placement_index: usize,
    /// Last surface-local logical size from a layer Configure event.
    logical_w: u32,
    logical_h: u32,
    configured: bool,
    scaling: Scaling,
    /// `(logical_w, logical_h, scale_120_or_0)` last reflected to compositor
    /// + wgpu. Repeat Configure / PreferredScale with the same values are
    /// skipped — Hyprland fires repeats and we don't want to churn the
    /// swapchain.
    last_applied: (u32, u32, u32),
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
            Scaling::Fractional { scale_120: None, .. } => (self.logical_w, self.logical_h),
            Scaling::Integer { scale } => (self.logical_w * scale, self.logical_h * scale),
        }
    }
}

struct AppState {
    // sctk-managed
    registry: RegistryState,
    output: OutputState,
    compositor: CompositorState,
    seat: SeatState,
    shm: Shm,
    layer_shell: LayerShell,

    // hand-bound (sctk has no fractional-scale module)
    viewporter: Option<WpViewporter>,
    fractional_mgr: Option<WpFractionalScaleManagerV1>,

    loop_signal: LoopSignal,
    /// Needed for `get_keyboard_with_repeat`: sctk installs a calloop timer
    /// that fires our repeat callback at the compositor's reported rate.
    loop_handle: LoopHandle<'static, Self>,

    pointer: Option<ThemedPointer>,
    keyboard: Option<WlKeyboard>,
    /// Which window the pointer is currently over. wl_pointer's enter/leave
    /// events identify the surface; we look up window index from there.
    pointer_focus: Option<usize>,
    modifiers: Modifiers,

    windows: Vec<Window>,
    /// wl_surface ID → window index (for routing pointer events).
    surface_to_window: HashMap<ObjectId, usize>,

    picker: Option<PickerState>,
    /// What the event loop returns when it exits. Filled by route_input /
    /// LayerShellHandler::closed; LoopSignal::stop is called on transition
    /// from None to Some.
    outcome: Option<PickerOutcome>,
}

pub(crate) fn run(
    captures: Vec<OutputCapture>,
    warmed: &Prewarmed,
) -> Result<Option<Picture>> {
    let conn =
        Connection::connect_to_env().context("connecting to wayland for picker")?;
    let display_ptr = conn.backend().display_ptr() as *mut c_void;

    let (globals, event_queue) =
        registry_queue_init::<AppState>(&conn).context("registry init for picker")?;
    let qh: QueueHandle<AppState> = event_queue.handle();

    let registry = RegistryState::new(&globals);
    let output = OutputState::new(&globals, &qh);
    let compositor = CompositorState::bind(&globals, &qh)
        .map_err(|e| anyhow!("binding wl_compositor: {e}"))?;
    let seat = SeatState::new(&globals, &qh);
    let shm = Shm::bind(&globals, &qh).map_err(|e| anyhow!("binding wl_shm: {e}"))?;
    let layer_shell = LayerShell::bind(&globals, &qh).map_err(|e| {
        anyhow!("binding zwlr_layer_shell_v1 (compositor doesn't support layer-shell?): {e}")
    })?;
    let viewporter: Option<WpViewporter> = globals.bind(&qh, 1..=1, ()).ok();
    let fractional_mgr: Option<WpFractionalScaleManagerV1> = globals.bind(&qh, 1..=1, ()).ok();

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
        loop_signal,
        loop_handle,
        pointer: None,
        keyboard: None,
        pointer_focus: None,
        modifiers: Modifiers::default(),
        windows: Vec::new(),
        surface_to_window: HashMap::new(),
        picker: None,
        outcome: None,
    };

    // calloop wraps the event queue; from here on, dispatching goes through
    // `event_loop.dispatch` (manual phase) or `event_loop.run` (main loop).
    let mut event_loop = event_loop;
    WaylandSource::new(conn.clone(), event_queue)
        .insert(state.loop_handle.clone())
        .map_err(|e| anyhow!("inserting WaylandSource into calloop: {e:?}"))?;

    // Roundtrip via calloop so OutputState fills in with available outputs +
    // SeatState fires new_capability for the seat's pointer/keyboard.
    drain_until(
        &mut event_loop,
        &mut state,
        |s| !s.output.outputs().any(|_| true) || s.keyboard.is_none(),
    )?;

    // Per capture: find the matching wl_output (by name), create a layer
    // surface anchored to all edges, hook up viewport/fractional-scale if
    // available, commit (empty initial commit triggers Configure).
    for (i, capture) in captures.iter().enumerate() {
        let cap_name = capture.name.as_deref().ok_or_else(|| {
            anyhow!("capture {i} has no output name (can't match to wl_output)")
        })?;
        let wl_output = state
            .output
            .outputs()
            .find(|o| state.output.info(o).and_then(|i| i.name).as_deref() == Some(cap_name))
            .ok_or_else(|| {
                anyhow!("no wl_output named {cap_name:?} for capture {i} (hot-unplugged?)")
            })?;

        let surface = state.compositor.create_surface(&qh);
        let layer = state.layer_shell.create_layer_surface(
            &qh,
            surface,
            Layer::Overlay,
            Some(NAME),
            Some(&wl_output),
        );
        layer.set_anchor(Anchor::TOP | Anchor::BOTTOM | Anchor::LEFT | Anchor::RIGHT);
        layer.set_keyboard_interactivity(KeyboardInteractivity::Exclusive);
        layer.set_exclusive_zone(-1);

        let scaling = match (&state.viewporter, &state.fractional_mgr) {
            (Some(vp), Some(fsm)) => {
                let fractional = fsm.get_fractional_scale(layer.wl_surface(), &qh, i);
                let viewport = vp.get_viewport(layer.wl_surface(), &qh, ());
                layer.wl_surface().set_buffer_scale(1);
                Scaling::Fractional {
                    viewport,
                    _fractional: fractional,
                    scale_120: None,
                }
            }
            _ => {
                let scale = {
                    let phys = capture.physical_size.0 as f64;
                    let log = capture.logical_size.0.max(1) as f64;
                    (phys / log).ceil().max(1.0) as u32
                };
                layer.wl_surface().set_buffer_scale(scale as i32);
                Scaling::Integer { scale }
            }
        };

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
        });
    }

    // Wait for the initial Configure on every layer surface (so we know its
    // logical size — physical size derives from that + scale). We don't wait
    // for preferred_scale; Hyprland sometimes only emits it after the first
    // buffer commit, so it's a chicken-and-egg if we block.
    drain_until(&mut event_loop, &mut state, |s| {
        !s.windows.iter().all(|w| w.configured) && s.outcome.is_none()
    })?;
    if let Some(o) = state.outcome.take() {
        return finish(state, &conn, o);
    }

    // Build wgpu surfaces from the now-configured layer surfaces.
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

    // Snapshot toplevels once now — the picker freezes the UI under a
    // screenshot overlay, so re-querying on every Space-press would buy
    // nothing. Failures and missing backends both yield an empty list:
    // window-mode then falls back to per-monitor selection.
    let toplevels = crate::picker::toplevels::detect()
        .and_then(|src| match src.list() {
            Ok(t) => Some(t),
            Err(e) => {
                eprintln!("[{}] toplevel enumeration failed: {e}", NAME);
                None
            }
        })
        .unwrap_or_default();

    let mut picker = create_picker_state(captures, warmed, backend_surfaces, toplevels)
        .context("create_picker_state")?;
    mark_all_dirty(&mut picker);
    state.picker = Some(picker);
    pump_dirty(&mut state);

    // Main loop. The third callback fires after each dispatch batch — we
    // drain the dirty queue + handle exit there. sctk's keyboard repeat
    // fires `press_key` via a calloop timer, so arrow nudges keep coming
    // as long as the key is held.
    event_loop
        .run(None, &mut state, |s| {
            if s.outcome.is_some() {
                s.loop_signal.stop();
            }
            pump_dirty(s);
        })
        .context("calloop run")?;

    let outcome = state
        .outcome
        .take()
        .unwrap_or(PickerOutcome::Cancelled);
    finish(state, &conn, outcome)
}

/// Drive the event loop manually until `cond` returns false. Used during
/// initial setup (before the main `run`) to pump roundtrips.
fn drain_until<F: FnMut(&AppState) -> bool>(
    event_loop: &mut EventLoop<AppState>,
    state: &mut AppState,
    mut cond: F,
) -> Result<()> {
    while cond(state) {
        event_loop
            .dispatch(None, state)
            .context("event loop dispatch")?;
    }
    Ok(())
}

fn finish(
    mut state: AppState,
    conn: &Connection,
    outcome: PickerOutcome,
) -> Result<Option<Picture>> {
    // Drop wgpu state (and the surfaces it holds) before wayland state, so
    // the wgpu surfaces release their references to wl_surfaces first.
    drop(state.picker.take());
    drop(state);
    // Force the destroy requests we just queued (from dropping the
    // LayerSurfaces / WlSurfaces in state) out to the compositor — otherwise
    // they sit in the wayland-client send buffer and the compositor never
    // sees them before our process closes the socket, leaving the overlay
    // visually present until the connection itself drops (which on Hyprland
    // can lag perceptibly).
    let _ = conn.flush();
    match outcome {
        PickerOutcome::Continue => unreachable!("Continue never escapes route_input"),
        PickerOutcome::Cancelled => Ok(None),
        PickerOutcome::Selected(pic) => Ok(Some(pic)),
        PickerOutcome::Error(e) => Err(e),
    }
}

fn pump_dirty(state: &mut AppState) {
    let Some(picker) = state.picker.as_mut() else {
        return;
    };
    let dirty = std::mem::take(&mut picker.dirty);
    for idx in dirty {
        if let Err(e) = render_window(picker, idx) {
            state.outcome = Some(PickerOutcome::Error(e));
            return;
        }
    }
}

fn route_input(state: &mut AppState, input: PickerInput) {
    let Some(picker) = state.picker.as_mut() else {
        return;
    };
    let outcome = handle_picker_input(picker, input);
    if !matches!(outcome, PickerOutcome::Continue) {
        state.outcome = Some(outcome);
        state.loop_signal.stop();
    }
}

/// Re-evaluate a window's physical buffer dims after a Configure or
/// PreferredScale event. Skips all work when nothing actually changed.
fn apply_scaling_change(state: &mut AppState, idx: usize) {
    let scale_120 = match &state.windows[idx].scaling {
        Scaling::Fractional { scale_120, .. } => scale_120.unwrap_or(0),
        Scaling::Integer { .. } => 0,
    };
    let snapshot = (state.windows[idx].logical_w, state.windows[idx].logical_h, scale_120);
    if state.windows[idx].last_applied == snapshot {
        return;
    }
    state.windows[idx].last_applied = snapshot;

    let win = &state.windows[idx];
    let (phys_w, phys_h) = win.physical_size();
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
        mark_window_dirty(picker, idx);
    }
}

/// Map an xkb keysym to our picker key set. Returns `None` for keys we
/// don't react to (so the keyboard repeat machinery doesn't waste a timer).
fn map_keysym(sym: Keysym) -> Option<PickerKey> {
    match sym {
        Keysym::Escape => Some(PickerKey::Escape),
        Keysym::space => Some(PickerKey::Space),
        Keysym::Up => Some(PickerKey::ArrowUp),
        Keysym::Down => Some(PickerKey::ArrowDown),
        Keysym::Left => Some(PickerKey::ArrowLeft),
        Keysym::Right => Some(PickerKey::ArrowRight),
        _ => None,
    }
}

// ===== sctk trait impls =====

impl CompositorHandler for AppState {
    fn scale_factor_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlSurface,
        _: i32,
    ) {
    }
    fn transform_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlSurface,
        _: wayland_client::protocol::wl_output::Transform,
    ) {
    }
    fn frame(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlSurface, _: u32) {}
    fn surface_enter(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlSurface, _: &WlOutput) {}
    fn surface_leave(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlSurface, _: &WlOutput) {}
}

impl OutputHandler for AppState {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.output
    }
    fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: WlOutput) {}
    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: WlOutput) {}
    fn output_destroyed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: WlOutput) {}
}

impl SeatHandler for AppState {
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
                // Themed pointer so we can set the crosshair cursor while in
                // the picker. `wp_cursor_shape_v1` is the fast path (just send
                // an enum); the legacy fallback loads a cursor image into
                // `cursor_surface` from `XCURSOR_THEME`.
                let cursor_surface = self.compositor.create_surface(qh);
                match self.seat.get_pointer_with_theme(
                    qh,
                    &seat,
                    self.shm.wl_shm(),
                    cursor_surface,
                    ThemeSpec::default(),
                ) {
                    Ok(p) => self.pointer = Some(p),
                    Err(e) => eprintln!("[{}] themed pointer init failed: {e}", crate::NAME),
                }
            }
            Capability::Keyboard if self.keyboard.is_none() => {
                // get_keyboard_with_repeat installs a calloop timer that
                // fires our callback at the compositor's reported rate.
                // sctk uses `press_key` for the *initial* press; the timer
                // callback handles every subsequent repeat. Both route the
                // same PickerInput::KeyPressed, so arrow nudges keep firing
                // as long as the key is held.
                let loop_handle = self.loop_handle.clone();
                if let Ok(k) = self.seat.get_keyboard_with_repeat(
                    qh,
                    &seat,
                    None,
                    loop_handle,
                    Box::new(|state, _kbd, event| {
                        if let Some(key) = map_keysym(event.keysym) {
                            route_input(state, PickerInput::KeyPressed { key });
                        }
                    }),
                ) {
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

impl KeyboardHandler for AppState {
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
    fn leave(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlKeyboard, _: &WlSurface, _: u32) {
    }
    fn press_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlKeyboard,
        _: u32,
        event: KeyEvent,
    ) {
        if let Some(key) = map_keysym(event.keysym) {
            route_input(self, PickerInput::KeyPressed { key });
        }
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
        modifiers: SctkModifiers,
        _: u32,
    ) {
        let mods = Modifiers {
            shift: modifiers.shift,
            ctrl: modifiers.ctrl,
            alt: modifiers.alt,
        };
        if mods != self.modifiers {
            self.modifiers = mods;
            route_input(self, PickerInput::Modifiers { mods });
        }
    }
}

impl PointerHandler for AppState {
    fn pointer_frame(
        &mut self,
        conn: &Connection,
        _: &QueueHandle<Self>,
        _: &WlPointer,
        events: &[PointerEvent],
    ) {
        for ev in events {
            let win_idx = self.surface_to_window.get(&ev.surface.id()).copied();
            match ev.kind {
                PointerEventKind::Enter { .. } => {
                    let Some(idx) = win_idx else { continue };
                    self.pointer_focus = Some(idx);
                    // Per wayland spec the cursor must be (re)set on every
                    // enter event — the compositor resets it back to the
                    // default whenever the pointer crosses surfaces.
                    if let Some(p) = self.pointer.as_ref()
                        && let Err(e) = p.set_cursor(conn, CursorIcon::Crosshair)
                    {
                        eprintln!("[{}] set_cursor(crosshair) failed: {e}", crate::NAME);
                    }
                    send_pointer_moved(self, idx, ev.position.0, ev.position.1);
                }
                PointerEventKind::Leave { .. } => {
                    if self.pointer_focus == win_idx {
                        self.pointer_focus = None;
                    }
                }
                PointerEventKind::Motion { .. } => {
                    if let Some(idx) = self.pointer_focus {
                        send_pointer_moved(self, idx, ev.position.0, ev.position.1);
                    }
                }
                PointerEventKind::Press { button, .. } if button == BTN_LEFT => {
                    if self.pointer_focus.is_some() {
                        route_input(
                            self,
                            PickerInput::PointerButton {
                                button: PickerButton::Left,
                                pressed: true,
                            },
                        );
                    }
                }
                PointerEventKind::Release { button, .. } if button == BTN_LEFT => {
                    if self.pointer_focus.is_some() {
                        route_input(
                            self,
                            PickerInput::PointerButton {
                                button: PickerButton::Left,
                                pressed: false,
                            },
                        );
                    }
                }
                _ => {}
            }
        }
    }
}

/// Surface-local logical coords → VD coords (compositor logical pixels,
/// virtual-desktop origin) by adding the output's logical_origin.
fn send_pointer_moved(state: &mut AppState, window: usize, surface_x: f64, surface_y: f64) {
    let Some(picker) = state.picker.as_ref() else {
        return;
    };
    let placement = &picker.placements[picker.windows[window].placement_index];
    let position = (
        placement.logical_origin.0 as f64 + surface_x,
        placement.logical_origin.1 as f64 + surface_y,
    );
    route_input(state, PickerInput::PointerMoved { position });
}

impl LayerShellHandler for AppState {
    fn closed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &LayerSurface) {
        self.outcome = Some(PickerOutcome::Cancelled);
        self.loop_signal.stop();
    }
    fn configure(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        layer: &LayerSurface,
        configure: LayerSurfaceConfigure,
        _serial: u32,
    ) {
        // sctk already ack_configure'd before calling us.
        let layer_id = layer.wl_surface().id();
        let Some(idx) = self.windows.iter().position(|w| w.layer.wl_surface().id() == layer_id)
        else {
            return;
        };
        self.windows[idx].logical_w = configure.new_size.0.max(1);
        self.windows[idx].logical_h = configure.new_size.1.max(1);
        self.windows[idx].configured = true;
        apply_scaling_change(self, idx);
    }
}

impl ProvidesRegistryState for AppState {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry
    }
    registry_handlers!(OutputState, SeatState);
}

// wp_fractional_scale_v1 → PreferredScale (sctk doesn't ship a handler).
// The proxy's user-data is the window index, so the dispatch can resolve
// without an ObjectId lookup.
impl Dispatch<WpFractionalScaleV1, usize> for AppState {
    fn event(
        state: &mut Self,
        _: &WpFractionalScaleV1,
        event: wp_fractional_scale_v1::Event,
        idx: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let wp_fractional_scale_v1::Event::PreferredScale { scale } = event else {
            return;
        };
        let Some(win) = state.windows.get_mut(*idx) else {
            return;
        };
        if let Scaling::Fractional { scale_120, .. } = &mut win.scaling {
            *scale_120 = Some(scale);
        }
        apply_scaling_change(state, *idx);
    }
}

impl ShmHandler for AppState {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

delegate_compositor!(AppState);
delegate_output!(AppState);
delegate_seat!(AppState);
delegate_keyboard!(AppState);
delegate_pointer!(AppState);
delegate_layer!(AppState);
delegate_registry!(AppState);
delegate_shm!(AppState);

// Factory globals never emit events.
delegate_noop!(AppState: WpViewporter);
delegate_noop!(AppState: WpViewport);
delegate_noop!(AppState: WpFractionalScaleManagerV1);
