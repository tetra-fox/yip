use crate::capture::OutputCapture;

use super::geom::local_uv_for_selection;
use super::input::{PickerButton, PickerInput, PickerKey};
use super::render::{
    Corners, DragClamp, MAGNIFIER_REGION_PAD, MAX_MAGNIFIER_VIEWPORT, MIN_MAGNIFIER_VIEWPORT,
    PickerMode, PickerState, Tween, Uniforms,
};
use crate::stitch::{ensure_alloc_fits, intended_output};

/// wl_fixed_t precision (24.8) -> ~1/256 logical pixel. rounding nudge
/// deltas to this grain makes the predicted `cursor_vd` match the
/// compositor's Motion echo bit-for-bit, so PointerMoved's equality
/// dedupe swallows the echo
const WL_FIXED_GRAIN: f64 = 1.0 / 256.0;

/// drag distance below this many logical pixels from the press position
/// is a click, not a drag; above it, window-mode flips to drag-mode. 4 px
/// covers mouse jitter between down and up without swallowing real drags
const WINDOW_TO_DRAG_THRESHOLD_LOGICAL_PX: f64 = 4.0;

/// released drags smaller than this in either axis are a misclick; the
/// picker keeps running rather than emit a near-zero-pixel region.
/// explicit `-r`/`-R` regions this small are served, only drags reject
const MIN_DRAG_LOGICAL_PX: f64 = 2.0;

/// result of one picker input tick. `Selected` carries the chosen rect
/// (plus any window handles resolved in window-mode), not a Picture:
/// gpu_stitch runs in the backend's teardown path so the wayland overlay
/// is dismissed before the stitch starts
pub(crate) enum PickerOutcome {
    Continue,
    Cancelled,
    Selected {
        corner_a: (f64, f64),
        corner_b: (f64, f64),
        /// every window handle the picker could resolve for the
        /// selected window. caller hands this to
        /// `Capturer::capture_toplevel`; on any failure it falls back
        /// to cropping the desktop capture at (corner_a, corner_b)
        handles: crate::capture::WindowHandles,
    },
    Error(anyhow::Error),
}

