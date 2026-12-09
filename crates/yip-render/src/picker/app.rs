use yip_capture::{OutputCapture, Rect};

use super::input::{PickerButton, PickerInput, PickerKey};
use super::state::{
  DragClamp, MAX_MAGNIFIER_VIEWPORT, MIN_MAGNIFIER_VIEWPORT, PickerMode, PickerState,
};
use crate::stitch::{ensure_alloc_fits, intended_output};

/// wl_fixed_t (24.8) step, 1/256 logical pixel
///
/// nudge deltas snapped to it land the predicted `cursor_vd` exactly where
/// the compositor's Motion echo lands, so PointerMoved's equality dedupe
/// drops the echo
const WL_FIXED_GRAIN: f64 = 1.0 / 256.0;

/// distance in logical pixels a window-mode press must move to start a drag
///
/// covers mouse jitter between down and up without swallowing real drags
const WINDOW_TO_DRAG_THRESHOLD_LOGICAL_PX: f64 = 4.0;

/// smallest released drag, in logical pixels per axis, that selects
///
/// a smaller one is a misclick and the picker stays open. explicit `-r`/`-R`
/// regions this small are still served
const MIN_DRAG_LOGICAL_PX: f64 = 2.0;

/// result of one picker input tick
///
/// `Selected` carries the chosen rect and the window handle resolved in
/// window mode. the caller stitches after the backend has dismissed the
/// overlay
pub(crate) enum PickerOutcome {
  Continue,
  Cancelled,
  Selected {
    /// the selection in logical coords
    rect: Rect,
    /// the selected window's handle, when the picker resolved one
    handle: Option<yip_capture::WindowHandle>,
  },
  Error(anyhow::Error),
}

