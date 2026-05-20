use super::geom::Modifiers;

/// backend-agnostic picker event. each backend translates its native
/// pointer/keyboard events into this and feeds [`super::app::handle_picker_input`].
///
/// no surface-lifecycle variants (close / configure / resize) -- backends
/// handle those internally. the redraw loop is driven by `PickerState.dirty`
pub(crate) enum PickerInput {
    /// key releases are ignored -- modifier state comes through `Modifiers`
    KeyPressed {
        key: PickerKey,
    },
    PointerButton {
        button: PickerButton,
        pressed: bool,
    },
    /// position in **VD coords** (compositor logical pixels). backends
    /// translate from native window-local coords before sending
    PointerMoved {
        position: (f64, f64),
    },
    /// vertical mouse-wheel / touchpad scroll, in *logical steps* (one
    /// per wheel notch). positive = scroll up (zoom in), negative =
    /// scroll down (zoom out). backends sign-normalize before sending
    PointerScroll {
        delta_steps: i32,
    },
    Modifiers {
        mods: Modifiers,
    },
}

#[derive(Copy, Clone, PartialEq, Eq)]
pub(crate) enum PickerKey {
    Escape,
    /// toggles window-mode (macOS-style snap to hovered toplevel).
    /// No-op on backends that can't enumerate toplevels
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