/// pure picker input handler: no event-loop side effects, no backend
/// types. backends translate native events into [`PickerInput`] and route
/// them here
pub(crate) fn handle_picker_input(state: &mut PickerState, input: PickerInput) -> PickerOutcome {
    match input {
        PickerInput::KeyPressed { key } => handle_key(state, key),
        PickerInput::PointerButton {
            button: PickerButton::Left,
            pressed: true,
        } => {
            // backends feed a `PointerMoved` before any `PointerButton`
            // press, so cursor_vd is populated by now
            let Some(vd) = state.cursor_vd else {
                return PickerOutcome::Continue;
            };
            state.drag_start = Some(vd);
            if !state.freeze {
                // the drag clamps to the mouse-down monitor: a recording
                // region can't cross seams (one encoder, one coordinate
                // system), so the constraint is visible from the start
                state.drag_clamp = state
                    .placements
                    .iter()
                    .find(|p| {
                        let (x, y, w, h) = p.logical_rect();
                        vd.0 >= x && vd.0 < x + w && vd.1 >= y && vd.1 < y + h
                    })
                    .map(|p| {
                        // inset per side for the border chrome: 1px border
                        // plus 1px gap live just outside the region, and a
                        // region flush with a monitor edge would push that
                        // side's border off-screen
                        let (x, y, w, h) = p.logical_rect();
                        DragClamp {
                            rect: (x + 2.0, y + 2.0, (w - 4.0).max(1.0), (h - 4.0).max(1.0)),
                            rx: p.physical_per_logical().0,
                            ry: p.physical_per_logical().1,
                        }
                    });
            }
            update_uniforms_and_redraw(state);
            PickerOutcome::Continue
        }
        PickerInput::PointerButton {
            button: PickerButton::Left,
            pressed: false,
        } => {
            // window mode's hover-rect makes `current_corners` return Some
            // even without a press; gate capture on drag_start so a stray
            // release can't fire one
            if state.drag_start.is_none() {
                return PickerOutcome::Continue;
            }
            // window-mode + cursor-over-toplevel: grab the resolved window
            // handles. monitor-fallback rects (cursor outside any toplevel)
            // leave both `None`, so the pipeline crops the desktop capture
            let handles = if state.mode == PickerMode::Window {
                state
                    .cursor_vd
                    .and_then(|c| state.window_mode_rect_and_id_at(c))
                    .map(|(_, h)| h)
                    .unwrap_or_default()
            } else {
                crate::capture::WindowHandles::default()
            };
            match state.current_corners() {
                Some((a, b)) => {
                    // misclick-sized drag or no monitor intersect: keep the
                    // picker open (cancel is Escape or the close button).
                    // handled before the size check so a click in an empty
                    // region doesn't bail with an error. window/display
                    // rects are never this small, so only drags reject
                    if (a.0 - b.0).abs() < MIN_DRAG_LOGICAL_PX
                        || (a.1 - b.1).abs() < MIN_DRAG_LOGICAL_PX
                    {
                        state.drag_start = None;
                        update_uniforms_and_redraw(state);
                        return PickerOutcome::Continue;
                    }
                    // encoder minimum: treat a sub-16px-physical drag
                    // like a misclick, keeping the picker open
                    if let Some(c) = state.drag_clamp {
                        let w = ((b.0 - a.0).abs() * c.rx).round();
                        let h = ((b.1 - a.1).abs() * c.ry).round();
                        if w < 16.0 || h < 16.0 {
                            state.drag_start = None;
                            update_uniforms_and_redraw(state);
                            return PickerOutcome::Continue;
                        }
                    }
                    let Some(out) = intended_output(&state.placements, a, b) else {
                        state.drag_start = None;
                        update_uniforms_and_redraw(state);
                        return PickerOutcome::Continue;
                    };
                    // size-check up front so the failure path skips wgpu
                    // submission and the wayland teardown Selected triggers.
                    // gpu_stitch repeats it for the non-picker entry points
                    let (w, h) = out.dims;
                    if let Err(e) = ensure_alloc_fits(w, h) {
                        return PickerOutcome::Error(e);
                    }
                    // pass corners back so the backend runs gpu_stitch after
                    // dismissing the overlay; stitching here would block the
                    // event loop with the overlay still on-screen
                    PickerOutcome::Selected {
                        corner_a: a,
                        corner_b: b,
                        handles,
                    }
                }
                None => PickerOutcome::Continue,
            }
        }
        PickerInput::PointerMoved { position } => {
            let prev = state.cursor_vd;
            // skip Motion events that don't change cursor_vd, mainly the
            // compositor echoing our own arrow-key warp at the predicted
            // position (see `nudge` for the wl_fixed snap that makes the
            // echo land bit-exact)
            if prev == Some(position) {
                return PickerOutcome::Continue;
            }
            state.cursor_vd = Some(position);
            // window-mode -> drag-mode handoff: if the user pressed in
            // window-mode and is now dragging past the threshold, switch to
            // drag-mode. drag_start already holds the press position, so the
            // rect grows from there. the threshold rejects click jitter so a
            // window-mode commit (the only path carrying the toplevel
            // identifier) isn't lost to a one-pixel drag
            if state.mode == PickerMode::Window
                && let Some(start) = state.drag_start
            {
                let dx = position.0 - start.0;
                let dy = position.1 - start.1;
                if dx.hypot(dy) > WINDOW_TO_DRAG_THRESHOLD_LOGICAL_PX {
                    state.mode = PickerMode::Drag;
                }
            }
            if state.drag_start.is_some()
                && state.modifiers.ctrl
                && let Some(p) = prev
            {
                translate_anchor(state, (position.0 - p.0, position.1 - p.1));
            }
            // always redraw on motion: the tooltip follows the cursor and,
            // in window mode, the highlighted rect snaps under it
            update_uniforms_and_redraw(state);
            PickerOutcome::Continue
        }
        PickerInput::PointerScroll { delta_steps } => {
            // nothing to zoom without a magnifier source
            if !state.freeze && !state.live_mag {
                return PickerOutcome::Continue;
            }
            // wheel-up (delta>0) zooms in (fewer source pixels). step of 2
            // keeps the viewport odd so the center pixel stays well-defined
            let step = -delta_steps * 2;
            let cur = state.magnifier_viewport_pixels as i32;
            let new_v = (cur + step)
                .clamp(MIN_MAGNIFIER_VIEWPORT as i32, MAX_MAGNIFIER_VIEWPORT as i32)
                as u32;
            if new_v != state.magnifier_viewport_pixels {
                state.magnifier_viewport_pixels = new_v;
                update_uniforms_and_redraw(state);
            }
            PickerOutcome::Continue
        }
        PickerInput::Modifiers { mods } => {
            // redraw only when the bits changed and a drag is active (the
            // rect's shape and translate-mode depend on them)
            if mods != state.modifiers {
                state.modifiers = mods;
                if state.drag_start.is_some() {
                    update_uniforms_and_redraw(state);
                }
            }
            PickerOutcome::Continue
        }
    }
}

