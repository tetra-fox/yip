//! Wayland picker backend. `wlr-layer-shell` on OVERLAY so tiling
//! compositors leave us out of their window layout. Built on sctk; we
//! hand-bind `wp_fractional_scale_v1` + `wp_viewporter` since sctk
//! doesn't ship them. Each `run` opens its own `wl_display` connection
//! (the daemon's capture connection is not shared) for clean teardown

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
    protocol::{
        wl_keyboard::WlKeyboard, wl_output::WlOutput, wl_pointer::WlPointer, wl_seat::WlSeat,
        wl_surface::WlSurface,
    },
};
use wayland_protocols::wp::fractional_scale::v1::client::{
    wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1,
    wp_fractional_scale_v1::{self, WpFractionalScaleV1},
};
use wayland_protocols::wp::viewporter::client::{
    wp_viewport::WpViewport, wp_viewporter::WpViewporter,
};
use wayland_protocols_wlr::virtual_pointer::v1::client::{
    zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1,
    zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1,
};

use crate::capture::OutputCapture;
use crate::gpu::Prewarmed;

use super::app::{PickerOutcome, handle_picker_input, mark_all_dirty, mark_window_dirty};
use super::geom::Modifiers;
use super::input::{PickerButton, PickerInput, PickerKey};
use super::render::{
    BackendSurface, OsCursorWarp, PickerMode, PickerState, create_picker_state,
    reconfigure_surface, render_window,
};
use crate::NAME;
use crate::capture::ToplevelInfo;

/// fractional path is preferred (zero-scale at display time);
/// `Integer` falls back when wp_viewporter/wp_fractional_scale aren't bound
enum Scaling {
    Fractional {
        viewport: WpViewport,
        _fractional: WpFractionalScaleV1,
        /// `scale × 120` (protocol's fixed-denominator encoding). `None`
        /// until the compositor sends `preferred_scale`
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
    /// `(logical_w, logical_h, scale_120_or_0)` last applied. used to skip
    /// no-op Configure / PreferredScale repeats from Hyprland so we don't
    /// pointlessly redo the surface setup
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
            Scaling::Fractional {
                scale_120: None, ..
            } => (self.logical_w, self.logical_h),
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
    /// wlr-virtual-pointer-v1 -- used by arrow-key nudges to warp the OS
    /// cursor with sub-pixel precision (the protocol's `motion` takes
    /// wl_fixed deltas, 24.8 fixed-point). The manager is bound at
    /// startup; the per-seat pointer is created when the seat's
    /// keyboard capability fires (we don't track multi-seat -- first
    /// seat with a keyboard wins, matching how we set up the keyboard)
    virtual_pointer_mgr: Option<ZwlrVirtualPointerManagerV1>,
    virtual_pointer: Option<ZwlrVirtualPointerV1>,

    loop_signal: LoopSignal,
    /// required by `get_keyboard_with_repeat` (installs a calloop timer
    /// for the repeat callback)
    loop_handle: LoopHandle<'static, Self>,
    /// queue handle, stashed so post-dispatch code (e.g. `pump_dirty`)
    /// can register `wl_surface.frame` callbacks for animation without
    /// re-deriving the handle each call
    qh: QueueHandle<Self>,

    pointer: Option<ThemedPointer>,
    keyboard: Option<WlKeyboard>,
    /// Window the pointer is over, resolved from enter/leave events
    pointer_focus: Option<usize>,
    modifiers: Modifiers,

    windows: Vec<Window>,
    surface_to_window: HashMap<ObjectId, usize>,

    picker: Option<PickerState>,
    /// what the event loop returns. LoopSignal::stop is called on the
    /// None->Some transition
    outcome: Option<PickerOutcome>,
}

pub(crate) fn run(
    captures: Vec<OutputCapture>,
    warmed: &Prewarmed,
    tooltip_space: crate::cli::CoordinateSpace,
    initial_mode: PickerMode,
    capturer_toplevels: Vec<ToplevelInfo>,
) -> Result<Option<crate::picker::Picked>> {
    // kick off the toplevel enumeration on a worker thread so it runs
    // in parallel with the picker's wayland connect / globals bind /
    // layer-surface configure roundtrips. result joined right before
    // create_picker_state which is what consumes it. the capturer-side
    // toplevel snapshot moves into the closure so window-mode rects
    // come back with their identifiers already bound
    let toplevels_handle = std::thread::spawn(move || {
        let rects = crate::picker::toplevels::detect()
            .and_then(|src| match src.list() {
                Ok(t) => Some(t),
                Err(e) => {
                    tracing::warn!("toplevel enumeration failed: {e}");
                    None
                }
            })
            .unwrap_or_default();
        crate::picker::toplevels::merge_identifiers(rects, capturer_toplevels)
    });

    let conn = Connection::connect_to_env().context("connecting to wayland for picker")?;
    let display_ptr = conn.backend().display_ptr() as *mut c_void;

    let (globals, event_queue) =
        registry_queue_init::<AppState>(&conn).context("registry init for picker")?;
    let qh: QueueHandle<AppState> = event_queue.handle();

    let registry = RegistryState::new(&globals);
    let output = OutputState::new(&globals, &qh);
    let compositor =
        CompositorState::bind(&globals, &qh).map_err(|e| anyhow!("binding wl_compositor: {e}"))?;
    let seat = SeatState::new(&globals, &qh);
    let shm = Shm::bind(&globals, &qh).map_err(|e| anyhow!("binding wl_shm: {e}"))?;
    let layer_shell = LayerShell::bind(&globals, &qh).map_err(|e| {
        anyhow!("binding zwlr_layer_shell_v1 (compositor doesn't support layer-shell?): {e}")
    })?;
    let viewporter: Option<WpViewporter> = globals.bind(&qh, 1..=1, ()).ok();
    let fractional_mgr: Option<WpFractionalScaleManagerV1> = globals.bind(&qh, 1..=1, ()).ok();
    let virtual_pointer_mgr: Option<ZwlrVirtualPointerManagerV1> =
        globals.bind(&qh, 1..=2, ()).ok();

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
        virtual_pointer: None,
        loop_signal,
        loop_handle,
        qh: qh.clone(),
        pointer: None,
        keyboard: None,
        pointer_focus: None,
        modifiers: Modifiers::default(),
        windows: Vec::new(),
        surface_to_window: HashMap::new(),
        picker: None,
        outcome: None,
    };

