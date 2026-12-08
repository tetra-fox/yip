//! paints the ring, panel and countdown overlay into the shm buffer

use std::time::Duration;

use anyhow::{Context as _, Result};
use smithay_client_toolkit::shell::WaylandSurface;
use wayland_client::protocol::wl_shm;

use yip_render::ui::{Area, Canvas, PixelOrder, palette};

use super::geom::{
  COUNTDOWN_DIGIT, Geom, OVERLAY_DIGIT, OVERLAY_HINT, Rect, TEXT_AREA_W, TIMER_DIGIT,
};
use super::{TICK, UiMode, UiSpec, UiState, drop_surface};
use crate::session::{PHASE_COUNTDOWN, PHASE_RECORDING};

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

pub(super) fn redraw(state: &mut UiState, phase: u8) -> bool {
  if state.geom.is_none() || state.layer.is_none() {
    return false;
  }
  let step = anim_step(state, phase);
  if state.drawn == (phase, step) {
    return false;
  }
  state.drawn = (phase, step);
  tracing::trace!(phase, step, "chrome redraw");
  if let Err(e) = draw(state, phase) {
    // a draw that fails fails every tick after it. the recording goes on
    // without chrome, as when the compositor closes the surface
    tracing::warn!("drawing chrome, recording on without it: {e:#}");
    drop_surface(state);
  }
  true
}

fn draw(state: &mut UiState, phase: u8) -> Result<()> {
  let geom = state.geom.as_ref().expect("geometry is built");
  let ratio = geom.ratio;
  let (bw, bh) = geom.buffer_size;
  let stride = bw * 4;

  // redraw in place when the server has released the attached buffer,
  // otherwise take a fresh one. shm release means the content was consumed,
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
    state.buffer = Some(new_buf);
  }
  let clear_rects = std::mem::take(&mut state.clear_rects);
  let frame = Frame {
    phase,
    countdown_left: state.countdown_left(),
    elapsed: state.recording_elapsed(),
    hover: state.panel_pointer,
  };
  let UiState {
    pool,
    spec,
    buffer,
    geom,
    layer,
    ..
  } = state;
  let geom = geom.as_ref().expect("geometry is built");
  let buffer = buffer.as_ref().expect("a buffer is attached");
  let canvas = buffer
    .canvas(pool)
    .context("getting the canvas of a released chrome buffer")?;

  // wl_shm Argb8888 is the format every compositor supports. drawing is in
  // physical px, scaled to buffer px by the ratio
  let mut c = Canvas::new(canvas, bw as u32, bh as u32, PixelOrder::Bgra, ratio)
    .context("the chrome buffer is smaller than its size")?;
  if fresh {
    c.clear();
  }
  let mut damage: Vec<Rect> = Vec::new();
  for old in &clear_rects {
    // the window-follow chrome moved. blank where it used to be
    c.clear_under(old.area());
    damage.push(*old);
  }
  damage.extend(paint(&mut c, spec, geom, &frame));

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

/// what one draw shows: the session phase, its timers and the hover point
struct Frame {
  phase: u8,
  countdown_left: Duration,
  elapsed: Duration,
  /// pointer position in physical px while over the panel
  hover: Option<(f64, f64)>,
}