/// project `state.current_corners()` through the rect-slide animator. in
/// window/display mode it returns the eased in-progress rect (starting or
/// rebasing a tween as the target shifts); in drag mode it passes through
/// unchanged and clears any leftover tween
fn animated_corners(state: &mut PickerState) -> Option<Corners> {
    let target = state.current_corners();
    if state.mode == PickerMode::Drag {
        // clear any in-flight tween and reset last-shown, so re-entering a
        // snap mode starts fresh on the first hovered rect
        state.tween = None;
        state.last_window_corners = None;
        return target;
    }
    let Some(target) = target else {
        state.tween = None;
        state.last_window_corners = None;
        return None;
    };
    let now = std::time::Instant::now();
    let display = match state.tween.take() {
        Some(t) if t.end == target => {
            if t.done(now) {
                target
            } else {
                let here = t.at(now);
                state.tween = Some(t);
                here
            }
        }
        Some(t) => {
            // target moved mid-flight; rebase from the currently-visible
            // position so the rect doesn't jump
            let from = t.at(now);
            state.tween = Some(Tween {
                start: from,
                end: target,
                started: now,
            });
            from
        }
        None => match state.last_window_corners {
            Some(last) if last != target => {
                state.tween = Some(Tween {
                    start: last,
                    end: target,
                    started: now,
                });
                last
            }
            _ => target,
        },
    };
    state.last_window_corners = Some(display);
    Some(display)
}

/// advance the picker's tween by one frame, called by the wayland
/// backend's wl_surface.frame callback once per vsync while a tween is in
/// flight. forces at least one window dirty so the next commit attaches a
/// buffer and the frame-callback chain keeps firing; without it a
/// sub-pixel tick that changes no uniforms would stall the animation
pub(crate) fn tick_tween(state: &mut PickerState) {
    if !state.animating() {
        return;
    }
    update_uniforms_and_redraw(state);
    if state.dirty.is_empty() && !state.windows.is_empty() {
        mark_window_dirty(state, 0);
    }
}

