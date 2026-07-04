//! recording chrome: four thin border surfaces just outside the
//! recorded region plus a small control panel (countdown / elapsed
//! readout, stop and abort buttons). runs on its own thread with its
//! own wayland connection so the capture loop never blocks on ui
//! events; the two sides talk through [`UiControl`] atomics.
//!
//! full-monitor recordings have no outside space for chrome, so they
//! get a transient centered countdown overlay instead, torn down when
//! the phase flips to recording, before the encoder ingests a frame.
//!
//! chrome failure is never fatal: a compositor without layer-shell or
//! transparency records fine, it just gets no on-screen controls
//! (ctrl-c still stops)

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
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
use wayland_backend::client::ObjectId;
use wayland_client::{
    Connection, Proxy, QueueHandle,
    globals::registry_queue_init,
    protocol::{
        wl_keyboard::WlKeyboard, wl_output::WlOutput, wl_pointer::WlPointer, wl_seat::WlSeat,
        wl_shm, wl_surface::WlSurface,
    },
};

use crate::NAME;

pub const PHASE_COUNTDOWN: u8 = 0;
pub const PHASE_RECORDING: u8 = 1;
pub const PHASE_DONE: u8 = 2;

/// shared state between the recording loop (writes `phase`) and the ui
/// thread (writes the request flags)
pub struct UiControl {
    pub phase: AtomicU8,
    /// countdown-phase esc or abort: cancel, no file
    pub cancel: AtomicBool,
    /// recording-phase esc or stop button: finalize and save
    pub stop: AtomicBool,
    /// recording-phase abort button: finalize, then delete the file
    pub abort: AtomicBool,
}

pub enum UiMode {
    /// borders + control panel around an output-local logical rect
    Region { x: i32, y: i32, w: u32, h: u32 },
    /// transient centered countdown, no chrome while recording
    Fullscreen,
}

pub struct UiSpec {
    pub output_name: String,
    /// output logical size, for panel placement and overlay centering
    pub output_logical: (u32, u32),
    /// integer buffer scale (ceil of physical/logical)
    pub scale: u32,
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
    let control = Arc::new(UiControl {
        phase: AtomicU8::new(PHASE_COUNTDOWN),
        cancel: AtomicBool::new(false),
        stop: AtomicBool::new(false),
        abort: AtomicBool::new(false),
    });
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

const BORDER_LOGICAL: u32 = 1;
/// logical gap between the region edge and the border. chrome sits at
/// integer logical positions but the crop is physical pixels; at
/// fractional scales the two roundings can disagree by up to a
/// physical pixel, and a border flush against the region would bleed
/// its last physical row into the recording. one logical px of air
/// absorbs the disagreement at any scale
const BORDER_GAP: u32 = 1;
const PANEL_W: u32 = 148;
const PANEL_H: u32 = 32;
/// gap between the region border and the panel
const PANEL_GAP: i32 = 6;
const OVERLAY_W: u32 = 260;
const OVERLAY_H: u32 = 104;

const COLOR_WHITE: u32 = 0xFFFF_FFFF;
const COLOR_LIGHT_BLUE: u32 = 0xFF7A_B8F5;
const COLOR_GREEN: u32 = 0xFF34_C759;
const COLOR_PANEL_BG: u32 = 0xFF20_2022;
const COLOR_TEXT: u32 = 0xFFF2_F2F2;
const COLOR_GRAY: u32 = 0xFF6A_6A6A;
const COLOR_RED: u32 = 0xFFE0_5050;

/// which region edge a border strip sits on; picks where the visible
/// line lands inside the strip's buffer (the line hugs the outer side,
/// the gap side facing the region stays transparent)
#[derive(Copy, Clone, PartialEq)]
enum Edge {
    Top,
    Bottom,
    Left,
    Right,
}

#[derive(Copy, Clone, PartialEq)]
enum SurfaceKind {
    Border(Edge),
    Panel,
    Overlay,
}

struct UiSurface {
    layer: LayerSurface,
    kind: SurfaceKind,
    /// logical size, fixed at creation
    size: (u32, u32),
    configured: bool,
    /// the attached shm buffer, redrawn in place once the server
    /// releases it. replaced-while-active buffers move to
    /// [`UiState::retired`]
    buffer: Option<Buffer>,
}

/// panel-local logical x where the readout area ends and buttons begin
const TEXT_AREA_W: u32 = 88;
/// panel button hit boxes in panel-local logical coords: (x, y, w, h)
const STOP_RECT: (f64, f64, f64, f64) = (88.0, 4.0, 26.0, 24.0);
const ABORT_RECT: (f64, f64, f64, f64) = (118.0, 4.0, 26.0, 24.0);

struct UiState {
    registry: RegistryState,
    output: OutputState,
    compositor: CompositorState,
    seat: SeatState,
    shm: Shm,
    layer_shell: LayerShell,
    pool: SlotPool,

