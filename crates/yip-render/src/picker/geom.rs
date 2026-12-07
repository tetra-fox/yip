use yip_capture::OutputCapture;

pub(super) struct LocalSelection {
  pub(super) min_uv: (f32, f32),
  pub(super) max_uv: (f32, f32),
  pub(super) edges_mask: u32,
}

/// modifier-key state. each backend populates this from its native
/// keyboard-modifier events and feeds it through
/// [`super::input::PickerInput::Modifiers`]
#[derive(Copy, Clone, Default, PartialEq)]
pub(crate) struct Modifiers {
  pub(crate) shift: bool,
  pub(crate) ctrl: bool,
  pub(crate) alt: bool,
}

/// resolve the selection rect's two corners from `drag_start` (mouse-down)
/// and `drag_raw_end` (current cursor, VD coords) under the modifiers:
///
/// - default: the two points are the corners
/// - `shift`: 1:1 square, the longer axis sets the side length
/// - `alt`: from center, `drag_start` is the center and the cursor delta
///   is the half-extent
/// - `shift + alt`: centered square
///
/// `ctrl` (translate) is applied upstream. `bounds` is `(min_x, min_y,
/// max_x, max_y)` and must contain `drag_start`. the rect shrinks to fit it,
/// a square staying square. returned corners are unordered; the caller
/// takes min/max
pub(crate) fn selection_corners(
  drag_start: (f64, f64),
  drag_raw_end: (f64, f64),
  mods: Modifiers,
  bounds: (f64, f64, f64, f64),
) -> ((f64, f64), (f64, f64)) {
  let mut dx = drag_raw_end.0 - drag_start.0;
  let mut dy = drag_raw_end.1 - drag_start.1;

  if mods.shift {
    // larger-magnitude axis wins; the other matches its length.
    // signum_or_one falls back to +1 on a zero axis so a pure
    // single-axis drag still gets a nonzero-extent square
    let signum_or_one = |v: f64| if v == 0.0 { 1.0 } else { v.signum() };
    let abs_dx = dx.abs();
    let abs_dy = dy.abs();
    if abs_dx >= abs_dy {
      dy = signum_or_one(dy) * abs_dx;
    } else {
      dx = signum_or_one(dx) * abs_dy;
    }
  }

  // room from the anchor to the bounds on the side the rect grows toward.
  // alt grows both ways, so the nearer side limits it
  let (min_x, min_y, max_x, max_y) = bounds;
  let room = |d: f64, lo: f64, hi: f64| {
    if mods.alt {
      lo.min(hi)
    } else if d < 0.0 {
      lo
    } else {
      hi
    }
  };
  let room_x = room(dx, drag_start.0 - min_x, max_x - drag_start.0);
  let room_y = room(dy, drag_start.1 - min_y, max_y - drag_start.1);
  if mods.shift {
    let side = dx.abs().min(room_x).min(room_y);
    dx = dx.signum() * side;
    dy = dy.signum() * side;
  } else {
    dx = dx.clamp(-room_x, room_x);
    dy = dy.clamp(-room_y, room_y);
  }

  if mods.alt {
    (
      (drag_start.0 - dx, drag_start.1 - dy),
      (drag_start.0 + dx, drag_start.1 + dy),
    )
  } else {
    (drag_start, (drag_start.0 + dx, drag_start.1 + dy))
  }
}

pub(super) fn local_uv_for_selection(
  corner_a: (f64, f64),
  corner_b: (f64, f64),
  placement: &OutputCapture,
) -> Option<LocalSelection> {
  let sel_min_x = corner_a.0.min(corner_b.0);
  let sel_min_y = corner_a.1.min(corner_b.1);
  let sel_max_x = corner_a.0.max(corner_b.0);
  let sel_max_y = corner_a.1.max(corner_b.1);

  let (mon_x, mon_y, mon_w, mon_h) = placement.logical_rect();

  let lo_x = (sel_min_x - mon_x).max(0.0);
  let lo_y = (sel_min_y - mon_y).max(0.0);
  let hi_x = (sel_max_x - mon_x).min(mon_w);
  let hi_y = (sel_max_y - mon_y).min(mon_h);

  if hi_x <= lo_x || hi_y <= lo_y {
    return None;
  }

  // a side is a real rect edge for this monitor only if the unclamped
  // selection starts/ends within the monitor's bounds; otherwise it's
  // clipped at the boundary and would duplicate against the neighbour's
  // matching side
  let mut edges = 0u32;
  if sel_min_x >= mon_x {
    edges |= 1;
  }
  if sel_max_x <= mon_x + mon_w {
    edges |= 2;
  }
  if sel_min_y >= mon_y {
    edges |= 4;
  }
  if sel_max_y <= mon_y + mon_h {
    edges |= 8;
  }

  Some(LocalSelection {
    min_uv: ((lo_x / mon_w) as f32, (lo_y / mon_h) as f32),
    max_uv: ((hi_x / mon_w) as f32, (hi_y / mon_h) as f32),
    edges_mask: edges,
  })
}

