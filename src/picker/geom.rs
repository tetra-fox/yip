use crate::capture::OutputCapture;

pub(super) struct LocalSelection {
    pub(super) min_uv: (f32, f32),
    pub(super) max_uv: (f32, f32),
    pub(super) edges_mask: u32,
}

/// modifier-key state. Each backend populates this from its native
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