/// applies one backend-neutral input event to the picker state
///
/// backends translate native events into [`PickerInput`] and route them here
pub(crate) fn handle_picker_input(state: &mut PickerState, input: PickerInput) -> PickerOutcome {
  match input {
    PickerInput::KeyPressed { key, repeat } => {
      if repeat && !key.repeats() {
        return PickerOutcome::Continue;
      }
      handle_key(state, key)
    }
    PickerInput::PointerButton {
      button: PickerButton::Left,
      pressed: true,
    } => {
      // a press before the first PointerMoved has no position to anchor
      let Some(vd) = state.cursor_vd else {
        return PickerOutcome::Continue;
      };
      if state.scene.recording() {
        // the drag clamps to the mouse-down monitor: a recording
        // region can't cross seams (one encoder, one coordinate
        // system), so the constraint is visible from the start
        state.drag_clamp = state.placement_at(vd).map(|p| {
          // inset per side for the border chrome: 1px border
          // plus 1px gap live just outside the region, and a
          // region flush with a monitor edge would push that
          // side's border off-screen
          let r = p.logical_rect();
          DragClamp {
            bounds: Rect {
              min_x: r.min_x + 2.0,
              min_y: r.min_y + 2.0,
              max_x: r.min_x + (r.width() - 2.0).max(3.0),
              max_y: r.min_y + (r.height() - 2.0).max(3.0),
            },
            rx: p.physical_per_logical().0,
            ry: p.physical_per_logical().1,
          }
        });
      }
      // selection_corners measures room from the anchor, so it starts
      // inside the bounds. a press in the recording inset lands on its edge
      let b = state.drag_bounds();
      state.drag_start = Some((vd.0.clamp(b.min_x, b.max_x), vd.1.clamp(b.min_y, b.max_y)));
      tracing::trace!(anchor = ?state.drag_start, mode = ?state.mode, "picker press");
      invalidate(state);
      PickerOutcome::Continue
    }
    PickerInput::PointerButton {
      button: PickerButton::Left,
      pressed: false,
    } => {
      // window mode's hover-rect makes `current_rect` return Some
      // even without a press. gate capture on drag_start so a stray
      // release can't fire one
      if state.drag_start.is_none() {
        return PickerOutcome::Continue;
      }
      // window-mode + cursor-over-toplevel: grab the resolved window
      // handle. monitor-fallback rects (cursor outside any toplevel)
      // have none, so the pipeline crops the desktop capture
      let handle = if state.mode == PickerMode::Window {
        state
          .cursor_vd
          .and_then(|c| state.toplevel_at(c))
          .and_then(|w| w.handle.clone())
      } else {
        None
      };
      match state.current_rect() {
        Some(rect) => {
          if rect.width() < MIN_DRAG_LOGICAL_PX || rect.height() < MIN_DRAG_LOGICAL_PX {
            tracing::debug!(?rect, "picker drag too small, ignored");
            state.drag_start = None;
            invalidate(state);
            return PickerOutcome::Continue;
          }
          // encoder minimum: treat a drag below it like a misclick,
          // keeping the picker open
          if let Some(c) = state.drag_clamp {
            let w = (rect.width() * c.rx).round();
            let h = (rect.height() * c.ry).round();
            let min = f64::from(super::MIN_RECORD_SIDE_PX);
            if w < min || h < min {
              tracing::debug!(w, h, "picker drag below the encoder minimum, ignored");
              state.drag_start = None;
              invalidate(state);
              return PickerOutcome::Continue;
            }
          }
          let Some(out) = intended_output(&state.placements, rect) else {
            tracing::debug!(?rect, "picker selection misses every output, ignored");
            state.drag_start = None;
            invalidate(state);
            return PickerOutcome::Continue;
          };
          // size-check up front so the failure path skips wgpu
          // submission and the wayland teardown Selected triggers.
          // gpu_stitch repeats it for the non-picker entry points
          let (w, h) = out.dims;
          if let Err(e) = ensure_alloc_fits(w, h) {
            return PickerOutcome::Error(e);
          }
          PickerOutcome::Selected { rect, handle }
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
          tracing::debug!("picker window-mode press became a drag");
          state.mode = PickerMode::Drag;
        }
      }
      if let Some(start) = state.drag_start
        && state.modifiers.ctrl
        && let Some(p) = prev
      {
        let delta = clamp_delta(
          (position.0 - p.0, position.1 - p.1),
          &[start],
          state.drag_bounds(),
        );
        translate_anchor(state, delta);
      }
      // always redraw on motion: the tooltip follows the cursor and,
      // in window mode, the highlighted rect snaps under it
      invalidate(state);
      PickerOutcome::Continue
    }
    PickerInput::PointerScroll { delta_steps } => {
      // nothing to zoom without a magnifier source
      if !state.scene.frozen() && !state.live_mag {
        return PickerOutcome::Continue;
      }
      // wheel-up (delta>0) zooms in (fewer source pixels). step of 2
      // keeps the viewport odd so the center pixel stays well-defined
      let step = -delta_steps * 2;
      let cur = state.magnifier_viewport_pixels as i32;
      let new_v =
        (cur + step).clamp(MIN_MAGNIFIER_VIEWPORT as i32, MAX_MAGNIFIER_VIEWPORT as i32) as u32;
      if new_v != state.magnifier_viewport_pixels {
        tracing::trace!(viewport = new_v, "picker magnifier zoomed");
        state.magnifier_viewport_pixels = new_v;
        invalidate(state);
      }
      PickerOutcome::Continue
    }
    PickerInput::Modifiers { mods } => {
      // redraw only when the bits changed and a drag is active (the
      // rect's shape and translate-mode depend on them)
      if mods != state.modifiers {
        state.modifiers = mods;
        if state.drag_start.is_some() {
          invalidate(state);
        }
      }
      PickerOutcome::Continue
    }
  }
}

/// advances the running animations by one frame
///
/// the wayland backend calls it from its frame callback, the windows backend
/// once per loop turn. also queues window 0, so a wayland commit attaches a
/// buffer and the frame-callback chain keeps firing. without it a sub-pixel
/// tick that changes no uniforms would stall the animation
pub(crate) fn tick_tween(state: &mut PickerState) {
  if !state.animating() {
    return;
  }
  invalidate(state);
  mark_window_dirty(&mut state.dirty, 0);
}

/// marks every window's uniforms for recomputing at the next render
///
/// input only changes picker state. the uniforms and the tooltip texture are
/// derived once per rendered frame, however many events came before it
pub(crate) fn invalidate(state: &mut PickerState) {
  for win in &mut state.windows {
    win.stale = true;
  }
}