#[cfg(test)]
mod tests {
  use super::*;

  const NONE: Modifiers = Modifiers {
    shift: false,
    ctrl: false,
    alt: false,
  };
  const SHIFT: Modifiers = Modifiers {
    shift: true,
    ctrl: false,
    alt: false,
  };
  const ALT: Modifiers = Modifiers {
    shift: false,
    ctrl: false,
    alt: true,
  };
  const SHIFT_ALT: Modifiers = Modifiers {
    shift: true,
    ctrl: false,
    alt: true,
  };
  const DESKTOP: (f64, f64, f64, f64) = (-10_000.0, -10_000.0, 10_000.0, 10_000.0);

  #[test]
  fn selection_corners_basic_no_mods() {
    let (a, b) = selection_corners((100.0, 100.0), (300.0, 250.0), NONE, DESKTOP);
    assert_eq!(a, (100.0, 100.0));
    assert_eq!(b, (300.0, 250.0));
  }

  #[test]
  fn selection_corners_shift_dominant_x_makes_square() {
    // dx=200, dy=100 -> y extends to match x (200), direction preserved
    let (a, b) = selection_corners((100.0, 100.0), (300.0, 200.0), SHIFT, DESKTOP);
    assert_eq!(a, (100.0, 100.0));
    assert_eq!(b, (300.0, 300.0));
  }

  #[test]
  fn selection_corners_shift_dominant_y_makes_square() {
    // dx=100, dy=300 -> x extends to match y (300)
    let (a, b) = selection_corners((100.0, 100.0), (200.0, 400.0), SHIFT, DESKTOP);
    assert_eq!(a, (100.0, 100.0));
    assert_eq!(b, (400.0, 400.0));
  }

  #[test]
  fn selection_corners_shift_zero_axis_doesnt_collapse() {
    // pure horizontal drag + shift: signum_or_one fallback ensures dy != 0
    // so the resulting square has nonzero height
    let (a, b) = selection_corners((100.0, 100.0), (300.0, 100.0), SHIFT, DESKTOP);
    assert_eq!(a, (100.0, 100.0));
    assert_eq!(b, (300.0, 300.0));
  }

  #[test]
  fn selection_corners_alt_extends_from_center() {
    // alt treats drag_start as center; delta becomes half-extent
    let (a, b) = selection_corners((100.0, 100.0), (200.0, 200.0), ALT, DESKTOP);
    assert_eq!(a, (0.0, 0.0));
    assert_eq!(b, (200.0, 200.0));
  }

  #[test]
  fn selection_corners_shift_plus_alt_centered_square() {
    // dx=100, dy=50 -> shift makes both 100, then alt centers
    let (a, b) = selection_corners((200.0, 200.0), (300.0, 250.0), SHIFT_ALT, DESKTOP);
    assert_eq!(a, (100.0, 100.0));
    assert_eq!(b, (300.0, 300.0));
  }

  #[test]
  fn selection_corners_shift_preserves_direction_signs() {
    // drag up-left: signs of dx, dy stay negative in the resulting square
    let (a, b) = selection_corners((300.0, 300.0), (100.0, 200.0), SHIFT, DESKTOP);
    assert_eq!(a, (300.0, 300.0));
    assert_eq!(b, (100.0, 100.0));
  }

  #[test]
  fn selection_corners_alt_stays_in_bounds() {
    // anchor 100 from the left edge, cursor 400 right: mirroring the full
    // 400 would cross the edge, so both sides shrink to 100
    let bounds = (0.0, 0.0, 1920.0, 1080.0);
    let (a, b) = selection_corners((100.0, 300.0), (500.0, 700.0), ALT, bounds);
    assert_eq!(a, (0.0, 0.0));
    assert_eq!(b, (200.0, 600.0));
  }