    control: Arc<UiControl>,
    scale: u32,
    countdown: u32,
    countdown_started: Instant,
    recording_started: Option<Instant>,

    surfaces: Vec<UiSurface>,
    surface_ids: Vec<ObjectId>,

    pointer: Option<ThemedPointer>,
    keyboard: Option<WlKeyboard>,
    /// panel-local pointer position while over the panel
    panel_pointer: Option<(f64, f64)>,

    /// last drawn (phase, animation step) per surface index, to skip
    /// no-op redraws
    drawn: Vec<(u8, u32)>,
    /// buffers replaced while the server still held them. dropping a
    /// Buffer returns its pool region to the freelist even when the
    /// server is still scanning it out (sctk's Slot::drop doesn't check
    /// activity), so these wait here until their slot goes inactive
    retired: Vec<Buffer>,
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
    let pool = SlotPool::new(4096, &shm).context("shm pool")?;

    let mut state = UiState {
        registry,
        output,
        compositor,
        seat,
        shm,
        layer_shell,
        pool,
        control,
        scale: spec.scale.max(1),
        countdown: spec.countdown,
        countdown_started: Instant::now(),
        recording_started: None,
        surfaces: Vec::new(),
        surface_ids: Vec::new(),
        pointer: None,
        keyboard: None,
        panel_pointer: None,
        drawn: Vec::new(),
        retired: Vec::new(),
    };

    // two roundtrips: globals list, then per-output metadata (names)
    event_queue.roundtrip(&mut state)?;
    event_queue.roundtrip(&mut state)?;

    let wl_output = state
        .output
        .outputs()
        .find(|o| {
            state.output.info(o).and_then(|i| i.name).as_deref() == Some(spec.output_name.as_str())
        })
        .with_context(|| format!("no wl_output named {:?}", spec.output_name))?;

