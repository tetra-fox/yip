//! chrome geometry in physical pixels: ring, panel and overlay rects

use yip_render::overlay::integer_buffer_scale;
use yip_render::ui::Area;

use super::{UiMode, UiSpec};
use yip_capture::OutputInfo;

// ui element sizes in logical units so apparent size holds across
// display densities. `Geom::px` scales them to physical
const PANEL_W: f64 = 148.0;
const PANEL_H: f64 = 32.0;
/// gap between the ring and the panel
const PANEL_GAP: f64 = 6.0;
/// the stop button inside the panel
const STOP_RECT: yip_capture::Rect = yip_capture::Rect::from_xywh(88.0, 4.0, 26.0, 24.0);
/// width of the readout area left of the buttons
pub(super) const TEXT_AREA_W: f64 = STOP_RECT.min_x;
/// the abort button inside the panel
const ABORT_RECT: yip_capture::Rect = yip_capture::Rect::from_xywh(118.0, 4.0, 26.0, 24.0);
const OVERLAY_W: f64 = 260.0;
const OVERLAY_H: f64 = 104.0;
// text sizes are digit heights
pub(super) const COUNTDOWN_DIGIT: f64 = 21.0;
pub(super) const TIMER_DIGIT: f64 = 14.0;
pub(super) const OVERLAY_DIGIT: f64 = 56.0;
pub(super) const OVERLAY_HINT: f64 = 14.0;

/// a rectangle in physical pixels, possibly past the output's edges
///
/// the origin is signed since windows can hang off any screen edge.
/// drawing clips
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) struct Rect {
  pub x: i32,
  pub y: i32,
  pub w: u32,
  pub h: u32,
}

impl Rect {
  const ZERO: Self = Self {
    x: 0,
    y: 0,
    w: 0,
    h: 0,
  };

  pub(super) const fn area(&self) -> Area {
    Area {
      x: self.x as f32,
      y: self.y as f32,
      w: self.w as f32,
      h: self.h as f32,
    }
  }

  pub(super) const fn contains(&self, px: f64, py: f64) -> bool {
    px >= self.x as f64
      && px < (self.x + self.w as i32) as f64
      && py >= self.y as f64
      && py < (self.y + self.h as i32) as f64
  }
}

/// chrome geometry in physical pixels
///
/// built on each configure of the surface, whose logical size gives the
/// physical-per-logical ratio that sizes ui elements. window following moves
/// the ring and panel
pub(super) struct Geom {
  /// physical px per logical px, for element sizes and pointer positions
  pub(super) scale: f64,
  /// wl_surface buffer scale: 1 with a viewport, else the integer scale
  pub(super) buffer_scale: u32,
  /// buffer size in buffer px
  pub(super) buffer_size: (i32, i32),
  /// buffer px per physical px: 1.0 with a viewport, else at least 1.0
  pub(super) ratio: f64,
  /// ring line thickness
  pub(super) border: u32,
  /// space between the target and the ring
  ///
  /// zero with a viewport, where buffer pixels are hardware pixels and nothing
  /// can bleed. one border width on the fallback, where the compositor's
  /// downsampling can smear a fraction of the line into the neighboring
  /// physical pixel
  pub(super) gap: u32,
  pub(super) ring: Vec<Rect>,
  pub(super) panel: Option<Rect>,
  pub(super) stop: Rect,
  pub(super) abort: Rect,
  pub(super) overlay: Rect,
}

pub(super) fn build_geom(spec: &UiSpec, out_idx: usize, logical: (u32, u32), exact: bool) -> Geom {
  let out = &spec.outputs[out_idx];
  let (out_w, out_h) = (out.physical_width as i32, out.physical_height as i32);
  let scale = f64::from(out.physical_width) / f64::from(logical.0.max(1));
  let buffer_scale = if exact {
    1
  } else {
    integer_buffer_scale(out.physical_width, logical.0)
  };
  // a viewport maps a native-resolution buffer onto the surface. without
  // one the buffer is the logical size at the integer scale
  let (buffer_w, buffer_h) = if exact {
    (out.physical_width, out.physical_height)
  } else {
    (
      logical.0.max(1) * buffer_scale,
      logical.1.max(1) * buffer_scale,
    )
  };
  let ratio = f64::from(buffer_w) / f64::from(out.physical_width);
  let border = to_phys(1.0, scale);
  let (ow, oh) = (to_phys(OVERLAY_W, scale), to_phys(OVERLAY_H, scale));
  let mut geom = Geom {
    scale,
    buffer_scale,
    buffer_size: (buffer_w as i32, buffer_h as i32),
    ratio,
    border,
    gap: if exact { 0 } else { border },
    ring: Vec::new(),
    panel: None,
    stop: Rect::ZERO,
    abort: Rect::ZERO,
    overlay: Rect {
      x: (out_w - ow as i32) / 2,
      y: (out_h - oh as i32) / 2,
      w: ow,
      h: oh,
    },
  };
  let target = match &spec.mode {
    UiMode::Region { crop } => Some(Rect {
      x: crop.x as i32,
      y: crop.y as i32,
      w: crop.w,
      h: crop.h,
    }),
    UiMode::Window { rect, .. } => Some(*rect),
    UiMode::Fullscreen => None,
  };
  if let Some(target) = target {
    let allow_overlap = matches!(spec.mode, UiMode::Window { .. });
    geom.ring = geom.ring_around(&target);
    geom.panel = geom.panel_for(&target, out_w, out_h, allow_overlap);
    (geom.stop, geom.abort) = geom.buttons(geom.panel.as_ref());
  }
  geom
}