pub(crate) fn update_uniforms_and_redraw(state: &mut PickerState) {
    let corners = animated_corners(state);
    let cursor_vd = state.cursor_vd;
    let magnifier_viewport = state.magnifier_viewport_pixels;
    let fade = state.fade_value();
    for i in 0..state.windows.len() {
        let win = &mut state.windows[i];
        let pixel_size = win.pixel_size();
        let placement = &state.placements[win.placement_index];
        let sel = corners.and_then(|(a, b)| local_uv_for_selection(a, b, placement));

        let mut uniforms = Uniforms::empty(pixel_size, state.freeze);
        uniforms.fade = fade;
        if let Some(sel) = sel {
            uniforms.selection_min = [sel.min_uv.0, sel.min_uv.1];
            uniforms.selection_max = [sel.max_uv.0, sel.max_uv.1];
            uniforms.has_selection = 1;
            uniforms.edges = sel.edges_mask;
        }
        if let Some(cv) = cursor_vd
            && state.hud_visible
        {
            // live magnifier: the tooltip and box must clear the capture
            // region around the cursor, or they'd be captured into their
            // own zoom. frozen picker keeps the tight default
            let chrome_clear = if state.live_mag {
                (state.magnifier_viewport_pixels / 2 + MAGNIFIER_REGION_PAD + 4) as f32
            } else {
                0.0
            };
            fill_tooltip(
                &mut uniforms,
                cv,
                corners,
                placement,
                pixel_size,
                &state.placements,
                state.tooltip_space,
                chrome_clear,
            );
            if state.freeze || state.live_mag {
                fill_magnifier(
                    &mut uniforms,
                    cv,
                    placement,
                    pixel_size,
                    magnifier_viewport,
                    chrome_clear,
                );
            }
        }
        if win.last_uniforms == Some(uniforms) {
            continue;
        }
        win.last_uniforms = Some(uniforms);
        state
            .queue
            .write_buffer(&win.uniform_buffer, 0, bytemuck::cast_slice(&[uniforms]));
        // dedup so a high-rate mouse drag batched into one dispatch cycle
        // doesn't render this window once per event
        mark_window_dirty(state, i);
    }
}

/// populate the tooltip fields on `uniforms`. shown on the monitor whose
/// logical_rect contains the cursor; hidden elsewhere (tooltip_visible 0)
#[allow(clippy::too_many_arguments)]
fn fill_tooltip(
    uniforms: &mut Uniforms,
    cursor_vd: (f64, f64),
    corners: Option<((f64, f64), (f64, f64))>,
    placement: &OutputCapture,
    pixel_size: [f32; 2],
    all_placements: &[OutputCapture],
    tooltip_space: crate::cli::CoordinateSpace,
    chrome_clear_px: f32,
) {
    let (lo_x, lo_y, lw, lh) = placement.logical_rect();
    let rel_x = cursor_vd.0 - lo_x;
    let rel_y = cursor_vd.1 - lo_y;
    if rel_x < 0.0 || rel_y < 0.0 || rel_x >= lw || rel_y >= lh {
        return;
    }

    // tooltip text reports cursor + selection in the user's chosen space:
    // `-r` -> logical (slurp units), `-R` -> physical (max-scale, the
    // PNG's pixels). internal math stays logical; physical multiplies by
    // scale. line 1 is the cursor; line 2 (drag only) is the selection
    // size, which in physical mode uses the actual intersection scale so
    // it matches what gpu_stitch writes
    let global_scale = OutputCapture::global_scale(all_placements);
    let coord_scale = match tooltip_space {
        crate::cli::CoordinateSpace::Logical => 1.0,
        crate::cli::CoordinateSpace::Physical => global_scale,
    };
    let line1 = format!(
        "{}, {}",
        (cursor_vd.0 * coord_scale).round() as i64,
        (cursor_vd.1 * coord_scale).round() as i64,
    );
    let line2 = corners.map(|(a, b)| {
        let min_x = a.0.min(b.0);
        let min_y = a.1.min(b.1);
        let max_x = a.0.max(b.0);
        let max_y = a.1.max(b.1);
        let size_scale = match tooltip_space {
            crate::cli::CoordinateSpace::Logical => 1.0,
            crate::cli::CoordinateSpace::Physical => all_placements
                .iter()
                .filter(|p| p.logical_intersects(min_x, min_y, max_x, max_y))
                .map(|p| p.physical_per_logical().0)
                .fold(1.0_f64, f64::max),
        };
        let w = ((max_x - min_x) * size_scale).round() as i64;
        let h = ((max_y - min_y) * size_scale).round() as i64;
        format!("{w} x {h}")
    });
    let (glyphs, count) = encode_text(&line1);
    let (glyphs2, count2) = match &line2 {
        Some(t) => encode_text(t),
        None => ([0u32; 4], 0),
    };
    if count == 0 {
        return;
    }

    // font scale = integer physical pixels per font-bitmap pixel. snapping
    // to integer makes each font pixel cover exactly N screen pixels, so
    // the shader's nearest-neighbor sampling gives pixel-aligned edges. the
    // raw value scales by the display's physical/logical ratio (then
    // rounds) so apparent size holds across HiDPI panels
    const BASE_LOGICAL: f32 = 1.5;
    let display_scale = (placement.physical_size.0 as f32) / (placement.logical_size.0 as f32);
    let font_scale = (BASE_LOGICAL * display_scale).round().max(1.0);
    let glyph_w = 5.0 * font_scale;
    let glyph_h = 7.0 * font_scale;
    let spacing = 1.0 * font_scale;
    let pad = 4.0 * font_scale;
    let line_gap = font_scale; // matches shader's `line_gap = font_scale`
    let widest = count.max(count2);
    let tw_px = 2.0 * pad + (widest as f32) * (glyph_w + spacing) - spacing;
    let th_px = if count2 > 0 {
        2.0 * pad + 2.0 * glyph_h + line_gap
    } else {
        2.0 * pad + glyph_h
    };

    let win_w_px = 1.0 / pixel_size[0];
    let win_h_px = 1.0 / pixel_size[1];
    let cursor_px_x = (rel_x / lw) as f32 * win_w_px;
    let cursor_px_y = (rel_y / lh) as f32 * win_h_px;

    let offset = (8.0 * display_scale).max(chrome_clear_px);
    // snap origin to integer physical pixels so font cells align to the
    // screen grid; a fractional origin puts glyph edges mid-pixel and
    // reads as soft
    let origin_x = (cursor_px_x + offset)
        .clamp(0.0, (win_w_px - tw_px).max(0.0))
        .round();
    let origin_y = (cursor_px_y + offset)
        .clamp(0.0, (win_h_px - th_px).max(0.0))
        .round();

    uniforms.tooltip_origin = [origin_x / win_w_px, origin_y / win_h_px];
    uniforms.tooltip_size = [tw_px / win_w_px, th_px / win_h_px];
    uniforms.tooltip_count = count;
    uniforms.tooltip_visible = 1;
    uniforms.tooltip_glyphs = glyphs;
    uniforms.tooltip_font_scale = font_scale;
    uniforms.tooltip_count2 = count2;
    uniforms.tooltip_glyphs2 = glyphs2;
}