    let (out_w, out_h) = (spec.output_logical.0 as i32, spec.output_logical.1 as i32);
    match spec.mode {
        UiMode::Region { x, y, w, h } => {
            let off = (BORDER_LOGICAL + BORDER_GAP) as i32;
            let thick = BORDER_LOGICAL + BORDER_GAP;
            // each strip is border line + gap in one 2-logical-px
            // surface, with the gap pixel transparent. the gap keeps the
            // line's physical footprint out of the crop at fractional
            // scales (the two integer roundings can disagree by up to a
            // physical pixel), and folding it into the surface keeps the
            // surface box above the size hyprland mis-rounds to nothing:
            // a 1-logical-px surface at a fractional physical offset
            // (e.g. logical 603 at scale 1.6 = phys 964.8) is culled
            // entirely, which showed as missing border sides.
            // TODO: reduce and report upstream, then shrink to 1px strips
            // verticals span the full outline height so the corner pixel
            // between a horizontal line and a vertical line (the gap row)
            // is filled by the vertical's line instead of staying
            // transparent as a notch. in the 2x2 corner overlap, line
            // beats gap whichever surface stacks on top
            let strips = [
                (x - off, y - off, w + 2 * off as u32, thick, Edge::Top),
                (
                    x - off,
                    y + h as i32,
                    w + 2 * off as u32,
                    thick,
                    Edge::Bottom,
                ),
                (x - off, y - off, thick, h + 2 * off as u32, Edge::Left),
                (
                    x + w as i32,
                    y - off,
                    thick,
                    h + 2 * off as u32,
                    Edge::Right,
                ),
            ];
            for (sx, sy, sw, sh, edge) in strips {
                // clip to the output instead of skipping outright: a
                // region flush with one monitor edge keeps its other
                // three borders (the corner overshoot used to drop the
                // whole strip). a fully off-screen strip clips to empty
                let cx = sx.max(0);
                let cy = sy.max(0);
                let cw = (sx + sw as i32).min(out_w) - cx;
                let ch = (sy + sh as i32).min(out_h) - cy;
                if cw <= 0 || ch <= 0 {
                    continue;
                }
                create_surface(
                    &mut state,
                    &qh,
                    &wl_output,
                    SurfaceKind::Border(edge),
                    (cx, cy),
                    (cw as u32, ch as u32),
                )?;
            }
            // panel below the region right-aligned, else above; neither
            // fitting means borders-only (ctrl-c still stops)
            let px = (x + w as i32 - PANEL_W as i32).max(0);
            let below = y + h as i32 + off + PANEL_GAP;
            let above = y - off - PANEL_GAP - PANEL_H as i32;
            let py = if below + (PANEL_H as i32) <= out_h {
                Some(below)
            } else if above >= 0 {
                Some(above)
            } else {
                None
            };
            if let Some(py) = py {
                create_surface(
                    &mut state,
                    &qh,
                    &wl_output,
                    SurfaceKind::Panel,
                    (px, py),
                    (PANEL_W, PANEL_H),
                )?;
            }
        }
        UiMode::Fullscreen => {
            let px = (out_w - OVERLAY_W as i32) / 2;
            let py = (out_h - OVERLAY_H as i32) / 2;
            create_surface(
                &mut state,
                &qh,
                &wl_output,
                SurfaceKind::Overlay,
                (px, py),
                (OVERLAY_W, OVERLAY_H),
            )?;
        }
    }
    state.drawn = vec![(u8::MAX, u32::MAX); state.surfaces.len()];

    // pump until every surface got its first configure, then draw
    let deadline = Instant::now() + Duration::from_secs(2);
    while state.surfaces.iter().any(|s| !s.configured) {
        if Instant::now() > deadline {
            anyhow::bail!("layer surfaces never configured");
        }
        event_queue.blocking_dispatch(&mut state)?;
    }

