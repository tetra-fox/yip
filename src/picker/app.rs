use crate::capture::OutputCapture;

use super::geom::local_uv_for_selection;
use super::input::{PickerButton, PickerInput, PickerKey};
use super::render::{
    MAX_MAGNIFIER_VIEWPORT, MIN_MAGNIFIER_VIEWPORT, PickerMode, PickerState, Uniforms,
};
/// wl_fixed_t precision (24.8) -> ~1/256 logical pixel. Rounding nudge
/// deltas to this grain ensures the predicted `cursor_vd` matches the
/// position the compositor will report in its Motion echo bit-for-bit,
/// so PointerMoved's equality dedupe swallows the echo
const WL_FIXED_GRAIN: f64 = 1.0 / 256.0;
use super::stitch::{ensure_alloc_fits, intended_output};

/// result of one picker input tick. the caller decides how to react: the
/// one-shot backend exits its event loop; the daemon backend replies on the
/// request channel and tears down the picker session.
///
/// `Selected` carries only the chosen rect, not a Picture. gpu_stitch
/// runs in the backend's teardown path so the wayland overlay can be
/// dismissed before the stitch starts
pub(crate) enum PickerOutcome {
    Continue,
    Cancelled,
    Selected {
        corner_a: (f64, f64),
        corner_b: (f64, f64),
    },
    Error(anyhow::Error),
}