fn handle_key(state: &mut PickerState, key: PickerKey) -> PickerOutcome {
  tracing::trace!(?key, mode = ?state.mode, "picker key");
  match key {
    PickerKey::Escape => {
      match state.mode {
        PickerMode::Window => {
          state.mode = PickerMode::Drag;
          state.drag_start = None;
          invalidate(state);
          PickerOutcome::Continue
        }
        // display mode opens on its own, so there's no mode to back out to
        PickerMode::Display => PickerOutcome::Cancelled,
        PickerMode::Drag if state.drag_start.is_some() => {
          state.drag_start = None;
          invalidate(state);
          PickerOutcome::Continue
        }
        PickerMode::Drag => PickerOutcome::Cancelled,
      }
    }
    PickerKey::Tab => {
      state.hud_visible = !state.hud_visible;
      tracing::debug!(visible = state.hud_visible, "picker hud toggled");
      invalidate(state);
      PickerOutcome::Continue
    }
    PickerKey::Space => {
      // toggle window-mode. with no windows to snap to, the first entry
      // logs a hint, then falls back to per-monitor selection. Space is
      // a no-op in Display mode (-D)
      match state.mode {
        PickerMode::Drag => {
          if state.toplevels.is_empty() && !state.window_mode_hint_shown {
            state.window_mode_hint_shown = true;
            tracing::info!(
              "window-mode: no windows to snap to, falling back to per-monitor selection"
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
      tracing::debug!(mode = ?state.mode, "picker mode changed");
      invalidate(state);
      PickerOutcome::Continue
    }
    PickerKey::ArrowUp | PickerKey::ArrowDown | PickerKey::ArrowLeft | PickerKey::ArrowRight => {
      let dir = match key {
        PickerKey::ArrowUp => (0.0, -1.0),
        PickerKey::ArrowDown => (0.0, 1.0),
        PickerKey::ArrowLeft => (-1.0, 0.0),
        _ => (1.0, 0.0),
      };
      // shift bumps the step from 1 to 10 and also squares the drag in
      // selection_corners. the step is in physical pixels of the monitor under
      // the cursor, so a press moves about one source pixel at any scale
      let step_physical = if state.modifiers.shift { 10.0 } else { 1.0 };
      nudge(state, (dir.0 * step_physical, dir.1 * step_physical));
      PickerOutcome::Continue
    }
  }
}

/// moves the picker cursor by `delta_physical` physical pixels
///
/// clamped to the desktop bounds, updating `cursor_vd` ahead of the OS
/// pointer warp. the logical step snaps to `WL_FIXED_GRAIN`
fn nudge(state: &mut PickerState, delta_physical: (f64, f64)) {
  let Some(cursor) = state.cursor_vd else {
    return;
  };
  // physical -> logical at the scale of the monitor under the cursor, or the
  // global max scale when the nudged cursor sits between monitors
  let scale = state.placement_at(cursor).map_or_else(
    || OutputCapture::global_scale(&state.placements),
    |p| p.physical_per_logical().0,
  );
  let snap = |v: f64| (v / WL_FIXED_GRAIN).round() * WL_FIXED_GRAIN;
  let delta = (
    snap(delta_physical.0 / scale),
    snap(delta_physical.1 / scale),
  );
  let translated_anchor = state.drag_start.filter(|_| state.modifiers.ctrl);

  // the cursor may roam the whole desktop. a translated anchor keeps to
  // the drag bounds, which for a recording is just the press monitor
  let mut delta = clamp_delta(delta, &[cursor], state.desktop_bounds());
  if let Some(start) = translated_anchor {
    delta = clamp_delta(delta, &[start], state.drag_bounds());
  }
  if delta == (0.0, 0.0) {
    return;
  }

  let new_cursor = (cursor.0 + delta.0, cursor.1 + delta.1);
  state.cursor_vd = Some(new_cursor);
  if translated_anchor.is_some() {
    translate_anchor(state, delta);
  }
  let nudge = state.pending_nudge.get_or_insert((0.0, 0.0));
  nudge.0 += delta.0;
  nudge.1 += delta.1;
  invalidate(state);
}

fn translate_anchor(state: &mut PickerState, delta: (f64, f64)) {
  if let Some(s) = state.drag_start.as_mut() {
    s.0 += delta.0;
    s.1 += delta.1;
  }
}

/// caps `delta` so every point in `points` stays within `bounds`
///
/// the point with the least room in a direction sets the cap
fn clamp_delta(delta: (f64, f64), points: &[(f64, f64)], bounds: Rect) -> (f64, f64) {
  let (mut dx, mut dy) = delta;
  for &(px, py) in points {
    dx = dx.clamp(bounds.min_x - px, bounds.max_x - px);
    dy = dy.clamp(bounds.min_y - py, bounds.max_y - py);
  }
  (dx, dy)
}

/// marks every window for redraw
///
/// called once after `create_picker_state` so the first frame paints
/// without waiting for input
// the windows backend renders each overlay itself as it reveals it
#[cfg(target_os = "linux")]
pub(crate) fn mark_all_dirty(state: &mut PickerState) {
  state.dirty.clear();
  state.dirty.extend(0..state.windows.len());
}

pub(crate) fn mark_window_dirty(dirty: &mut Vec<usize>, window: usize) {
  if !dirty.contains(&window) {
    dirty.push(window);
  }
}
