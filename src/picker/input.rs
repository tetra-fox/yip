use super::geom::Modifiers;

/// Backend-agnostic picker event. Each backend translates its native
/// pointer/keyboard events into this enum and feeds them to
/// [`super::app::handle_picker_input`]. See `picker/<backend>/` for the
/// translation; tinysnap's core picker logic only sees this enum.
///
/// CloseRequested / Resized / RedrawRequested aren't here: backends
/// handle surface lifecycle on their side (window close / configure /
/// resize) and the redraw loop is driven by `PickerState.dirty`, not by
/// per-frame redraw events. Add variants here only when a piece of input
/// needs to influence the cross-platform picker state machine.
pub(crate) enum PickerInput {
    /// Key press (we ignore releases; modifier state comes through
    /// [`Self::Modifiers`] separately, so we never need release timing).
    KeyPressed { key: PickerKey },
    PointerButton { button: PickerButton, pressed: bool },
    /// Position in **VD coords** (compositor logical pixels, virtual-desktop
    /// origin). Each backend translates from its native pointer coords
    /// (window-local) into VD coords before sending.
    PointerMoved { position: (f64, f64) },
    Modifiers { mods: Modifiers },
}

#[derive(Copy, Clone, PartialEq, Eq)]
pub(crate) enum PickerKey {
    Escape,
    /// Toggles window-mode (macOS-style: snap selection to whatever
    /// toplevel the cursor is over). No-op on backends that can't
    /// enumerate toplevels.
    Space,
    ArrowUp,
    ArrowDown,
    ArrowLeft,
    ArrowRight,
}

#[derive(Copy, Clone)]
pub(crate) enum PickerButton {
    Left,
}