/// converts a logical length to physical px, at least one
///
/// the floor keeps a hairline visible at any scale
fn to_phys(logical: f64, scale: f64) -> u32 {
  ((logical * scale).round() as u32).max(1)
}

impl Geom {
  pub(super) fn px(&self, logical: f64) -> u32 {
    to_phys(logical, self.scale)
  }

  /// returns the ring's four strips around `target`, corners included
  fn ring_around(&self, target: &Rect) -> Vec<Rect> {
    let (border, gap) = (self.border, self.gap);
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

  /// places the panel for `target`: below it right-aligned, else above
  ///
  /// with no room on either side, `allow_overlap` (window recording, where the
  /// capture is the window's own buffer) puts the panel inside the target's
  /// bottom-right corner. without it (region recording, where the panel would
  /// be in the frames) the result is `None`. the panel always stays within the
  /// output
  fn panel_for(&self, target: &Rect, out_w: i32, out_h: i32, allow_overlap: bool) -> Option<Rect> {
    let (cx, cy) = (target.x, target.y);
    // clear of the ring's outer edge
    let off = (self.gap + self.border) as i32;
    let (pw, ph) = (self.px(PANEL_W), self.px(PANEL_H));
    let gap = self.px(PANEL_GAP) as i32;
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

  /// moves the ring and panel to a followed window's rect on `out`
  ///
  /// returns the rects they left, or `None` when nothing moved
  pub(super) fn follow(&mut self, window: &Rect, out: &OutputInfo) -> Option<Vec<Rect>> {
    let (out_w, out_h) = (out.physical_width as i32, out.physical_height as i32);
    // window mode by definition here. overlap is safe
    let panel = self.panel_for(window, out_w, out_h, true);
    let ring = self.ring_around(window);
    if panel == self.panel && ring == self.ring {
      return None;
    }
    (self.stop, self.abort) = self.buttons(panel.as_ref());
    let mut vacated = std::mem::replace(&mut self.ring, ring);
    vacated.extend(std::mem::replace(&mut self.panel, panel));
    Some(vacated)
  }

  /// returns the stop and abort hit boxes inside `panel`
  ///
  /// both are empty without a panel
  fn buttons(&self, panel: Option<&Rect>) -> (Rect, Rect) {
    let button = |r: yip_capture::Rect| {
      panel.map_or(Rect::ZERO, |p| Rect {
        x: p.x + self.px(r.min_x) as i32,
        y: p.y + self.px(r.min_y) as i32,
        w: self.px(r.width()),
        h: self.px(r.height()),
      })
    };
    (button(STOP_RECT), button(ABORT_RECT))
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  fn window_spec(rect: Rect) -> UiSpec {
    UiSpec {
      compositor: yip_capture::Compositor::Other,
      outputs: vec![OutputInfo {
        id: 0,
        name: Some("DP-1".into()),
        logical_x: 0,
        logical_y: 0,
        logical_width: 2560,
        logical_height: 1440,
        physical_width: 3840,
        physical_height: 2160,
      }],
      primary: 0,
      mode: UiMode::Window {
        rect,
        handle: yip_capture::WindowHandle::Kwin {
          uuid: "window".into(),
        },
      },
      countdown: 3,
    }
  }

  #[test]
  fn buffer_is_native_with_a_viewport_and_integer_scaled_without() {
    let spec = window_spec(Rect::ZERO);
    let exact = build_geom(&spec, 0, (2560, 1440), true);
    assert_eq!(exact.buffer_size, (3840, 2160));
    let fallback = build_geom(&spec, 0, (2560, 1440), false);
    assert_eq!(fallback.buffer_size, (5120, 2880));
  }

  #[test]
  fn fallback_buffer_scales_each_logical_side() {
    // 1504x1003 logical is not the output's aspect ratio. the buffer covers
    // the logical size at the buffer scale. 2005 rows would not divide by the
    // scale of 2, which fails the commit
    let mut spec = window_spec(Rect::ZERO);
    spec.outputs[0].physical_width = 2256;
    spec.outputs[0].physical_height = 1504;
    let geom = build_geom(&spec, 0, (1504, 1003), false);
    assert_eq!(geom.buffer_scale, 2);
    assert_eq!(geom.buffer_size, (3008, 2006));
  }

  #[test]
  fn follow_keeps_the_configured_chrome_for_a_still_window() {
    let rect = Rect {
      x: 300,
      y: 200,
      w: 1200,
      h: 800,
    };
    let spec = window_spec(rect);
    for exact in [true, false] {
      let mut geom = build_geom(&spec, 0, (2560, 1440), exact);
      assert_eq!(geom.follow(&rect, &spec.outputs[0]), None, "exact {exact}");
    }
  }
}