    let mut event_loop = event_loop;
    WaylandSource::new(conn.clone(), event_queue)
        .insert(state.loop_handle.clone())
        .map_err(|e| anyhow!("inserting WaylandSource into calloop: {e:?}"))?;

    // roundtrip until OutputState has outputs + SeatState has fired
    // new_capability for the keyboard
    drain_until(&mut event_loop, &mut state, |s| {
        !s.output.outputs().any(|_| true) || s.keyboard.is_none()
    })?;
    for (i, capture) in captures.iter().enumerate() {
        let cap_name = capture
            .name
            .as_deref()
            .ok_or_else(|| anyhow!("capture {i} has no output name (can't match to wl_output)"))?;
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

    // wait for the initial Configure on every layer surface (so we know its
    // logical size - physical size derives from that + scale). We don't wait
    // for preferred_scale; Hyprland sometimes only emits it after the first
    // buffer commit, so it's a chicken-and-egg if we block
    drain_until(&mut event_loop, &mut state, |s| {
        !s.windows.iter().all(|w| w.configured) && s.outcome.is_none()
    })?;
    if let Some(o) = state.outcome.take() {
        // early-setup bail before any window configured: outcome is
        // Cancelled or Error, never Selected
        return finish(state, &conn, o);
    }

    // build wgpu surfaces from the now-configured layer surfaces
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

    // snapshot toplevels once - the picker freezes the UI under a
    // screenshot, so re-querying on each Space buys nothing. backend
    // started this query in parallel back at run() entry; here we just
    // join the result. missing/failed -> empty list -> window-mode
    // falls back to per-monitor
    let toplevels = toplevels_handle.join().unwrap_or_default();

    let mut picker = create_picker_state(
        captures,
        warmed,
        backend_surfaces,
        toplevels,
        tooltip_space,
        initial_mode,
    )
    .context("create_picker_state")?;
    if let Some(vp) = state.virtual_pointer.clone() {
        picker.cursor_warp = Some(Box::new(WaylandWarp { vp }));
    }
    mark_all_dirty(&mut picker);
    state.picker = Some(picker);
    pump_dirty(&mut state);

    // the third callback fires after each dispatch batch - we drain
    // the dirty queue + handle exit there
    event_loop
        .run(None, &mut state, |s| {
            if s.outcome.is_some() {
                s.loop_signal.stop();
            }
            pump_dirty(s);
        })
        .context("calloop run")?;

    let outcome = state.outcome.take().unwrap_or(PickerOutcome::Cancelled);
    finish(state, &conn, outcome)
}

/// manually pump dispatches until `cond` flips false (initial-setup roundtrip)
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
) -> Result<Option<crate::picker::Picked>> {
    // detach the stitch-only wgpu state from the picker UI. windows hold
    // wgpu surfaces which hold refs to wl_surfaces, so the picker has to
    // drop before the wayland state does. None when the early-setup bail
    // returned before the picker was built (Selected can't reach this)
    let stitch = state.picker.take().map(|p| p.into_stitch_assets());
    drop(state);
    // force-flush queued destroy requests, otherwise they sit in the
    // client send buffer and Hyprland leaves the overlay on-screen until
    // the socket close races through. on Selected this is what dismisses
    // the overlay before the caller's gpu_stitch / capture_toplevel runs
    let _ = conn.flush();
    match outcome {
        PickerOutcome::Continue => unreachable!("Continue never escapes route_input"),
        PickerOutcome::Cancelled => Ok(None),
        PickerOutcome::Selected {
            corner_a,
            corner_b,
            handles,
        } => {
            let stitch = stitch.expect("Selected only fires after the picker is built");
            Ok(Some(crate::picker::Picked {
                stitch,
                corner_a,
                corner_b,
                handles,
            }))
        }
        PickerOutcome::Error(e) => Err(e),
    }
}