/// populate the magnifier fields on `uniforms`, only when the cursor is
/// over this monitor. the on-screen footprint stays roughly constant
/// across viewport sizes, so cell size shrinks/grows with the source rect
fn fill_magnifier(
    uniforms: &mut Uniforms,
    cursor_vd: (f64, f64),
    placement: &OutputCapture,
    pixel_size: [f32; 2],
    viewport_pixels: u32,
    chrome_clear_px: f32,
) {
    let (lo_x, lo_y, lw, lh) = placement.logical_rect();
    let rel_x = cursor_vd.0 - lo_x;
    let rel_y = cursor_vd.1 - lo_y;
    if rel_x < 0.0 || rel_y < 0.0 || rel_x >= lw || rel_y >= lh {
        return;
    }

    // cursor in screenshot-texture (physical) pixel coords
    let (px_per_lx, py_per_ly) = placement.physical_per_logical();
    let cursor_phys_x = (rel_x * px_per_lx) as f32;
    let cursor_phys_y = (rel_y * py_per_ly) as f32;

    // box size: target ~180 logical pixels per side, snapped so each
    // source pixel maps to an integer number of screen pixels
    let display_scale = (placement.physical_size.0 as f32) / (placement.logical_size.0 as f32);
    const TARGET_LOGICAL: f32 = 180.0;
    let cell_size = ((TARGET_LOGICAL * display_scale) / viewport_pixels as f32)
        .round()
        .max(1.0);
    let mag_size_px = cell_size * viewport_pixels as f32;

    let win_w_px = 1.0 / pixel_size[0];
    let win_h_px = 1.0 / pixel_size[1];
    let cursor_px_x = (rel_x / lw) as f32 * win_w_px;
    let cursor_px_y = (rel_y / lh) as f32 * win_h_px;

    let offset = (8.0 * display_scale).max(chrome_clear_px);
    // prefer upper-right of the cursor; flip below when there's no room
    // above. a partially-overlapping magnifier near the edge beats one
    // shoved off-screen
    let mut origin_y = cursor_px_y - offset - mag_size_px;
    if origin_y < 0.0 {
        origin_y = cursor_px_y + offset;
    }
    let origin_x = (cursor_px_x + offset)
        .clamp(0.0, (win_w_px - mag_size_px).max(0.0))
        .round();
    let origin_y = origin_y
        .clamp(0.0, (win_h_px - mag_size_px).max(0.0))
        .round();

    uniforms.magnifier_visible = 1;
    uniforms.magnifier_viewport_pixels = viewport_pixels;
    uniforms.magnifier_origin = [origin_x / win_w_px, origin_y / win_h_px];
    uniforms.magnifier_size = [mag_size_px / win_w_px, mag_size_px / win_h_px];
    uniforms.magnifier_cursor_px = [cursor_phys_x, cursor_phys_y];
}