    loop {
        let phase = state.phase();
        if phase == PHASE_DONE {
            break;
        }
        // the fullscreen overlay must be gone before the encoder ingests
        // its first frame; recording-phase entry is that signal
        if phase == PHASE_RECORDING
            && state
                .surfaces
                .iter()
                .all(|s| s.kind == SurfaceKind::Overlay)
        {
            break;
        }
        if phase == PHASE_RECORDING && state.recording_started.is_none() {
            state.recording_started = Some(Instant::now());
        }
        // keep while the server still holds them; drop frees the region
        state.retired.retain(|b| b.slot().has_active_buffers());
        redraw_all(&mut state, &qh);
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

fn create_surface(
    state: &mut UiState,
    qh: &QueueHandle<UiState>,
    wl_output: &WlOutput,
    kind: SurfaceKind,
    pos: (i32, i32),
    size: (u32, u32),
) -> Result<()> {
    let surface = state.compositor.create_surface(qh);
    let layer = state.layer_shell.create_layer_surface(
        qh,
        surface,
        Layer::Overlay,
        Some(NAME),
        Some(wl_output),
    );
    layer.set_anchor(Anchor::TOP | Anchor::LEFT);
    layer.set_margin(pos.1, 0, 0, pos.0);
    layer.set_size(size.0, size.1);
    layer.set_exclusive_zone(-1);
    match kind {
        SurfaceKind::Panel => {
            // on-demand: esc works after the user clicks the panel; an
            // exclusive grab would steal the whole keyboard mid-recording
            layer.set_keyboard_interactivity(KeyboardInteractivity::OnDemand);
        }
        SurfaceKind::Border(_) | SurfaceKind::Overlay => {
            layer.set_keyboard_interactivity(KeyboardInteractivity::None);
            // clicks pass through to the desktop underneath
            let region = Region::new(&state.compositor)?;
            layer
                .wl_surface()
                .set_input_region(Some(region.wl_region()));
        }
    }
    layer.wl_surface().set_buffer_scale(state.scale as i32);
    layer.commit();
    state.surface_ids.push(layer.wl_surface().id());
    state.surfaces.push(UiSurface {
        layer,
        kind,
        size,
        configured: false,
        buffer: None,
    });
    Ok(())
}

/// animation step for redraw dedup: countdown ticks at 10hz (border
/// lerp + digit), recording at 10hz (elapsed readout); borders during
/// recording are static after the first green draw
fn anim_step(state: &UiState, kind: SurfaceKind, phase: u8) -> u32 {
    match (phase, kind) {
        (PHASE_COUNTDOWN, _) => (state.countdown_started.elapsed().as_millis() / 100) as u32,
        (PHASE_RECORDING, SurfaceKind::Panel) => state
            .recording_started
            .map_or(0, |t| (t.elapsed().as_millis() / 100) as u32),
        _ => 0,
    }
}

fn redraw_all(state: &mut UiState, _qh: &QueueHandle<UiState>) {
    let phase = state.phase();
    for i in 0..state.surfaces.len() {
        if !state.surfaces[i].configured {
            continue;
        }
        let kind = state.surfaces[i].kind;
        let step = anim_step(state, kind, phase);
        if state.drawn[i] == (phase, step) {
            continue;
        }
        state.drawn[i] = (phase, step);
        if let Err(e) = draw_surface(state, i, phase) {
            tracing::warn!("ui draw failed: {e:#}");
        }
    }
}

fn draw_surface(state: &mut UiState, idx: usize, phase: u8) -> Result<()> {
    let (lw, lh) = state.surfaces[idx].size;
    let s = state.scale;
    let (pw, ph) = ((lw * s) as i32, (lh * s) as i32);
    let stride = pw * 4;

    // redraw in place when the server released the previous buffer (the
    // steady state at 10hz); allocate fresh only while it's still held,
    // retiring the old one so its region can't be reused under the
    // server. shm release means the content was consumed, so in-place
    // writes don't tear
    let reusable = state.surfaces[idx]
        .buffer
        .as_ref()
        .is_some_and(|b| !b.slot().has_active_buffers());
    if !reusable {
        let (fresh, _) = state
            .pool
            .create_buffer(pw, ph, stride, wl_shm::Format::Argb8888)
            .map_err(|e| anyhow!("create_buffer: {e}"))?;
        if let Some(old) = state.surfaces[idx].buffer.replace(fresh) {
            state.retired.push(old);
        }
    }
    let UiState {
        surfaces,
        pool,
        control,
        countdown,
        countdown_started,
        recording_started,
        panel_pointer,
        ..
    } = state;
    let (countdown, countdown_started, recording_started, panel_pointer) = (
        *countdown,
        *countdown_started,
        *recording_started,
        *panel_pointer,
    );
    let _ = control;
    let buffer = surfaces[idx].buffer.as_ref().expect("just ensured");
    let canvas = buffer
        .canvas(pool)
        .context("buffer canvas unavailable after release check")?;

    let kind = surfaces[idx].kind;
    match kind {
        SurfaceKind::Border(edge) => {
            // white -> light blue over the countdown, snap to green while
            // recording. only the outer line pixel is painted; the gap
            // pixel facing the region stays transparent
            let color = match phase {
                PHASE_COUNTDOWN => {
                    let t = (countdown_started.elapsed().as_secs_f32() / (countdown.max(1) as f32))
                        .min(1.0);
                    lerp_color(COLOR_WHITE, COLOR_LIGHT_BLUE, t)
                }
                _ => COLOR_GREEN,
            };
            fill(canvas, 0x0000_0000);
            let t = BORDER_LOGICAL * s;
            let (bx, by, bw, bh) = match edge {
                Edge::Top => (0, 0, pw as u32, t),
                Edge::Bottom => (0, t, pw as u32, t),
                Edge::Left => (0, 0, t, ph as u32),
                Edge::Right => (t, 0, t, ph as u32),
            };
            fill_rect(canvas, pw as u32, bx, by, bw, bh, color);
        }
        SurfaceKind::Panel => {
            fill(canvas, COLOR_PANEL_BG);
            let text = if phase == PHASE_COUNTDOWN {
                let left =
                    0.max(i64::from(countdown) - countdown_started.elapsed().as_secs() as i64);
                format!("{left}")
            } else {
                let e = recording_started.map_or(Duration::ZERO, |t| t.elapsed());
                let total = e.as_secs();
                format!(
                    "{}:{:02}.{}",
                    total / 60,
                    total % 60,
                    e.subsec_millis() / 100
                )
            };
            // readout centered in the area left of the buttons. scale 2
            // fits the widest realistic elapsed form (7 glyphs = 82
            // logical px) inside TEXT_AREA_W with room to spare
            let tscale = 2 * s;
            let tw = text_width(&text, tscale);
            let tx = ((TEXT_AREA_W * s).saturating_sub(tw)) / 2;
            let ty = (ph as u32 - 7 * tscale) / 2;
            draw_text(canvas, pw as u32, &text, tx, ty, tscale, COLOR_TEXT);

            let hover = panel_pointer;
            let stop_color = if phase == PHASE_RECORDING {
                COLOR_TEXT
            } else {
                // grayed during countdown: nothing to save yet
                COLOR_GRAY
            };
            draw_button(canvas, pw as u32, s, STOP_RECT, hover, |c, w, r| {
                // filled square = stop
                fill_rect(c, w, r.0 + 8 * s, r.1 + 7 * s, 10 * s, 10 * s, stop_color);
            });
            draw_button(canvas, pw as u32, s, ABORT_RECT, hover, |c, w, r| {
                draw_cross(c, w, r.0 + 8 * s, r.1 + 7 * s, 10 * s, COLOR_RED);
            });
        }
        SurfaceKind::Overlay => {
            fill(canvas, COLOR_PANEL_BG);
            let left = 0.max(i64::from(countdown) - countdown_started.elapsed().as_secs() as i64);
            let digit = format!("{left}");
            let dscale = 8 * s;
            let dx = ((pw as u32).saturating_sub(text_width(&digit, dscale))) / 2;
            draw_text(canvas, pw as u32, &digit, dx, 8 * s, dscale, COLOR_TEXT);
            let hint = "CTRL-C TO STOP";
            let hscale = 2 * s;
            let hx = ((pw as u32).saturating_sub(text_width(hint, hscale))) / 2;
            draw_text(
                canvas,
                pw as u32,
                hint,
                hx,
                8 * s + 7 * dscale + 8 * s,
                hscale,
                COLOR_GRAY,
            );
        }
    }

    let surface = surfaces[idx].layer.wl_surface();
    buffer
        .attach_to(surface)
        .map_err(|e| anyhow!("attach: {e}"))?;
    surface.damage_buffer(0, 0, pw, ph);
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

/// an X of two 2px-wide diagonals inside a size*size box
fn draw_cross(canvas: &mut [u8], canvas_w: u32, x: u32, y: u32, size: u32, color: u32) {
    let bytes = color.to_le_bytes();
    let thick = (size / 6).max(1) as i32;
    for dy in 0..size as i32 {
        for dx in 0..size as i32 {
            let on_main = (dx - dy).abs() < thick;
            let on_anti = (dx + dy - (size as i32 - 1)).abs() < thick;
            if on_main || on_anti {
                let start =
                    (((y as i32 + dy) as u32 * canvas_w + (x as i32 + dx) as u32) * 4) as usize;
                if let Some(px) = canvas.get_mut(start..start + 4) {
                    px.copy_from_slice(&bytes);
                }
            }
        }
    }
}

/// draw a button hit box: hover highlight, then the icon via `icon`
/// with the box's physical origin
fn draw_button(
    canvas: &mut [u8],
    canvas_w: u32,
    s: u32,
    rect: (f64, f64, f64, f64),
    hover: Option<(f64, f64)>,
    icon: impl FnOnce(&mut [u8], u32, (u32, u32)),
) {
    let (rx, ry, rw, rh) = rect;
    let hovered =
        hover.is_some_and(|(px, py)| px >= rx && px < rx + rw && py >= ry && py < ry + rh);
    let (bx, by) = ((rx as u32) * s, (ry as u32) * s);
    if hovered {
        fill_rect(
            canvas,
            canvas_w,
            bx,
            by,
            rw as u32 * s,
            rh as u32 * s,
            0xFF3A_3A3E,
        );
    }
    icon(canvas, canvas_w, (bx, by));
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

/// physical width of `text` at `scale` px per font pixel (5px glyph +
/// 1px spacing)
const fn text_width(text: &str, scale: u32) -> u32 {
    let n = text.len() as u32;
    if n == 0 { 0 } else { n * 6 * scale - scale }
}

fn draw_text(canvas: &mut [u8], canvas_w: u32, text: &str, x: u32, y: u32, scale: u32, color: u32) {
    let mut cx = x;
    for &c in text.as_bytes() {
        let rows = glyph(c);
        for (row, bits) in rows.iter().enumerate() {
            for col in 0..5u32 {
                if (bits >> (4 - col)) & 1 != 0 {
                    fill_rect(
                        canvas,
                        canvas_w,
                        cx + col * scale,
                        y + row as u32 * scale,
                        scale,
                        scale,
                        color,
                    );
                }
            }
        }
        cx += 6 * scale;
    }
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
    fn frame(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlSurface, _: u32) {}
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
        for ev in events {
            // only the panel has a non-empty input region
            match ev.kind {
                PointerEventKind::Enter { .. } => {
                    self.panel_pointer = Some(ev.position);
                    if let Some(p) = self.pointer.as_ref() {
                        // best effort; a themeless environment keeps the
                        // previous cursor
                        let _ = p.set_cursor(conn, CursorIcon::Pointer);
                    }
                }
                PointerEventKind::Leave { .. } => self.panel_pointer = None,
                PointerEventKind::Motion { .. } => self.panel_pointer = Some(ev.position),
                PointerEventKind::Press { button, .. } if button == BTN_LEFT => {
                    let (px, py) = ev.position;
                    let inside = |r: (f64, f64, f64, f64)| {
                        px >= r.0 && px < r.0 + r.2 && py >= r.1 && py < r.1 + r.3
                    };
                    if inside(STOP_RECT) && self.phase() == PHASE_RECORDING {
                        self.control.stop.store(true, Ordering::Release);
                    } else if inside(ABORT_RECT) {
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
        // compositor killed a chrome surface; recording continues without it
    }
    fn configure(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        layer: &LayerSurface,
        _configure: LayerSurfaceConfigure,
        _serial: u32,
    ) {
        let id = layer.wl_surface().id();
        if let Some(idx) = self.surface_ids.iter().position(|s| *s == id) {
            self.surfaces[idx].configured = true;
        }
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