  #[test]
  fn selection_corners_shift_square_stays_in_bounds() {
    // dy=400 would stretch dx to 400 past the right edge at 1920. the
    // square shrinks to the 120 of room on x
    let bounds = (0.0, 0.0, 1920.0, 1080.0);
    let (a, b) = selection_corners((1800.0, 500.0), (1900.0, 900.0), SHIFT, bounds);
    assert_eq!(a, (1800.0, 500.0));
    assert_eq!(b, (1920.0, 620.0));
  }

  #[test]
  fn selection_corners_shift_alt_square_stays_in_bounds() {
    let bounds = (0.0, 0.0, 1920.0, 1080.0);
    let (a, b) = selection_corners((50.0, 500.0), (250.0, 600.0), SHIFT_ALT, bounds);
    assert_eq!(a, (0.0, 450.0));
    assert_eq!(b, (100.0, 550.0));
  }

  #[test]
  fn selection_corners_cursor_past_bounds_clamps() {
    let bounds = (0.0, 0.0, 1920.0, 1080.0);
    let (a, b) = selection_corners((100.0, 100.0), (2500.0, -40.0), NONE, bounds);
    assert_eq!(a, (100.0, 100.0));
    assert_eq!(b, (1920.0, 0.0));
  }

  #[test]
  fn local_uv_fully_inside_monitor_all_edges() {
    let mon = OutputCapture::for_test(100, 100, 1920, 1080, 1.0);
    let sel = local_uv_for_selection((200.0, 200.0), (500.0, 500.0), &mon).unwrap();
    // every side of the selection lies inside the monitor's rect, so
    // every edge bit is set
    assert_eq!(sel.edges_mask, 0b1111);
    assert!((sel.min_uv.0 - 100.0 / 1920.0).abs() < 1e-6);
    assert!((sel.max_uv.0 - 400.0 / 1920.0).abs() < 1e-6);
  }

  #[test]
  fn local_uv_clipped_left_loses_left_edge() {
    let mon = OutputCapture::for_test(100, 100, 1920, 1080, 1.0);
    // sel starts to the left of the monitor; left edge is a monitor seam
    let sel = local_uv_for_selection((-100.0, 200.0), (500.0, 500.0), &mon).unwrap();
    // bit 0 (left) not set; others set
    assert_eq!(sel.edges_mask, 0b1110);
    assert_eq!(sel.min_uv.0, 0.0);
  }

  #[test]
  fn local_uv_clipped_right_loses_right_edge() {
    let mon = OutputCapture::for_test(100, 100, 1920, 1080, 1.0);
    let sel = local_uv_for_selection((200.0, 200.0), (3000.0, 500.0), &mon).unwrap();
    assert_eq!(sel.edges_mask, 0b1101);
    assert_eq!(sel.max_uv.0, 1.0);
  }

  #[test]
  fn local_uv_clipped_top_loses_top_edge() {
    let mon = OutputCapture::for_test(100, 100, 1920, 1080, 1.0);
    let sel = local_uv_for_selection((200.0, -100.0), (500.0, 500.0), &mon).unwrap();
    assert_eq!(sel.edges_mask, 0b1011);
    assert_eq!(sel.min_uv.1, 0.0);
  }

  #[test]
  fn local_uv_clipped_bottom_loses_bottom_edge() {
    let mon = OutputCapture::for_test(100, 100, 1920, 1080, 1.0);
    let sel = local_uv_for_selection((200.0, 200.0), (500.0, 2000.0), &mon).unwrap();
    assert_eq!(sel.edges_mask, 0b0111);
    assert_eq!(sel.max_uv.1, 1.0);
  }

  #[test]
  fn local_uv_outside_monitor_returns_none() {
    let mon = OutputCapture::for_test(0, 0, 1920, 1080, 1.0);
    assert!(local_uv_for_selection((-500.0, -500.0), (-100.0, -100.0), &mon).is_none());
  }

  #[test]
  fn local_uv_touching_edge_returns_none() {
    // sel's right edge exactly meets monitor's left edge; zero overlap area
    let mon = OutputCapture::for_test(0, 0, 1920, 1080, 1.0);
    assert!(local_uv_for_selection((-500.0, 200.0), (0.0, 500.0), &mon).is_none());
  }
}
