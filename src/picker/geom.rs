use crate::capture::OutputCapture;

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

/// resolve the two corners of the selection rect from `drag_start` (where the
/// user pressed mouse-down) and `drag_raw_end` (the cursor's current position
/// in VD coords) under the active modifiers:
///
/// - default: `drag_start` is one corner, `drag_raw_end` is the other.
/// - `shift`: 1:1 square - the longer axis sets the side length.
/// - `alt`  : from center - `drag_start` is the rect's center; the cursor
///   delta is the half-extent, so dragging out in one direction also expands
///   the opposite direction.
/// - `shift + alt`: centered square.
///
/// `ctrl` (translate) is applied upstream before this is called.
///
/// Returned corners are arbitrary (caller takes min/max), so consumers like
/// [`local_uv_for_selection`] don't need to know about modifiers
pub(crate) fn selection_corners(
    drag_start: (f64, f64),
    drag_raw_end: (f64, f64),
    mods: Modifiers,
) -> ((f64, f64), (f64, f64)) {
    let mut dx = drag_raw_end.0 - drag_start.0;
    let mut dy = drag_raw_end.1 - drag_start.1;

    if mods.shift {
        // axis-of-larger-magnitude wins; the other axis matches its length.
        // signum_or_one keeps a sensible direction when the user drags purely
        // along one axis (zero on the other) - fall back to +1 instead of 0
        // so the square has nonzero extent on both sides
        let signum_or_one = |v: f64| if v == 0.0 { 1.0 } else { v.signum() };
        let abs_dx = dx.abs();
        let abs_dy = dy.abs();
        if abs_dx >= abs_dy {
            dy = signum_or_one(dy) * abs_dx;
        } else {
            dx = signum_or_one(dx) * abs_dy;
        }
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

    // a side is a "real" rect edge for this monitor only if the unclamped
    // selection actually starts/ends within this monitor's bounds. otherwise
    // it's clipped at the monitor boundary and would visually duplicate
    // against the neighbouring monitor's matching side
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

    #[test]
    fn selection_corners_basic_no_mods() {
        let (a, b) = selection_corners((100.0, 100.0), (300.0, 250.0), NONE);
        assert_eq!(a, (100.0, 100.0));
        assert_eq!(b, (300.0, 250.0));
    }

    #[test]
    fn selection_corners_shift_dominant_x_makes_square() {
        // dx=200, dy=100 -> y extends to match x (200), direction preserved
        let (a, b) = selection_corners((100.0, 100.0), (300.0, 200.0), SHIFT);
        assert_eq!(a, (100.0, 100.0));
        assert_eq!(b, (300.0, 300.0));
    }

    #[test]
    fn selection_corners_shift_dominant_y_makes_square() {
        // dx=100, dy=300 -> x extends to match y (300)
        let (a, b) = selection_corners((100.0, 100.0), (200.0, 400.0), SHIFT);
        assert_eq!(a, (100.0, 100.0));
        assert_eq!(b, (400.0, 400.0));
    }

    #[test]
    fn selection_corners_shift_zero_axis_doesnt_collapse() {
        // pure horizontal drag + shift: signum_or_one fallback ensures dy != 0
        // so the resulting square has nonzero height
        let (a, b) = selection_corners((100.0, 100.0), (300.0, 100.0), SHIFT);
        assert_eq!(a, (100.0, 100.0));
        assert_eq!(b, (300.0, 300.0));
    }

    #[test]
    fn selection_corners_alt_extends_from_center() {
        // alt treats drag_start as center; delta becomes half-extent
        let (a, b) = selection_corners((100.0, 100.0), (200.0, 200.0), ALT);
        assert_eq!(a, (0.0, 0.0));
        assert_eq!(b, (200.0, 200.0));
    }

    #[test]
    fn selection_corners_shift_plus_alt_centered_square() {
        // dx=100, dy=50 -> shift makes both 100, then alt centers
        let (a, b) = selection_corners((200.0, 200.0), (300.0, 250.0), SHIFT_ALT);
        assert_eq!(a, (100.0, 100.0));
        assert_eq!(b, (300.0, 300.0));
    }

    #[test]
    fn selection_corners_shift_preserves_direction_signs() {
        // drag up-left: signs of dx, dy stay negative in the resulting square
        let (a, b) = selection_corners((300.0, 300.0), (100.0, 200.0), SHIFT);
        assert_eq!(a, (300.0, 300.0));
        assert_eq!(b, (100.0, 100.0));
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