fn pump_dirty(state: &mut AppState) {
    let Some(picker) = state.picker.as_mut() else {
        return;
    };
    // animation drive: while a tween is in flight, attach a
    // wl_surface.frame callback to the next commit so the compositor
    // wakes us at the right moment for the next animation step.
    // vsync-aligned and adapts to whatever refresh rate the monitor
    // is at. one callback total (not per dirty window) -- it just
    // needs *some* surface that's about to commit a buffer; the
    // post-dispatch flow re-marks dirty for the next tick
    let want_frame_callback = picker.tween_active();
    let dirty = std::mem::take(&mut picker.dirty);
    let mut frame_callback_registered = false;
    for idx in dirty {
        if want_frame_callback && !frame_callback_registered {
            let surface = state.windows[idx].layer.wl_surface().clone();
            // user_data = surface clone so CompositorHandler::frame
            // can identify which window the callback was for. wgpu's
            // present() inside render_window commits this surface
            // right after, so the frame request lands on that commit
            surface.frame(&state.qh, surface.clone());
            frame_callback_registered = true;
        }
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

/// re-evaluate a window's physical buffer dims after a Configure or
/// PreferredScale event. Skips all work when nothing actually changed
fn apply_scaling_change(state: &mut AppState, idx: usize) {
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

/// map an xkb keysym to our picker key set. Returns `None` for keys we
/// don't react to (so the keyboard repeat machinery doesn't waste a timer)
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
    fn frame(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlSurface, _: u32) {
        // wl_surface.frame callback we registered in pump_dirty has
        // resolved -- the compositor is ready for our next animation
        // frame. tick the tween (writes new uniforms + marks dirty);
        // pump_dirty will render and request the next callback as
        // long as tween_active stays true
        let Some(picker) = self.picker.as_mut() else {
            return;
        };
        super::app::tick_tween(picker);
    }
    fn surface_enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlSurface,
        _: &WlOutput,
    ) {
    }
    fn surface_leave(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlSurface,
        _: &WlOutput,
    ) {
    }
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
                // themed pointer so we can set the crosshair cursor while in
                // the picker. `wp_cursor_shape_v1` is the fast path (just send
                // an enum); the legacy fallback loads a cursor image into
                // `cursor_surface` from `XCURSOR_THEME`
                let cursor_surface = self.compositor.create_surface(qh);
                match self.seat.get_pointer_with_theme(
                    qh,
                    &seat,
                    self.shm.wl_shm(),
                    cursor_surface,
                    ThemeSpec::default(),
                ) {
                    Ok(p) => self.pointer = Some(p),
                    Err(e) => tracing::warn!("themed pointer init failed: {e}"),
                }
            }
            Capability::Keyboard if self.keyboard.is_none() => {
                // get_keyboard_with_repeat installs a calloop timer that
                // fires our callback at the compositor's reported rate.
                // sctk uses `press_key` for the *initial* press; the timer
                // callback handles every subsequent repeat. Both route the
                // same PickerInput::KeyPressed, so arrow nudges keep firing
                // as long as the key is held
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
                // same seat gets the virtual pointer used for arrow-key
                // nudges. If the compositor doesn't expose
                // wlr-virtual-pointer-v1 (KDE/GNOME), we silently skip --
                // the picker still works; the OS cursor just won't
                // follow arrow keys
                if self.virtual_pointer.is_none()
                    && let Some(mgr) = &self.virtual_pointer_mgr
                {
                    self.virtual_pointer = Some(mgr.create_virtual_pointer(Some(&seat), qh, ()));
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
    fn leave(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlKeyboard,
        _: &WlSurface,
        _: u32,
    ) {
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
    // sctk 0.20 split repeat_key out of press_key. We treat them identically
    // (every repeat fires our regular key handler) so arrow-key nudging keeps
    // firing at the compositor's repeat rate while held
    fn repeat_key(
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
        _: smithay_client_toolkit::seat::keyboard::RawModifiers,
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
                    // per wayland spec the cursor must be (re)set on every
                    // enter event - the compositor resets it back to the
                    // default whenever the pointer crosses surfaces
                    if let Some(p) = self.pointer.as_ref()
                        && let Err(e) = p.set_cursor(conn, CursorIcon::Crosshair)
                    {
                        tracing::warn!("set_cursor(crosshair) failed: {e}");
                    }
                    send_pointer_moved(self, idx, ev.position.0, ev.position.1);
                }
                PointerEventKind::Leave { .. } if self.pointer_focus == win_idx => {
                    self.pointer_focus = None;
                }
                PointerEventKind::Motion { .. } => {
                    if let Some(idx) = self.pointer_focus {
                        send_pointer_moved(self, idx, ev.position.0, ev.position.1);
                    }
                }
                PointerEventKind::Press { button, .. }
                    if button == BTN_LEFT && self.pointer_focus.is_some() =>
                {
                    route_input(
                        self,
                        PickerInput::PointerButton {
                            button: PickerButton::Left,
                            pressed: true,
                        },
                    );
                }
                PointerEventKind::Release { button, .. }
                    if button == BTN_LEFT && self.pointer_focus.is_some() =>
                {
                    route_input(
                        self,
                        PickerInput::PointerButton {
                            button: PickerButton::Left,
                            pressed: false,
                        },
                    );
                }
                PointerEventKind::Axis { vertical, .. } => {
                    if self.pointer_focus.is_none() {
                        continue;
                    }
                    // prefer high-res `value120` (120 units per logical
                    // notch); fall back to the deprecated `discrete`
                    // count, then to absolute (continuous) scroll where
                    // we only care about direction. Wayland's positive
                    // = scroll-down, so negate to get "up = +1" which
                    // we map downstream to "zoom in / fewer pixels"
                    let steps = if vertical.value120 != 0 {
                        -vertical.value120 / 120
                    } else if vertical.discrete != 0 {
                        -vertical.discrete
                    } else if vertical.absolute != 0.0 {
                        if vertical.absolute < 0.0 { 1 } else { -1 }
                    } else {
                        0
                    };
                    if steps != 0 {
                        route_input(self, PickerInput::PointerScroll { delta_steps: steps });
                    }
                }
                _ => {}
            }
        }
    }
}