/// encode a short string into 16 packed 8-bit glyph indices (4 per u32),
/// returning (packed_glyphs, count). unknown chars become 0xff, which the
/// shader treats as blank background
fn encode_text(text: &str) -> ([u32; 4], u32) {
    let mut glyphs = [0u32; 4];
    let mut count: u32 = 0;
    for c in text.chars() {
        if count >= 16 {
            break;
        }
        let id: u32 = match c {
            '0'..='9' => (c as u32) - ('0' as u32),
            'x' | 'X' => 10,
            ',' => 11,
            ' ' => 12,
            '-' => 13,
            _ => 0xff,
        };
        let slot = (count / 4) as usize;
        let shift = (count % 4) * 8;
        glyphs[slot] |= id << shift;
        count += 1;
    }
    (glyphs, count)
}

fn handle_key(state: &mut PickerState, key: PickerKey) -> PickerOutcome {
    match key {
        PickerKey::Escape => {
            // esc backs out one level:
            //   Window mode    -> idle Drag mode
            //   Display mode   -> exit (its own entry point, no parent)
            //   active drag    -> drop the in-progress selection
            //   idle Drag mode -> exit
            match state.mode {
                PickerMode::Window => {
                    state.mode = PickerMode::Drag;
                    state.drag_start = None;
                    update_uniforms_and_redraw(state);
                    PickerOutcome::Continue
                }
                PickerMode::Display => PickerOutcome::Cancelled,
                PickerMode::Drag if state.drag_start.is_some() => {
                    state.drag_start = None;
                    update_uniforms_and_redraw(state);
                    PickerOutcome::Continue
                }
                PickerMode::Drag => PickerOutcome::Cancelled,
            }
        }
        PickerKey::Tab => {
            state.hud_visible = !state.hud_visible;
            update_uniforms_and_redraw(state);
            PickerOutcome::Continue
        }
        PickerKey::Space => {
            // toggle window-mode. first entry on a backend without a
            // toplevel source prints a hint, then falls back to per-monitor
            // selection. Space is a no-op in Display mode (-D)
            match state.mode {
                PickerMode::Drag => {
                    if state.toplevels.is_empty() && !state.window_mode_hint_shown {
                        state.window_mode_hint_shown = true;
                        tracing::info!(
                            "window-mode: no toplevel source for this compositor - \
                             falling back to per-monitor selection"
                        );
                    }
                    state.mode = PickerMode::Window;
                    // drop any in-progress drag so the visuals reset
                    state.drag_start = None;
                }
                PickerMode::Window => {
                    state.mode = PickerMode::Drag;
                    state.drag_start = None;
                }
                PickerMode::Display => return PickerOutcome::Continue,
            }
            update_uniforms_and_redraw(state);
            PickerOutcome::Continue
        }
        PickerKey::ArrowUp
        | PickerKey::ArrowDown
        | PickerKey::ArrowLeft
        | PickerKey::ArrowRight => {
            let dir = match key {
                PickerKey::ArrowUp => (0.0, -1.0),
                PickerKey::ArrowDown => (0.0, 1.0),
                PickerKey::ArrowLeft => (-1.0, 0.0),
                _ => (1.0, 0.0),
            };
            // shift bumps step from 1 to 10. shift is also the square-shape
            // modifier in selection_corners; both compose. step is in
            // physical pixels (the magnifier and PNG's units), so a press
            // moves exactly 1 source pixel regardless of scale
            let step_physical = if state.modifiers.shift { 10.0 } else { 1.0 };
            nudge(state, (dir.0 * step_physical, dir.1 * step_physical));
            PickerOutcome::Continue
        }
    }
}

