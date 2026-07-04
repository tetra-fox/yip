//! recording chrome: a border ring just outside the recorded region
//! plus a small control panel (countdown / elapsed readout, stop and
//! abort buttons), all drawn into one output-covering layer surface.
//! runs on its own thread with its own wayland connection so the
//! capture loop never blocks on ui events; the two sides talk through
//! [`UiControl`] atomics.
//!
//! one full-output surface instead of per-element surfaces, on
//! purpose: anchoring to all four edges means the surface's physical
//! origin is exactly the output's, so nothing depends on how the
//! compositor rounds a logical position at fractional scale. with
//! wp_viewport the buffer is allocated at the output's exact physical
//! resolution, buffer pixels map 1:1 to hardware pixels, and the ring
//! can sit truly adjacent to the crop with no bleed and no gap. it
//! also sidesteps a hyprland bug where a 1-logical-px surface at a
//! fractional physical offset is culled outright. everything in this
//! module is physical pixels; logical only appears at the viewport
//! destination and the input region, which the protocol requires.
//!
//! full-monitor recordings have no outside space for a ring, so they
//! get a transient centered countdown overlay instead, torn down when
//! the phase flips to recording, before the encoder ingests a frame.
//!
//! chrome failure is never fatal: a compositor without layer-shell
//! records fine, it just gets no on-screen controls (ctrl-c stops)

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, anyhow};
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
    Connection, QueueHandle, delegate_noop,
    globals::registry_queue_init,
    protocol::{
        wl_keyboard::WlKeyboard, wl_output::WlOutput, wl_pointer::WlPointer, wl_seat::WlSeat,
        wl_shm, wl_surface::WlSurface,
    },
};
use wayland_protocols::wp::viewporter::client::{
    wp_viewport::WpViewport, wp_viewporter::WpViewporter,
};

use super::frames::Crop;
use super::session::{PHASE_COUNTDOWN, PHASE_DONE, PHASE_RECORDING, UiControl};
use crate::NAME;

pub enum UiMode {
    /// ring + control panel around a physical crop of the output
    Region { crop: Crop },
    /// control panel near a window, no ring (the window moves; a ring
    /// can't honestly follow between our 10hz polls). with a hyprland
    /// address the panel follows the window's geometry; without one
    /// (other compositors expose no toplevel geometry) it stays where
    /// the window was picked
    Window {
        /// local to the primary output at pick time
        rect: Rect,
        /// the picked window's handles, for the compositor's geometry
        /// lookup while following
        handles: crate::capture::WindowHandles,
    },
    /// transient centered countdown, no chrome while recording
    Fullscreen,
}

/// one monitor as the chrome sees it: enough to home a surface there
/// and convert the followed window's global logical coords to local
/// physical
pub struct UiOutput {
    pub name: String,
    pub physical: (u32, u32),
    pub logical_x: i32,
    pub logical_y: i32,
    pub logical_w: u32,
    pub logical_h: u32,
}

pub struct UiSpec {
    /// every monitor; the window-follow panel re-homes its surface when
    /// the window's center crosses to another one
    pub outputs: Vec<UiOutput>,
    /// index into `outputs`: where the chrome starts (the recorded
    /// output, or the picked window's output)
    pub primary: usize,
    pub mode: UiMode,
    pub countdown: u32,
}

