//! Wayland picker backend. `wlr-layer-shell` on OVERLAY so tiling
//! compositors leave us out of their layout. built on sctk; we hand-bind
//! `wp_fractional_scale_v1` + `wp_viewporter`, which sctk doesn't ship.
//! each `run` opens its own `wl_display` connection (not the daemon's
//! capture connection) for clean teardown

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
    Connection, Dispatch, Proxy, QueueHandle, WEnum, delegate_noop,
    globals::registry_queue_init,
    protocol::{
        wl_keyboard::WlKeyboard, wl_output::WlOutput, wl_pointer::WlPointer, wl_seat::WlSeat,
        wl_shm, wl_surface::WlSurface,
    },
};
use wayland_protocols::wp::fractional_scale::v1::client::{
    wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1,
    wp_fractional_scale_v1::{self, WpFractionalScaleV1},
};
use wayland_protocols::wp::viewporter::client::{
    wp_viewport::WpViewport, wp_viewporter::WpViewporter,
};
use wayland_protocols_wlr::screencopy::v1::client::{
    zwlr_screencopy_frame_v1::{self, ZwlrScreencopyFrameV1},
    zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1,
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

/// fractional is preferred; `Integer` falls back when
/// wp_viewporter/wp_fractional_scale aren't bound
enum Scaling {
    Fractional {
        viewport: WpViewport,
        _fractional: WpFractionalScaleV1,
        /// `scale * 120` (the protocol's fixed-denominator encoding).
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
    /// last-applied `(logical_w, logical_h, scale_120_or_0)`, used to skip
    /// no-op Configure / PreferredScale repeats from Hyprland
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
    /// wlr-virtual-pointer-v1 for arrow-key nudges that warp the OS cursor
    /// with sub-pixel precision (the protocol's `motion` takes wl_fixed
    /// deltas). the manager is bound at startup; the per-seat pointer is
    /// created when the keyboard capability fires (first seat wins)
    virtual_pointer_mgr: Option<ZwlrVirtualPointerManagerV1>,
    virtual_pointer: Option<ZwlrVirtualPointerV1>,
    /// wlr-screencopy for the live magnifier's region reads; `None`
    /// (protocol absent) means the live picker has no magnifier
    screencopy_mgr: Option<ZwlrScreencopyManagerV1>,
    /// shm pool for screencopy region buffers, created on first use
    mag_pool: Option<smithay_client_toolkit::shm::slot::SlotPool>,
    /// the in-flight magnifier capture; one at a time, the next is
    /// requested after Ready/Failed
    mag_capture: Option<MagCapture>,
    /// completion time of the last capture, an anti-spin backstop under
    /// pointer-event storms (pacing comes from frame callbacks)
    mag_last: Option<std::time::Instant>,
    /// a frame callback is armed to trigger the next capture; the
    /// compositor fires it on its next paint, which is exactly when the
    /// magnified pixels could have changed
    mag_frame_armed: bool,
    /// last uploaded region (window, origin, bytes): an unchanged
    /// capture skips the upload and redraw, so a static screen doesn't
    /// feed a redraw-paint-capture loop
    mag_prev: Option<(usize, (u32, u32), Vec<u8>)>,

    loop_signal: LoopSignal,
    /// required by `get_keyboard_with_repeat` (installs a calloop repeat
    /// timer)
    loop_handle: LoopHandle<'static, Self>,
    /// stashed so post-dispatch code (`pump_dirty`) can register
    /// `wl_surface.frame` callbacks without re-deriving the handle
    qh: QueueHandle<Self>,

    pointer: Option<ThemedPointer>,
    keyboard: Option<WlKeyboard>,
    /// window the pointer is over, from enter/leave events
    pointer_focus: Option<usize>,
    modifiers: Modifiers,

    windows: Vec<Window>,
    surface_to_window: HashMap<ObjectId, usize>,

    picker: Option<PickerState>,
    /// what the event loop returns; LoopSignal::stop fires on the
    /// None->Some transition
    outcome: Option<PickerOutcome>,
}

pub(crate) fn run(
    captures: Vec<OutputCapture>,
    warmed: &Prewarmed,
    tooltip_space: crate::cli::CoordinateSpace,
    initial_mode: PickerMode,
    capturer_toplevels: Vec<ToplevelInfo>,
    freeze: bool,
) -> Result<Option<crate::picker::Picked>> {
    // enumerate toplevels on a worker thread so it overlaps the picker's
    // wayland connect / globals bind / configure roundtrips. joined just
    // before create_picker_state consumes it. the capturer-side snapshot
    // moves into the closure so window-mode rects come back with their
    // identifiers bound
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
    let screencopy_mgr: Option<ZwlrScreencopyManagerV1> = globals.bind(&qh, 1..=3, ()).ok();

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
        screencopy_mgr,
        mag_pool: None,
        mag_capture: None,
        mag_last: None,
        mag_frame_armed: false,
        mag_prev: None,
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
    // live-magnifier liveness floor: frame callbacks give paint-speed
    // updates when the compositor fires them for our surface, but that
    // policy is the compositor's (small damage elsewhere on the output
    // may not wake us). the timer guarantees the magnifier tracks
    // changing content regardless; unchanged captures are skipped by a
    // byte compare, so idle polls cost one tiny region copy
    if state.screencopy_mgr.is_some() && !freeze {
        state
            .loop_handle
            .insert_source(
                smithay_client_toolkit::reexports::calloop::timer::Timer::from_duration(
                    std::time::Duration::from_millis(150),
                ),
                |_, (), state: &mut AppState| {
                    request_mag_capture(state);
                    smithay_client_toolkit::reexports::calloop::timer::TimeoutAction::ToDuration(
                        std::time::Duration::from_millis(150),
                    )
                },
            )
            .map_err(|e| anyhow!("inserting magnifier timer into calloop: {e}"))?;
    }

    // roundtrip until OutputState has outputs and SeatState has fired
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
            let scale = {
                let phys = capture.physical_size.0 as f64;
                let log = capture.logical_size.0.max(1) as f64;
                (phys / log).ceil().max(1.0) as u32
            };
            layer.wl_surface().set_buffer_scale(scale as i32);
            Scaling::Integer { scale }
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

    // wait for the initial Configure on every layer surface so we know its
    // logical size (physical derives from that + scale). don't wait for
    // preferred_scale: Hyprland sometimes emits it only after the first
    // buffer commit, so blocking on it would deadlock
    drain_until(&mut event_loop, &mut state, |s| {
        !s.windows.iter().all(|w| w.configured) && s.outcome.is_none()
    })?;
    if let Some(o) = state.outcome.take() {
        // early-setup bail before any window configured: Cancelled or
        // Error, never Selected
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

    // join the toplevel enumeration started at run() entry. missing/failed
    // -> empty list -> window-mode falls back to per-monitor
    let toplevels = toplevels_handle.join().unwrap_or_default();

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
    if let Some(vp) = state.virtual_pointer.clone() {
        picker.cursor_warp = Some(Box::new(WaylandWarp { vp }));
    }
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
        .context("calloop run")?;

    let outcome = state.outcome.take().unwrap_or(PickerOutcome::Cancelled);
    finish(state, &conn, outcome)
}

/// pump dispatches until `cond` flips false (initial-setup roundtrip)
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
    // wgpu surfaces that ref wl_surfaces, so the picker must drop before
    // the wayland state. None when the early-setup bail returned before
    // the picker was built
    let stitch = state
        .picker
        .take()
        .map(super::render::PickerState::into_stitch_assets);
    drop(state);
    // force-flush queued destroy requests; otherwise they sit in the send
    // buffer and Hyprland leaves the overlay on-screen until the socket
    // close races through. on Selected this dismisses the overlay before
    // the caller's gpu_stitch / capture_toplevel runs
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

/// one in-flight live-magnifier region capture: requested around the
/// cursor, uploaded into the placement's texture at its own physical
/// coordinates when Ready so the magnifier's absolute-texel sampling
/// works unchanged
struct MagCapture {
    frame: ZwlrScreencopyFrameV1,
    window_idx: usize,
    /// physical texel origin the captured region uploads to
    phys_origin: (u32, u32),
    /// shm params from the Buffer event; the buffer itself is created
    /// on BufferDone (or immediately pre-v3)
    shm_params: Option<(u32, u32, u32, wl_shm::Format)>,
    buffer: Option<smithay_client_toolkit::shm::slot::Buffer>,
    y_invert: bool,
}

/// request the next magnifier region capture when the machinery is idle
/// and the magnifier is showing. called after every dispatch batch; the
/// Ready/Failed handlers clear the in-flight slot so the loop
/// self-paces at roughly the compositor's rate
fn request_mag_capture(state: &mut AppState) {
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
    // ~one capture per paint; sleeping between them is the event loop's
    // job, this just refuses to spin faster than the display
    if state
        .mag_last
        .is_some_and(|t| t.elapsed() < std::time::Duration::from_millis(15))
    {
        return;
    }
    let Some(idx) = picker.placements.iter().position(|p| {
        let (lx, ly, lw, lh) = p.logical_rect();
        cv.0 >= lx && cv.0 < lx + lw && cv.1 >= ly && cv.1 < ly + lh
    }) else {
        return;
    };
    if !picker.live_textures.get(idx).is_some_and(Option::is_some) {
        return;
    }
    let placement = &picker.placements[idx];
    let (lx, ly, lw, lh) = placement.logical_rect();
    let (rx, ry) = placement.physical_per_logical();
    // region: the source square plus the hole pad, in output-local
    // logical coords snapped outward to integers. fractional scale can
    // shift the upload by under a pixel relative to the true grid; the
    // magnifier is a framing aid and the tooltip's readout stays exact
    let half_l =
        f64::from(picker.magnifier_viewport_pixels / 2 + super::render::MAGNIFIER_REGION_PAD)
            / rx.min(ry);
    let x0 = (cv.0 - lx - half_l).floor().max(0.0);
    let y0 = (cv.1 - ly - half_l).floor().max(0.0);
    let x1 = (cv.0 - lx + half_l).ceil().min(lw);
    let y1 = (cv.1 - ly + half_l).ceil().min(lh);
    if x1 <= x0 || y1 <= y0 {
        return;
    }
    let Some(wl_output) = state.output.outputs().find(|o| {
        state.output.info(o).and_then(|i| i.name).as_deref() == placement.name.as_deref()
    }) else {
        return;
    };
    // cursor excluded: its sprite would sit exactly on the pixels being
    // magnified
    let frame = mgr.capture_output_region(
        0,
        &wl_output,
        x0 as i32,
        y0 as i32,
        (x1 - x0) as i32,
        (y1 - y0) as i32,
        &state.qh,
        (),
    );
    state.mag_capture = Some(MagCapture {
        frame,
        window_idx: idx,
        phys_origin: ((x0 * rx).round() as u32, (y0 * ry).round() as u32),
        shm_params: None,
        buffer: None,
        y_invert: false,
    });
}

/// Ready: reorder the shm bytes to rgba and write them into the
/// placement texture at the region's own physical origin
fn finish_mag_capture(state: &mut AppState) {
    let Some(cap) = state.mag_capture.take() else {
        return;
    };
    state.mag_last = Some(std::time::Instant::now());
    cap.frame.destroy();
    // the next capture is paced by the compositor's next paint: that is
    // the only moment the pixels under the cursor can have changed. a
    // still screen arms once and sleeps until something moves
    arm_mag_frame(state, cap.window_idx);
    let (Some((w, h, stride, _format)), Some(buffer), Some(pool), Some(picker)) = (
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
    // xrgb8888/argb8888 little-endian bytes are [b, g, r, a]
    let mut rgba = vec![0u8; (w * h * 4) as usize];
    for row in 0..h {
        let src_row = if cap.y_invert { h - 1 - row } else { row };
        let src = &canvas[(src_row * stride) as usize..][..(w * 4) as usize];
        let dst = &mut rgba[(row * w * 4) as usize..][..(w * 4) as usize];
        for (s, d) in src.as_chunks::<4>().0.iter().zip(dst.as_chunks_mut::<4>().0) {
            d[0] = s[2];
            d[1] = s[1];
            d[2] = s[0];
            d[3] = 255;
        }
    }
    // unchanged pixels: skip the upload and the redraw it would force,
    // so our own commit doesn't turn a static screen into a
    // paint-capture-paint loop
    let key = (cap.window_idx, cap.phys_origin);
    if state
        .mag_prev
        .as_ref()
        .is_some_and(|(i, o, prev)| (*i, *o) == key && *prev == rgba)
    {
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
    if !picker.dirty.contains(&cap.window_idx) {
        picker.dirty.push(cap.window_idx);
    }
    state.mag_prev = Some((key.0, key.1, rgba));
}

/// arm one frame callback (with the empty commit that latches it) so
/// the compositor's next paint triggers the next magnifier capture
fn arm_mag_frame(state: &mut AppState, window_idx: usize) {
    if state.mag_frame_armed || state.outcome.is_some() {
        return;
    }
    let Some(window) = state.windows.get(window_idx) else {
        return;
    };
    let surface = window.layer.wl_surface().clone();
    surface.frame(&state.qh, surface.clone());
    surface.commit();
    state.mag_frame_armed = true;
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
                format: WEnum::Value(format),
                width,
                height,
                stride,
            } if matches!(format, wl_shm::Format::Xrgb8888 | wl_shm::Format::Argb8888) => {
                let cap = state.mag_capture.as_mut().expect("checked above");
                cap.shm_params = Some((width, height, stride, format));
                // pre-v3 there is no BufferDone; copy straight away
                if frame.version() < 3 {
                    copy_mag_buffer(state);
                }
            }
            zwlr_screencopy_frame_v1::Event::BufferDone => copy_mag_buffer(state),
            zwlr_screencopy_frame_v1::Event::Flags { flags } => {
                let cap = state.mag_capture.as_mut().expect("checked above");
                cap.y_invert = flags
                    .into_result()
                    .is_ok_and(|f| f.contains(zwlr_screencopy_frame_v1::Flags::YInvert));
            }
            zwlr_screencopy_frame_v1::Event::Ready { .. } => finish_mag_capture(state),
            zwlr_screencopy_frame_v1::Event::Failed => {
                if let Some(cap) = state.mag_capture.take() {
                    cap.frame.destroy();
                    // transient (output redrawing during a mode change);
                    // retry on the next paint
                    arm_mag_frame(state, cap.window_idx);
                }
                state.mag_last = Some(std::time::Instant::now());
            }
            _ => {}
        }
    }
}

/// create the shm buffer for the advertised params and start the copy
fn copy_mag_buffer(state: &mut AppState) {
    let Some(cap) = state.mag_capture.as_mut() else {
        return;
    };
    let Some((w, h, stride, format)) = cap.shm_params else {
        // the compositor offered no shm format we accept
        cap.frame.destroy();
        state.mag_capture = None;
        return;
    };
    if state.mag_pool.is_none() {
        state.mag_pool = smithay_client_toolkit::shm::slot::SlotPool::new(
            (stride * h).max(4096) as usize,
            &state.shm,
        )
        .ok();
    }
    let Some(pool) = state.mag_pool.as_mut() else {
        return;
    };
    match pool.create_buffer(w as i32, h as i32, stride as i32, format) {
        Ok((buffer, _canvas)) => {
            cap.frame.copy(buffer.wl_buffer());
            cap.buffer = Some(buffer);
        }
        Err(e) => {
            tracing::warn!("magnifier shm buffer: {e}");
            cap.frame.destroy();
            state.mag_capture = None;
        }
    }
}

fn pump_dirty(state: &mut AppState) {
    let Some(picker) = state.picker.as_mut() else {
        return;
    };
    // while a tween is in flight, attach a wl_surface.frame callback to
    // the next commit so the compositor wakes us for the next animation
    // step, vsync-aligned to the monitor's refresh rate. one callback
    // total: it just needs some surface about to commit a buffer
    let want_frame_callback = picker.tween_active();
    let dirty = std::mem::take(&mut picker.dirty);
    let mut frame_callback_registered = false;
    for idx in dirty {
        if want_frame_callback && !frame_callback_registered {
            let surface = state.windows[idx].layer.wl_surface().clone();
            // user_data = surface clone so CompositorHandler::frame knows
            // which window. render_window's present() commits this surface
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
/// PreferredScale event. no-op when nothing changed
fn apply_scaling_change(state: &mut AppState, idx: usize) {
    // PreferredScale can arrive before the first Configure (Hyprland
    // does). logical_w/h are still 0 then and wp_viewport.set_destination
    // (0, 0) is a fatal protocol error; the scale is already stored, so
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

/// map an xkb keysym to our picker key set. `None` for keys we ignore, so
/// the repeat machinery doesn't arm a timer for them
const fn map_keysym(sym: Keysym) -> Option<PickerKey> {
    match sym {
        Keysym::Escape => Some(PickerKey::Escape),
        Keysym::space => Some(PickerKey::Space),
        Keysym::Up => Some(PickerKey::ArrowUp),
        Keysym::Down => Some(PickerKey::ArrowDown),
        Keysym::Left => Some(PickerKey::ArrowLeft),
        Keysym::Right => Some(PickerKey::ArrowRight),
        Keysym::Tab => Some(PickerKey::Tab),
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
        // the wl_surface.frame callback registered in pump_dirty resolved:
        // the compositor is ready for the next animation frame. tick the
        // tween (writes uniforms + marks dirty); pump_dirty renders and
        // requests the next callback while tween_active holds
        self.mag_frame_armed = false;
        if let Some(picker) = self.picker.as_mut() {
            super::app::tick_tween(picker);
        }
        // the compositor painted: the magnified pixels may have changed
        request_mag_capture(self);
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
                // themed pointer so we can set the crosshair cursor.
                // `wp_cursor_shape_v1` is the fast path (send an enum); the
                // legacy fallback loads a cursor image from `XCURSOR_THEME`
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
                // get_keyboard_with_repeat installs a calloop timer firing
                // at the compositor's repeat rate. press_key handles the
                // initial press, the timer the repeats; both route the same
                // PickerInput::KeyPressed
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
                // same seat gets the virtual pointer for arrow-key nudges.
                // without wlr-virtual-pointer-v1 (KDE/GNOME) we skip it; the
                // picker still works, the OS cursor just doesn't follow
                // arrow keys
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
    // sctk split repeat_key out of press_key; we treat them identically so
    // arrow-key nudging keeps firing at the repeat rate while held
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
                    // the compositor resets the cursor to default on every
                    // surface crossing, so re-set it on each enter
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
                    // prefer high-res `value120` (120 units per notch),
                    // else the deprecated `discrete` count, else absolute
                    // scroll for direction only. wayland's positive is
                    // scroll-down, so negate to get up = +1 (zoom in)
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

/// surface-local logical coords -> VD coords by adding the output's
/// logical_origin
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
        // sctk ack_configure'd before calling us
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

// wp_fractional_scale_v1 -> PreferredScale (sctk ships no handler). the
// proxy's user-data is the window index, so dispatch resolves without an
// ObjectId lookup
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
// virtual-pointer protocol: no events at the manager or per-pointer object
delegate_noop!(AppState: ZwlrVirtualPointerManagerV1);
delegate_noop!(AppState: ZwlrVirtualPointerV1);

/// [`OsCursorWarp`] impl driving the OS pointer via
/// wlr-virtual-pointer-v1's `motion`. f64 deltas land as wl_fixed_t
/// (24.8) on the wire, so sub-pixel arrow nudges on HiDPI hit exact pixel
/// positions and the compositor's Motion echo matches `cursor_vd`
struct WaylandWarp {
    vp: ZwlrVirtualPointerV1,
}

impl OsCursorWarp for WaylandWarp {
    fn warp_relative(&self, dx_logical: f64, dy_logical: f64) {
        // the time field is monotonic-ms per protocol, but sway/Hyprland
        // ignore it for relative motion, so 0 is fine
        self.vp.motion(0, dx_logical, dy_logical);
        self.vp.frame();
    }
}