/// pure picker input handler - no event-loop side effects, no backend types.
/// backends translate their native events into [`PickerInput`] and route them
/// through here
pub(crate) fn handle_picker_input(state: &mut PickerState, input: PickerInput) -> PickerOutcome {
    match input {
        PickerInput::KeyPressed { key } => handle_key(state, key),
        PickerInput::PointerButton {
            button: PickerButton::Left,
            pressed: true,
        } => {
            // backends are required to feed a `PointerMoved` (carrying the
            // initial coords) before any `PointerButton` press, so
            // cursor_vd is always populated by the time we land here
            let Some(vd) = state.cursor_vd else {
                return PickerOutcome::Continue;
            };
            state.drag_start = Some(vd);
            update_uniforms_and_redraw(state);
            PickerOutcome::Continue
        }
        PickerInput::PointerButton {
            button: PickerButton::Left,
            pressed: false,
        } => {
            // Window mode's hover-rect makes `current_corners` return
            // Some even without a press. Gate capture on an actual press
            // (drag_start being set) so a stray release can't fire one
            if state.drag_start.is_none() {
                return PickerOutcome::Continue;
            }
            match state.current_corners() {
                Some((a, b)) => {
                    // sub-pixel drag or no monitor intersect: keep the
                    // picker open. explicit cancel is Escape or the close
                    // button. handled here (before any size check) so a
                    // click in an empty region doesn't bail with an error
                    let Some(out) = intended_output(&state.placements, a, b) else {
                        state.drag_start = None;
                        update_uniforms_and_redraw(state);
                        return PickerOutcome::Continue;
                    };
                    // size-check up front so the failure path skips wgpu
                    // submission and the wayland teardown that Selected
                    // triggers. gpu_stitch repeats the same check for the
                    // non-picker entry points that don't pre-check
                    let (w, h) = out.dims;
                    if let Err(e) = ensure_alloc_fits(w, h) {
                        return PickerOutcome::Error(e);
                    }
                    // pass corners back to the backend so it can run
                    // gpu_stitch after dismissing the overlay. doing the
                    // stitch here would block the wayland event loop with
                    // the overlay still on-screen
                    PickerOutcome::Selected {
                        corner_a: a,
                        corner_b: b,
                    }
                }
                None => PickerOutcome::Continue,
            }
        }
        PickerInput::PointerMoved { position } => {
            let prev = state.cursor_vd;
            // skip Motion events that don't actually change cursor_vd.
            // dominant case is the compositor echoing our own arrow-key
            // warp at the predicted position (see `nudge` for how the
            // wl_fixed snap makes the echo land bit-exact). without this,
            // every warp re-runs uniforms for all windows
            if prev == Some(position) {
                return PickerOutcome::Continue;
            }
            state.cursor_vd = Some(position);
            // Window-mode -> Drag-mode handoff: if the user pressed while in
            // window-mode (drag_start was captured at press time) and is now
            // actually moving, treat that as the start of a drag - drag_start
            // already points at the press position, so the drag rect grows
            // from there as expected
            if state.mode == PickerMode::Window && state.drag_start.is_some() {
                state.mode = PickerMode::Drag;
            }
            if state.drag_start.is_some()
                && state.modifiers.ctrl
                && let Some(p) = prev
            {
                translate_anchor(state, (position.0 - p.0, position.1 - p.1));
            }
            // always redraw on motion now: even when not dragging, the
            // tooltip needs to follow the cursor and (in window mode) the
            // highlighted rect snaps to whatever's under the cursor
            update_uniforms_and_redraw(state);
            PickerOutcome::Continue
        }
        PickerInput::PointerScroll { delta_steps } => {
            // wheel-up (delta>0) zooms in -> fewer source pixels.
            // step of 2 keeps the viewport odd (center pixel is well-defined)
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
            // only redraw when the bits actually changed AND a drag is
            // active (the rect's shape and translate-mode depend on these)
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

fn update_uniforms_and_redraw(state: &mut PickerState) {
    let corners = state.current_corners();
    let cursor_vd = state.cursor_vd;
    let magnifier_viewport = state.magnifier_viewport_pixels;
    for i in 0..state.windows.len() {
        let win = &mut state.windows[i];
        let pixel_size = win.pixel_size();
        let placement = &state.placements[win.placement_index];
        let sel = corners.and_then(|(a, b)| local_uv_for_selection(a, b, placement));

        let mut uniforms = Uniforms::empty(pixel_size);
        if let Some(sel) = sel {
            uniforms.selection_min = [sel.min_uv.0, sel.min_uv.1];
            uniforms.selection_max = [sel.max_uv.0, sel.max_uv.1];
            uniforms.has_selection = 1;
            uniforms.edges = sel.edges_mask;
        }
        if let Some(cv) = cursor_vd {
            fill_tooltip(
                &mut uniforms,
                cv,
                corners,
                placement,
                pixel_size,
                &state.placements,
                state.tooltip_space,
            );
            fill_magnifier(&mut uniforms, cv, placement, pixel_size, magnifier_viewport);
        }
        if win.last_uniforms == Some(uniforms) {
            continue;
        }
        win.last_uniforms = Some(uniforms);
        state
            .queue
            .write_buffer(&win.uniform_buffer, 0, bytemuck::cast_slice(&[uniforms]));
        // dedup so a 1000Hz mouse drag batched into one dispatch cycle
        // doesn't render this window once per event
        mark_window_dirty(state, i);
    }
}

/// populate the tooltip fields on `uniforms`. Tooltip is shown on the
/// monitor whose logical_rect contains the cursor; on other monitors it
/// stays hidden (tooltip_visible left at 0)
fn fill_tooltip(
    uniforms: &mut Uniforms,
    cursor_vd: (f64, f64),
    corners: Option<((f64, f64), (f64, f64))>,
    placement: &OutputCapture,
    pixel_size: [f32; 2],
    all_placements: &[OutputCapture],
    tooltip_space: crate::cli::CoordinateSpace,
) {
    let (lo_x, lo_y, lw, lh) = placement.logical_rect();
    let rel_x = cursor_vd.0 - lo_x;
    let rel_y = cursor_vd.1 - lo_y;
    if rel_x < 0.0 || rel_y < 0.0 || rel_x >= lw || rel_y >= lh {
        return;
    }

    // tooltip text reports the cursor + selection in the coordinate
    // space the user typed on the region flag: `-r` -> logical (slurp
    // units), `-R` -> physical (max-scale pixels, what the PNG will
    // contain). internal picker math stays in logical pixels; we
    // multiply by scale for the physical case, leave bare for logical.
    //
    // Line 1: cursor position.
    // Line 2 (drag only): selection size. for physical mode we use the
    // actual intersection scale so the number matches what gpu_stitch
    // will write to the PNG; logical mode reports the raw logical extent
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

    // font scale = integer number of physical pixels per font-bitmap
    // pixel. Snapping to integer is what makes the text actually crisp:
    // each font pixel covers exactly N screen pixels with no fractional
    // remainder, so nearest-neighbor sampling in the shader produces
    // pixel-aligned edges.
    //
    // We still scale by the display's physical/logical ratio so apparent
    // size doesn't collapse on HiDPI panels - we just round the result.
    // On a 1.666× panel the effective scale lands at 3 (≈ base 2 phys
    // px per font px × 1.666 rounded up); on 1×, scale=2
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
    // Cursor in window physical pixels
    let cursor_px_x = (rel_x / lw) as f32 * win_w_px;
    let cursor_px_y = (rel_y / lh) as f32 * win_h_px;

    let offset = 8.0 * display_scale;
    // snap origin to integer physical pixels so font cells align to the
    // screen grid - without this, an origin at e.g. x=12.3 means every
    // glyph's nominal pixel edges fall mid-screen-pixel and look soft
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

/// populate the magnifier fields on `uniforms`. only fills when the
/// cursor is over this monitor; other monitors stay magnifier-hidden.
/// the on-screen footprint stays roughly constant across viewport sizes
/// so per-source-pixel cell size shrinks/grows with the source rect
fn fill_magnifier(
    uniforms: &mut Uniforms,
    cursor_vd: (f64, f64),
    placement: &OutputCapture,
    pixel_size: [f32; 2],
    viewport_pixels: u32,
) {
    let (lo_x, lo_y, lw, lh) = placement.logical_rect();
    let rel_x = cursor_vd.0 - lo_x;
    let rel_y = cursor_vd.1 - lo_y;
    if rel_x < 0.0 || rel_y < 0.0 || rel_x >= lw || rel_y >= lh {
        return;
    }

    // Cursor in screenshot-texture (physical) pixel coords
    let (px_per_lx, py_per_ly) = placement.physical_per_logical();
    let cursor_phys_x = (rel_x * px_per_lx) as f32;
    let cursor_phys_y = (rel_y * py_per_ly) as f32;

    // magnifier box size: target ~180 logical pixels per side, snapped so
    // each source pixel maps to an integer number of screen pixels (so
    // pixel boundaries inside the box land on clean fractional lines)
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

    let offset = 8.0 * display_scale;
    // prefer upper-right of the cursor; if there's no room above, flip
    // below (covered by the tooltip -- but the tooltip clamps too, and a
    // partially overlapping magnifier near the screen edge beats one that
    // shoves itself off-screen)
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

/// encode a short text string into 16 packed 8-bit glyph indices (4 per
/// u32). Returns (packed_glyphs, count). Unknown chars become 0xff (the
/// shader treats anything outside its FONT table as blank background)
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
            //   Window mode      -> return to idle Drag mode.
            //   active drag      -> drop the in-progress selection (try again).
            //   idle Drag mode   -> exit the picker
            match state.mode {
                PickerMode::Window => {
                    state.mode = PickerMode::Drag;
                    state.drag_start = None;
                    update_uniforms_and_redraw(state);
                    PickerOutcome::Continue
                }
                PickerMode::Drag if state.drag_start.is_some() => {
                    state.drag_start = None;
                    update_uniforms_and_redraw(state);
                    PickerOutcome::Continue
                }
                PickerMode::Drag => PickerOutcome::Cancelled,
            }
        }
        PickerKey::Space => {
            // toggle window-mode. First entry on a backend without a
            // toplevel source prints a one-line hint (silently degrades
            // to per-monitor selection thereafter - still useful)
            match state.mode {
                PickerMode::Drag => {
                    if state.toplevels.is_empty() && !state.window_mode_hint_shown {
                        state.window_mode_hint_shown = true;
                        eprintln!(
                            "[{}] window-mode: no toplevel source for this compositor - \
                             falling back to per-monitor selection",
                            crate::NAME,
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
            // shift bumps step from 1 to 10. note shift is also the
            // square-shape modifier in selection_corners; both apply
            // simultaneously and compose correctly. step is in *physical*
            // pixels (what the magnifier and saved PNG use) so a press is
            // always exactly 1 source pixel of motion regardless of scale
            let step_physical = if state.modifiers.shift { 10.0 } else { 1.0 };
            nudge(state, (dir.0 * step_physical, dir.1 * step_physical));
            PickerOutcome::Continue
        }
    }
}

/// move the picker cursor by `delta_physical` physical pixels (clamped
/// to monitor bounds), predictively updating `cursor_vd` and warping
/// the OS pointer in lock-step. On HiDPI the step in logical pixels is
/// fractional (1/scale per physical px); the wlr-virtual-pointer
/// protocol carries that as wl_fixed (24.8), and snapping deltas to
/// WL_FIXED_GRAIN ensures the compositor's Motion echo lands at exactly
/// the predicted cursor_vd. PointerMoved at the top of file then deduplicates
/// the echo against `cursor_vd` and skips the redundant redraw
fn nudge(state: &mut PickerState, delta_physical: (f64, f64)) {
    let Some(cursor) = state.cursor_vd else {
        return;
    };
    // convert physical -> logical using the scale of the monitor under
    // the cursor (falls back to the bounding-rect global max scale if
    // the cursor is between monitors mid-nudge). Round to the wl_fixed
    // grain so the predicted cursor_vd matches the compositor's
    // post-warp position bit-for-bit
    let scale = state
        .placements
        .iter()
        .find(|p| {
            let (x, y, w, h) = p.logical_rect();
            cursor.0 >= x && cursor.0 < x + w && cursor.1 >= y && cursor.1 < y + h
        })
        .map(|p| p.physical_per_logical().0)
        .unwrap_or_else(|| OutputCapture::global_scale(&state.placements));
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

/// cap `delta` so applying it to every point in `points` keeps each one
/// within `bounds`. Whichever point has the least headroom in a given
/// direction sets the cap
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

/// mark every window as needing a redraw. Called once after `create_picker_state`
/// so the first frame paints without waiting for any input
pub(crate) fn mark_all_dirty(state: &mut PickerState) {
    state.dirty.clear();
    state.dirty.extend(0..state.windows.len());
}

/// mark just one window as dirty (after a Configure->size-change)
pub(crate) fn mark_window_dirty(state: &mut PickerState, window: usize) {
    if !state.dirty.contains(&window) {
        state.dirty.push(window);
    }
}