/// Surface-local logical coords -> VD coords (compositor logical pixels,
/// virtual-desktop origin) by adding the output's logical_origin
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
        // sctk already ack_configure'd before calling us
        let layer_id = layer.wl_surface().id();
        let Some(idx) = self
            .windows
            .iter()
            .position(|w| w.layer.wl_surface().id() == layer_id)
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

// wp_fractional_scale_v1 -> PreferredScale (sctk doesn't ship a handler).
// The proxy's user-data is the window index, so the dispatch can resolve
// without an ObjectId lookup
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

// factory globals never emit events
delegate_noop!(AppState: WpViewporter);
delegate_noop!(AppState: WpViewport);
delegate_noop!(AppState: WpFractionalScaleManagerV1);
// virtual-pointer protocol: server emits no events at the manager OR
// the per-pointer object
delegate_noop!(AppState: ZwlrVirtualPointerManagerV1);
delegate_noop!(AppState: ZwlrVirtualPointerV1);

/// backend impl of [`OsCursorWarp`] that drives the OS pointer via
/// wlr-virtual-pointer-v1's `motion` request. f64 deltas land as
/// wl_fixed_t on the wire (24.8 fixed-point, ~1/256 logical pixel
/// resolution), so sub-pixel-precise arrow nudges on HiDPI hit exact
/// pixel positions -- the compositor's Motion echo then matches
/// `cursor_vd` and no echo suppression is needed
struct WaylandWarp {
    vp: ZwlrVirtualPointerV1,
}

impl OsCursorWarp for WaylandWarp {
    fn warp_relative(&self, dx_logical: f64, dy_logical: f64) {
        // time is monotonic-ms per protocol; we don't have a real clock
        // here and the compositor doesn't require it for motion, so 0
        // is fine. (sway/Hyprland ignore the field for relative motion.)
        self.vp.motion(0, dx_logical, dy_logical);
        self.vp.frame();
    }
}