/// paints the chrome for `frame` and returns the rects it touched
///
/// the result is the same on a cleared canvas and on one holding an earlier
/// paint of the same geometry
fn paint(c: &mut Canvas, spec: &UiSpec, geom: &Geom, frame: &Frame) -> Vec<Rect> {
  let px = |logical: f64| geom.px(logical) as f32;
  // the digit counts whole seconds down to 1, like the terminal's
  let digit = frame.countdown_left.as_secs_f64().ceil() as u64;
  let mut damage = Vec::new();
  match &spec.mode {
    UiMode::Region { .. } | UiMode::Window { .. } => {
      let ring_color = match frame.phase {
        PHASE_COUNTDOWN => {
          let len = spec.countdown.max(1) as f32;
          let t = 1.0 - (frame.countdown_left.as_secs_f32() / len).min(1.0);
          palette::WHITE.lerp(palette::LIGHT_BLUE, t)
        }
        _ => palette::GREEN,
      };
      // whole pixels, unblended: the ring sits right against the crop
      for r in &geom.ring {
        c.set_rect(r.x, r.y, r.w, r.h, ring_color);
        damage.push(*r);
      }
      if let Some(panel) = &geom.panel {
        // the antialiased edges blend, so they need clear pixels under them
        // or each in-place redraw darkens the fringe
        c.clear_under(panel.area());
        let corner = px(5.0);
        c.rounded_rect(panel.area(), corner, palette::PANEL_OUTLINE);
        c.rounded_rect(panel.area().inset(1.0), corner - 1.0, palette::PANEL_BG);

        let (top, h) = (panel.y as f32, panel.h as f32);
        let text_w = px(TEXT_AREA_W).min(panel.w as f32);
        if frame.phase == PHASE_COUNTDOWN {
          // the digit alone, larger: it's the whole message
          let height = px(COUNTDOWN_DIGIT);
          let text = digit.to_string();
          let tx = panel.x as f32 + (text_w - c.text_width(&text, height)).max(0.0) / 2.0;
          let ty = top + (h - height) / 2.0;
          c.text(&text, tx.round(), ty.round(), height, palette::TEXT);
        } else {
          let elapsed = frame.elapsed;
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
          let height = px(TIMER_DIGIT);
          // the dot and readout center together left of the buttons. the dot pulses
          // at 1 Hz, sampled at the 10 Hz redraw tick
          let dot_r = px(3.0);
          let dot_gap = px(4.0);
          let total_w = 2.0 * dot_r + dot_gap + c.text_width(&text, height);
          let x0 = (panel.x as f32 + (text_w - total_w).max(0.0) / 2.0).round();
          let pulse = (elapsed.as_secs_f32() * std::f32::consts::TAU).sin() * 0.5 + 0.5;
          c.circle(
            x0 + dot_r,
            top + h / 2.0,
            dot_r,
            palette::PANEL_BG.lerp(palette::RED, 0.45 + 0.55 * pulse),
          );
          let ty = (top + (h - height) / 2.0).round();
          c.text(&text, x0 + 2.0 * dot_r + dot_gap, ty, height, palette::TEXT);
        }

        let hovered = |r: &Rect| frame.hover.is_some_and(|(px, py)| r.contains(px, py));
        let stop_color = if frame.phase == PHASE_RECORDING {
          palette::TEXT
        } else {
          // grayed during countdown: nothing to save yet
          palette::GRAY
        };
        let icon = px(10.0);
        for (rect, is_stop) in [(&geom.stop, true), (&geom.abort, false)] {
          if hovered(rect) {
            c.rounded_rect(rect.area(), px(4.0), palette::HOVER);
          }
          let ix = rect.x as f32 + (rect.w as f32 - icon) / 2.0;
          let iy = rect.y as f32 + (rect.h as f32 - icon) / 2.0;
          if is_stop {
            let square = Area {
              x: ix,
              y: iy,
              w: icon,
              h: icon,
            };
            c.rounded_rect(square, px(2.0), stop_color);
          } else {
            c.cross(ix, iy, icon, palette::RED);
          }
        }
        damage.push(*panel);
      }
    }
    UiMode::Fullscreen => {
      let ov = &geom.overlay;
      // the antialiased edges blend, as on the panel
      c.clear_under(ov.area());
      let corner = px(8.0);
      c.rounded_rect(ov.area(), corner, palette::PANEL_OUTLINE);
      c.rounded_rect(ov.area().inset(1.0), corner - 1.0, palette::PANEL_BG);
      let text = digit.to_string();
      let digit_h = px(OVERLAY_DIGIT);
      let hint_h = px(OVERLAY_HINT);
      let pad = px(8.0);
      let (x, w) = (ov.x as f32, ov.w as f32);
      let dx = x + (w - c.text_width(&text, digit_h)).max(0.0) / 2.0;
      let top = ov.y as f32 + pad;
      c.text(&text, dx.round(), top, digit_h, palette::TEXT);
      let hint = "CTRL-C TO STOP";
      let hx = x + (w - c.text_width(hint, hint_h)).max(0.0) / 2.0;
      c.text(hint, hx.round(), top + digit_h + pad, hint_h, palette::GRAY);
      damage.push(*ov);
    }
  }
  damage
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::ui::geom::build_geom;
  use yip_capture::OutputInfo;
  use yip_render::frames::Crop;

  fn spec(mode: UiMode) -> UiSpec {
    UiSpec {
      compositor: yip_capture::Compositor::Other,
      outputs: vec![OutputInfo {
        id: 0,
        name: Some("DP-1".into()),
        logical_x: 0,
        logical_y: 0,
        logical_width: 400,
        logical_height: 300,
        physical_width: 600,
        physical_height: 450,
      }],
      primary: 0,
      mode,
      countdown: 3,
    }
  }

  #[test]
  fn repainting_in_place_matches_a_fresh_paint() {
    let crop = Crop {
      x: 100,
      y: 100,
      w: 300,
      h: 200,
    };
    let frame = Frame {
      phase: PHASE_RECORDING,
      countdown_left: Duration::ZERO,
      elapsed: Duration::from_millis(1500),
      hover: None,
    };
    for (name, spec) in [
      ("region", spec(UiMode::Region { crop })),
      ("fullscreen", spec(UiMode::Fullscreen)),
    ] {
      // 1.5x without a viewport, so the edges are fractional and blend
      let geom = build_geom(&spec, 0, (400, 300), false);
      let (w, h) = geom.buffer_size;
      let paint_n = |n: usize| {
        let mut data = vec![0u8; (w * h * 4) as usize];
        let mut c = Canvas::new(&mut data, w as u32, h as u32, PixelOrder::Bgra, geom.ratio)
          .expect("the buffer fits its size");
        for _ in 0..n {
          paint(&mut c, &spec, &geom, &frame);
        }
        data
      };
      // assert_eq would dump both buffers
      assert!(
        paint_n(1) == paint_n(10),
        "{name} chrome drifts when repainted"
      );
    }
  }
}