pub struct UiHandle {
    pub control: Arc<UiControl>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl UiHandle {
    /// signal the thread to tear down and wait for it. also runs on
    /// drop; this exists for eager teardown at a known point
    pub fn shutdown(mut self) {
        self.finish();
    }

    fn finish(&mut self) {
        self.control.phase.store(PHASE_DONE, Ordering::Release);
        if let Some(t) = self.thread.take() {
            // a stuck ui thread shouldn't wedge finalization; it polls at
            // 10hz so a healthy one exits within ~100ms
            let _ = t.join();
        }
    }
}

impl Drop for UiHandle {
    fn drop(&mut self) {
        self.finish();
    }
}

pub fn spawn(spec: UiSpec) -> UiHandle {
    let control = Arc::new(UiControl::new());
    let thread_control = control.clone();
    let thread = std::thread::Builder::new()
        .name("rec-ui".into())
        .spawn(move || {
            if let Err(e) = ui_thread(spec, thread_control) {
                tracing::warn!("recording ui unavailable: {e:#}");
            }
        })
        .ok();
    UiHandle { control, thread }
}

// ui element sizes in logical units so apparent size holds across
// display densities; scaled to physical once at geometry build
const PANEL_W: u32 = 148;
const PANEL_H: u32 = 32;
/// gap between the ring and the panel
const PANEL_GAP: u32 = 6;
const TEXT_AREA_W: u32 = 88;
const STOP_RECT: (u32, u32, u32, u32) = (88, 4, 26, 24);
const ABORT_RECT: (u32, u32, u32, u32) = (118, 4, 26, 24);
const OVERLAY_W: u32 = 260;
const OVERLAY_H: u32 = 104;

const COLOR_WHITE: u32 = 0xFFFF_FFFF;
const COLOR_LIGHT_BLUE: u32 = 0xFF7A_B8F5;
const COLOR_GREEN: u32 = 0xFF34_C759;
const COLOR_PANEL_BG: u32 = 0xFF1C_1C1E;
const COLOR_PANEL_OUTLINE: u32 = 0xFF3F_3F44;
const COLOR_HOVER: u32 = 0xFF34_3438;
const COLOR_TEXT: u32 = 0xFFF2_F2F2;
const COLOR_GRAY: u32 = 0xFF6A_6A6A;
const COLOR_RED: u32 = 0xFFE0_5050;

/// a rectangle in physical pixels, possibly poking past the output
/// (drawing clips; windows can hang off any screen edge, so the origin
/// must stay signed)
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
}

impl Rect {
    const fn contains(&self, px: f64, py: f64) -> bool {
        px >= self.x as f64
            && px < (self.x + self.w as i32) as f64
            && py >= self.y as f64
            && py < (self.y + self.h as i32) as f64
    }
}

/// chrome geometry, all physical pixels, computed once after the
/// surface's first configure reports the logical size (needed for the
/// physical-per-logical ratio that sizes ui elements)
struct Geom {
    /// physical px per logical px, for element sizing and pointer
    /// coordinate conversion
    scale: f64,
    /// buffer px per physical px: 1.0 on the viewport path, larger on
    /// the integer-scale fallback
    ratio: f64,
    ring: Vec<Rect>,
    panel: Option<Rect>,
    stop: Rect,
    abort: Rect,
    overlay: Rect,
}

fn build_geom(spec: &UiSpec, out_idx: usize, logical: (u32, u32), exact: bool) -> Geom {
    let physical = spec.outputs[out_idx].physical;
    let (out_w, out_h) = (physical.0 as i32, physical.1 as i32);
    let scale = f64::from(physical.0) / f64::from(logical.0.max(1));
    let ratio = if exact {
        1.0
    } else {
        (f64::from(logical.0.max(1)) * scale.ceil()) / f64::from(physical.0)
    };
    let u = |v: u32| ((f64::from(v) * scale).round() as u32).max(1);
    let border = u(1);
    // air between crop and ring. zero on the viewport path (buffer
    // pixels are hardware pixels, nothing can bleed); one border width
    // on the fallback, where the compositor's downsampling can smear a
    // fraction of the line into the neighboring physical pixel
    let gap = if exact { 0 } else { border };

    let to_rect = |c: &Crop| Rect {
        x: c.x as i32,
        y: c.y as i32,
        w: c.w,
        h: c.h,
    };
    let target = match &spec.mode {
        UiMode::Region { crop } => Some(to_rect(crop)),
        UiMode::Window { rect, .. } => Some(*rect),
        UiMode::Fullscreen => None,
    };
    let (ring, panel) = if let Some(target) = target {
        let allow_overlap = matches!(spec.mode, UiMode::Window { .. });
        (
            ring_rects(&target, border, gap),
            place_panel(&target, scale, out_w, out_h, allow_overlap),
        )
    } else {
        (Vec::new(), None)
    };
    let (stop, abort) = button_rects(panel.as_ref(), scale);
    let overlay = Rect {
        x: (out_w - u(OVERLAY_W) as i32) / 2,
        y: (out_h - u(OVERLAY_H) as i32) / 2,
        w: u(OVERLAY_W),
        h: u(OVERLAY_H),
    };
    Geom {
        scale,
        ratio,
        ring,
        panel,
        stop,
        abort,
        overlay,
    }
}