/// move the picker cursor by `delta_physical` physical pixels (clamped to
/// monitor bounds), predictively updating `cursor_vd` and warping the OS
/// pointer in lock-step. on HiDPI the logical step is fractional
/// (1/scale per physical px); wlr-virtual-pointer carries that as wl_fixed
/// (24.8), and snapping to WL_FIXED_GRAIN makes the compositor's Motion
/// echo land at the predicted cursor_vd so PointerMoved dedups it
fn nudge(state: &mut PickerState, delta_physical: (f64, f64)) {
    let Some(cursor) = state.cursor_vd else {
        return;
    };
    // physical -> logical using the scale of the monitor under the cursor
    // (falls back to the global max scale if the cursor is between
    // monitors mid-nudge). round to the wl_fixed grain so the predicted
    // cursor_vd matches the compositor's post-warp position bit-for-bit
    let scale = state
        .placements
        .iter()
        .find(|p| {
            let (x, y, w, h) = p.logical_rect();
            cursor.0 >= x && cursor.0 < x + w && cursor.1 >= y && cursor.1 < y + h
        })
        .map_or_else(
            || OutputCapture::global_scale(&state.placements),
            |p| p.physical_per_logical().0,
        );
    let snap = |v: f64| (v / WL_FIXED_GRAIN).round() * WL_FIXED_GRAIN;
    let delta = (
        snap(delta_physical.0 / scale),
        snap(delta_physical.1 / scale),
    );
    let translates_anchor = state.drag_start.is_some() && state.modifiers.ctrl;

    let delta = match OutputCapture::bounding_rect(&state.placements) {
        Some(bounds) => {
            let mut points = [cursor; 2];
            let n = if translates_anchor && let Some(s) = state.drag_start {
                points[1] = s;
                2
            } else {
                1
            };
            clamp_delta(delta, &points[..n], bounds)
        }
        None => delta,
    };
    if delta == (0.0, 0.0) {
        return;
    }

    let new_cursor = (cursor.0 + delta.0, cursor.1 + delta.1);
    state.cursor_vd = Some(new_cursor);
    if translates_anchor {
        translate_anchor(state, delta);
    }
    if let Some(warp) = state.cursor_warp.as_ref() {
        warp.warp_relative(delta.0, delta.1);
    }
    update_uniforms_and_redraw(state);
}

fn translate_anchor(state: &mut PickerState, delta: (f64, f64)) {
    if let Some(s) = state.drag_start.as_mut() {
        s.0 += delta.0;
        s.1 += delta.1;
    }
}

/// cap `delta` so applying it keeps every point in `points` within
/// `bounds`; the point with the least headroom in a direction sets the cap
fn clamp_delta(
    delta: (f64, f64),
    points: &[(f64, f64)],
    bounds: (f64, f64, f64, f64),
) -> (f64, f64) {
    let (min_x, min_y, max_x, max_y) = bounds;
    let (mut dx, mut dy) = delta;
    for &(px, py) in points {
        dx = dx.clamp(min_x - px, max_x - px);
        dy = dy.clamp(min_y - py, max_y - py);
    }
    (dx, dy)
}

/// mark every window for redraw, called once after `create_picker_state`
/// so the first frame paints without waiting for input
pub(crate) fn mark_all_dirty(state: &mut PickerState) {
    state.dirty.clear();
    state.dirty.extend(0..state.windows.len());
}

/// mark one window dirty (after a Configure size-change)
pub(crate) fn mark_window_dirty(state: &mut PickerState, window: usize) {
    if !state.dirty.contains(&window) {
        state.dirty.push(window);
    }
}