/// create the chrome surface on `state.current_output`, tearing down
/// any previous one (window-follow re-homing across monitors). the new
/// surface has no geometry until its configure arrives
fn rehome_surface(state: &mut UiState, qh: &QueueHandle<UiState>) -> Result<()> {
    if let Some(old) = state.layer.take() {
        drop(old);
    }
    state.viewport = None;
    state.geom = None;
    state.buffer = None;
    state.drawn = (u8::MAX, u32::MAX);
    state.clear_rects.clear();
    state.frame_requested = false;

    let name = &state.spec.outputs[state.current_output].name;
    let wl_output = state
        .output
        .outputs()
        .find(|o| state.output.info(o).and_then(|i| i.name).as_deref() == Some(name.as_str()))
        .with_context(|| format!("no wl_output named {name:?}"))?;

    let is_region = matches!(
        state.spec.mode,
        UiMode::Region { .. } | UiMode::Window { .. }
    );
    let surface = state.compositor.create_surface(qh);
    let layer = state.layer_shell.create_layer_surface(
        qh,
        surface,
        Layer::Overlay,
        Some(NAME),
        Some(&wl_output),
    );
    layer.set_anchor(Anchor::TOP | Anchor::BOTTOM | Anchor::LEFT | Anchor::RIGHT);
    layer.set_exclusive_zone(-1);
    layer.set_keyboard_interactivity(if is_region {
        // on-demand: esc works after the user clicks the panel; an
        // exclusive grab would steal the whole keyboard mid-recording
        KeyboardInteractivity::OnDemand
    } else {
        KeyboardInteractivity::None
    });
    // input region set to the panel's rect after geometry lands; empty
    // until then so nothing is intercepted
    let empty = Region::new(&state.compositor)?;
    layer.wl_surface().set_input_region(Some(empty.wl_region()));
    if let Some(vp) = &state.viewporter {
        // exact-physical path: buffer at the output's native resolution,
        // viewport maps it onto the surface's logical size
        state.viewport = Some(vp.get_viewport(layer.wl_surface(), qh, ()));
        layer.wl_surface().set_buffer_scale(1);
    }
    layer.commit();
    state.layer = Some(layer);
    Ok(())
}

/// the four ring strips around a target rect: horizontals span the
/// corners, verticals fill between them. shared by geometry build and
/// the window tracker
fn ring_rects(target: &Rect, border: u32, gap: u32) -> Vec<Rect> {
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

/// clicks outside the panel fall through to the desktop; the panel
/// itself takes pointer input (and keyboard focus when clicked).
/// re-run whenever the panel moves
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

/// panel position for a target rect: below it right-aligned, else
/// above. when overlap is allowed (window recording: the capture is
/// the window's own buffer, so chrome can't land in it) the panel
/// clamps inside the target's bottom-right instead of vanishing,
/// tooltip-style; region recording keeps outside-only, because there
/// the capture is the screen and an overlapping panel would be in the
/// frames. either way the panel stays within the output
fn place_panel(
    target: &Rect,
    scale: f64,
    out_w: i32,
    out_h: i32,
    allow_overlap: bool,
) -> Option<Rect> {
    let u = |v: u32| ((f64::from(v) * scale).round() as u32).max(1);
    let (cx, cy) = (target.x, target.y);
    let off = (u(1) + u(1)) as i32;
    let (pw, ph) = (u(PANEL_W), u(PANEL_H));
    let gap = u(PANEL_GAP) as i32;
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

fn button_rects(panel: Option<&Rect>, scale: f64) -> (Rect, Rect) {
    let u = |v: u32| ((f64::from(v) * scale).round() as u32).max(1);
    let button = |r: (u32, u32, u32, u32), p: &Rect| Rect {
        x: p.x + u(r.0) as i32,
        y: p.y + u(r.1) as i32,
        w: u(r.2),
        h: u(r.3),
    };
    let zero = Rect {
        x: 0,
        y: 0,
        w: 0,
        h: 0,
    };
    (
        panel.map_or(zero, |p| button(STOP_RECT, p)),
        panel.map_or(zero, |p| button(ABORT_RECT, p)),
    )
}

/// follow the recorded window: poll its geometry (hyprland ipc; the
/// only compositor that exposes it) and glide the panel along. a
/// failed poll keeps the last known spot, so a closed window or a
/// non-hyprland compositor degrades to the stationary panel
fn track_window(state: &mut UiState, qh: &QueueHandle<UiState>) {
    let UiMode::Window { handles, .. } = &state.spec.mode else {
        return;
    };
    let Some(desk) = &state.desk else {
        return;
    };
    // rate-limit the ipc query; the frame callback can fire at 60hz+
    // but a geometry poll costs the compositor real work per call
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
    // errors mean the window closed or the compositor can't say; both
    // leave the panel where it was
    let Ok((wx, wy, ww, wh)) = desk.window_rect(handles) else {
        return;
    };
    // the surface re-homes when the window's center crosses monitors:
    // a layer surface binds to one output at creation, so following
    // across is destroy-and-recreate (a one-frame blink, only during a
    // crossing)
    let (cx, cy) = (wx + ww / 2.0, wy + wh / 2.0);
    let target = state.spec.outputs.iter().position(|o| {
        cx >= f64::from(o.logical_x)
            && cx < f64::from(o.logical_x + o.logical_w as i32)
            && cy >= f64::from(o.logical_y)
            && cy < f64::from(o.logical_y + o.logical_h as i32)
    });
    if let Some(target) = target
        && target != state.current_output
    {
        state.current_output = target;
        if let Err(e) = rehome_surface(state, qh) {
            tracing::warn!("moving chrome to another output: {e:#}");
        }
        // geometry rebuilds on the new surface's configure; placement
        // happens on the next track tick
        return;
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
    let out_w = out.physical.0 as i32;
    let out_h = out.physical.1 as i32;
    // window mode by definition here; overlap is safe
    let new_panel = place_panel(&rect, s, out_w, out_h, true);
    let u = |v: u32| ((f64::from(v) * s).round() as u32).max(1);
    let new_ring = ring_rects(&rect, u(1), u(1));
    if new_panel == geom.panel && new_ring == geom.ring {
        return;
    }
    // blank everything at its old spot on the next draw and repaint at
    // the new one; the input region moves with the panel
    state.clear_rects.extend(geom.ring.iter().copied());
    state.clear_rects.extend(geom.panel);
    let (stop, abort) = button_rects(new_panel.as_ref(), s);
    geom.ring = new_ring;
    geom.panel = new_panel;
    geom.stop = stop;
    geom.abort = abort;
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
    countdown_started: Instant,
    recording_started: Option<Instant>,

    layer: Option<LayerSurface>,
    viewport: Option<WpViewport>,
    /// logical size from the first configure; geometry builds once this
    /// lands
    geom: Option<Geom>,
    /// the attached shm buffer, redrawn in place once the server
    /// releases it. replaced-while-active buffers move to `retired`
    buffer: Option<Buffer>,
    /// buffers replaced while the server still held them. dropping a
    /// Buffer returns its pool region to the freelist even when the
    /// server is still scanning it out (sctk's Slot::drop doesn't check
    /// activity), so these wait here until their slot goes inactive
    retired: Vec<Buffer>,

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
    /// a wl_surface.frame callback fired since the last track; the
    /// compositor painted, so the followed window may have moved
    frame_due: bool,
    /// a frame callback is registered and unfired; don't stack another
    frame_requested: bool,
    /// a queued frame request still needs a commit to latch
    needs_commit: bool,
    /// last window-geometry poll; queries are rate-limited so a 60hz
    /// frame cadence doesn't hammer the compositor's ipc socket (each
    /// query serializes every client; unthrottled polling starves other
    /// ipc users, including our own)
    last_track_poll: Option<Instant>,
    /// index into spec.outputs of the surface's current home
    current_output: usize,
    viewporter: Option<WpViewporter>,
    /// the compositor's introspection impl; `None` means no window
    /// following (the chrome stays where the window was picked)
    desk: Option<Box<dyn crate::compositor::CompositorInfo>>,
}

impl UiState {
    fn phase(&self) -> u8 {
        self.control.phase.load(Ordering::Acquire)
    }

    /// esc/button semantics per the design's behavior matrix
    fn request_cancel_or_stop(&self) {
        match self.phase() {
            PHASE_COUNTDOWN => self.control.cancel.store(true, Ordering::Release),
            PHASE_RECORDING => self.control.stop.store(true, Ordering::Release),
            _ => {}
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

fn ui_thread(spec: UiSpec, control: Arc<UiControl>) -> Result<()> {
    let conn = Connection::connect_to_env().context("wayland connect")?;
    let (globals, mut event_queue) = registry_queue_init::<UiState>(&conn)?;
    let qh: QueueHandle<UiState> = event_queue.handle();

    let registry = RegistryState::new(&globals);
    let output = OutputState::new(&globals, &qh);
    let compositor =
        CompositorState::bind(&globals, &qh).map_err(|e| anyhow!("wl_compositor: {e}"))?;
    let seat = SeatState::new(&globals, &qh);
    let shm = Shm::bind(&globals, &qh).map_err(|e| anyhow!("wl_shm: {e}"))?;
    let layer_shell =
        LayerShell::bind(&globals, &qh).map_err(|e| anyhow!("zwlr_layer_shell_v1: {e}"))?;
    let viewporter: Option<WpViewporter> = globals.bind(&qh, 1..=1, ()).ok();
    let pool = SlotPool::new(4096, &shm).context("shm pool")?;

    let is_region = matches!(spec.mode, UiMode::Region { .. } | UiMode::Window { .. });
    let spec_primary = spec.primary.min(spec.outputs.len().saturating_sub(1));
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
        countdown_started: Instant::now(),
        recording_started: None,
        layer: None,
        viewport: None,
        geom: None,
        buffer: None,
        retired: Vec::new(),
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
        current_output: spec_primary,
        viewporter: None,
        desk: crate::compositor::detect(),
    };

    // two roundtrips: globals list, then per-output metadata (names)
    event_queue.roundtrip(&mut state)?;
    event_queue.roundtrip(&mut state)?;

    state.viewporter = viewporter;
    rehome_surface(&mut state, &qh)?;

    // pump until the first configure builds geometry, then draw
    let deadline = Instant::now() + Duration::from_secs(2);
    while state.geom.is_none() {
        if Instant::now() > deadline {
            anyhow::bail!("layer surface never configured");
        }
        event_queue.blocking_dispatch(&mut state)?;
    }
    apply_input_region(&mut state)?;

    loop {
        let phase = state.phase();
        if phase == PHASE_DONE {
            break;
        }
        // the fullscreen overlay must be gone before the encoder ingests
        // its first frame; recording-phase entry is that signal
        if phase == PHASE_RECORDING && !is_region {
            break;
        }
        if phase == PHASE_RECORDING && state.recording_started.is_none() {
            state.recording_started = Some(Instant::now());
        }
        // track at the display's paint cadence: a moving window causes
        // paints, each paint fires our frame callback, and we re-poll
        // its geometry then. the 100ms poll timeout below still bounds
        // the readout tick when the screen is static
        let tracking = matches!(state.spec.mode, UiMode::Window { .. }) && state.desk.is_some();
        if tracking && std::mem::take(&mut state.frame_due) {
            track_window(&mut state, &qh);
            if state.input_region_stale {
                // best effort: a failed region rebuild leaves the old one
                if let Err(e) = apply_input_region(&mut state) {
                    tracing::warn!("moving panel input region: {e:#}");
                }
            }
        }
        if tracking
            && !state.frame_requested
            && let Some(layer) = &state.layer
        {
            let surface = layer.wl_surface();
            surface.frame(&qh, surface.clone());
            state.frame_requested = true;
            // the callback latches on the next commit; redraw commits
            // when content changed, and the empty commit covers the
            // static case
            state.needs_commit = true;
        }
        // keep while the server still holds them; drop frees the region
        state.retired.retain(|b| b.slot().has_active_buffers());
        let drew = redraw(&mut state, phase);
        if std::mem::take(&mut state.needs_commit) && !drew {
            // nothing repainted; an empty commit still latches the
            // pending frame request
            if let Some(layer) = &state.layer {
                layer.wl_surface().commit();
            }
        }
        event_queue.flush()?;
        // 10hz tick: elapsed readout at 0.1s precision and the countdown
        // border animation both update at this cadence
        if let Some(guard) = event_queue.prepare_read() {
            let mut pfd = libc::pollfd {
                fd: std::os::fd::AsRawFd::as_raw_fd(&guard.connection_fd()),
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: one valid pollfd, 100ms timeout
            let n = unsafe { libc::poll(&mut pfd, 1, 100) };
            if n > 0 {
                // WouldBlock = lost a (nonexistent) read race; ignore
                let _ = guard.read();
            }
        }
        event_queue.dispatch_pending(&mut state)?;
    }
    Ok(())
}

/// animation step for redraw dedup: countdown ticks at 10hz (ring lerp
/// + digit), recording at 10hz (elapsed readout)
fn anim_step(state: &UiState, phase: u8) -> u32 {
    match phase {
        PHASE_COUNTDOWN => (state.countdown_started.elapsed().as_millis() / 100) as u32,
        PHASE_RECORDING => state
            .recording_started
            .map_or(0, |t| (t.elapsed().as_millis() / 100) as u32),
        _ => 0,
    }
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
        tracing::warn!("ui draw failed: {e:#}");
    }
    true
}

fn draw(state: &mut UiState, phase: u8) -> Result<()> {
    let geom = state.geom.as_ref().expect("checked by redraw");
    let ratio = geom.ratio;
    let (bw, bh) = (
        (f64::from(state.spec.outputs[state.current_output].physical.0) * ratio).round() as i32,
        (f64::from(state.spec.outputs[state.current_output].physical.1) * ratio).round() as i32,
    );
    let stride = bw * 4;

    // redraw in place when the server released the previous buffer (the
    // steady state at 10hz); allocate fresh only while it's still held,
    // retiring the old one so its region can't be reused under the
    // server. shm release means the content was consumed, so in-place
    // writes don't tear
    let reusable = state
        .buffer
        .as_ref()
        .is_some_and(|b| !b.slot().has_active_buffers());
    let fresh = !reusable;
    if fresh {
        let (new_buf, _) = state
            .pool
            .create_buffer(bw, bh, stride, wl_shm::Format::Argb8888)
            .map_err(|e| anyhow!("create_buffer: {e}"))?;
        if let Some(old) = state.buffer.replace(new_buf) {
            state.retired.push(old);
        }
    }
    let clear_rects = std::mem::take(&mut state.clear_rects);
    let UiState {
        pool,
        spec,
        buffer,
        geom,
        layer,
        countdown_started,
        recording_started,
        panel_pointer,
        ..
    } = state;
    let geom = geom.as_ref().expect("checked by redraw");
    let buffer = buffer.as_ref().expect("just ensured");
    let canvas = buffer
        .canvas(pool)
        .context("buffer canvas unavailable after release check")?;
    let countdown = spec.countdown;
    let countdown_left = 0.max(i64::from(countdown) - countdown_started.elapsed().as_secs() as i64);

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
                    let t = (countdown_started.elapsed().as_secs_f32() / (countdown.max(1) as f32))
                        .min(1.0);
                    lerp_color(COLOR_WHITE, COLOR_LIGHT_BLUE, t)
                }
                _ => COLOR_GREEN,
            };
            for r in &geom.ring {
                p.rect_clipped(r, ring_color);
                damage.push(*r);
            }
            if let Some(panel) = &geom.panel {
                let u = |v: f64| ((v * geom.scale).round() as u32).max(1);
                let corner = u(5.0);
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

                let area = ((f64::from(TEXT_AREA_W) * geom.scale).round() as u32).min(panel.w);
                if phase == PHASE_COUNTDOWN {
                    // the digit alone, larger: it's the whole message
                    let font = u(3.0);
                    let text = format!("{countdown_left}");
                    let tx = panel.x as u32 + area.saturating_sub(text_width(&text, font)) / 2;
                    let ty = panel.y as u32 + (panel.h.saturating_sub(7 * font)) / 2;
                    p.text(&text, tx, ty, font, COLOR_TEXT);
                } else {
                    let e = recording_started.map_or(Duration::ZERO, |t| t.elapsed());
                    let total = e.as_secs();
                    // tenths read well early and crowd the buttons past
                    // ten minutes, where they stop meaning anything
                    let text = if total >= 600 {
                        format!("{}:{:02}", total / 60, total % 60)
                    } else {
                        format!(
                            "{}:{:02}.{}",
                            total / 60,
                            total % 60,
                            e.subsec_millis() / 100
                        )
                    };
                    let font = u(2.0);
                    // pulsing record dot + elapsed, the pair centered in
                    // the area left of the buttons. the pulse breathes at
                    // ~1hz, quantized by the 10hz redraw tick
                    let dot_r = u(3.0);
                    let dot_gap = u(4.0);
                    let tw = text_width(&text, font);
                    let total_w = 2 * dot_r + dot_gap + tw;
                    let x0 = panel.x as u32 + area.saturating_sub(total_w) / 2;
                    let cy = panel.y as u32 + panel.h / 2;
                    let pulse = (e.as_secs_f32() * std::f32::consts::TAU).sin() * 0.5 + 0.5;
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
                let icon = u(10.0);
                for (rect, is_stop) in [(&geom.stop, true), (&geom.abort, false)] {
                    if hovered(rect) {
                        p.rounded_rect(rect, u(4.0), COLOR_HOVER);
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
                            u(2.0),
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
            let corner = ((8.0 * geom.scale).round() as u32).max(1);
            p.rounded_rect(ov, corner, COLOR_PANEL_OUTLINE);
            let inner = Rect {
                x: ov.x + 1,
                y: ov.y + 1,
                w: ov.w - 2,
                h: ov.h - 2,
            };
            p.rounded_rect(&inner, corner.saturating_sub(1), COLOR_PANEL_BG);
            let digit = format!("{countdown_left}");
            let dfont = ((8.0 * geom.scale).round() as u32).max(1);
            let hfont = ((2.0 * geom.scale).round() as u32).max(1);
            let pad = ((8.0 * geom.scale).round() as u32).max(1);
            let dx = ov.x as u32 + ov.w.saturating_sub(text_width(&digit, dfont)) / 2;
            p.text(&digit, dx, ov.y as u32 + pad, dfont, COLOR_TEXT);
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

    let layer = layer.as_ref().expect("checked by redraw");
    let surface = layer.wl_surface();
    buffer
        .attach_to(surface)
        .map_err(|e| anyhow!("attach: {e}"))?;
    if fresh {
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
    for px in canvas.chunks_exact_mut(4) {
        px.copy_from_slice(&color.to_le_bytes());
    }
}

/// buffer-coordinate rect fill; silently clips rows/cols outside
fn fill_rect(canvas: &mut [u8], canvas_w: u32, x: u32, y: u32, w: u32, h: u32, color: u32) {
    let bytes = color.to_le_bytes();
    for row in y..y + h {
        let start = ((row * canvas_w + x) * 4) as usize;
        let end = start + (w * 4) as usize;
        let Some(slice) = canvas.get_mut(start..end) else {
            continue;
        };
        for px in slice.chunks_exact_mut(4) {
            px.copy_from_slice(&bytes);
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
        let x1 =
            (((f64::from(r.x + r.w as i32) * self.ratio).round()).max(0.0) as u32).min(self.width);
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
        self.frame_due = true;
        self.frame_requested = false;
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
        // compositor killed the chrome surface; recording continues
        // without it
    }
    fn configure(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &LayerSurface,
        configure: LayerSurfaceConfigure,
        _serial: u32,
    ) {
        let logical = (configure.new_size.0.max(1), configure.new_size.1.max(1));
        if let Some(vp) = &self.viewport {
            vp.set_destination(logical.0 as i32, logical.1 as i32);
        }
        self.geom = Some(build_geom(
            &self.spec,
            self.current_output,
            logical,
            self.viewport.is_some(),
        ));
        // force a repaint even if phase/step haven't moved
        self.drawn = (u8::MAX, u32::MAX);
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
