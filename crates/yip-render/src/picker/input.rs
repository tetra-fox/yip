use super::geom::Modifiers;

/// backend-agnostic picker event
///
/// each backend translates its native pointer/keyboard events into this and
/// feeds [`super::app::handle_picker_input`]. no surface-lifecycle variants
/// (close/configure/resize). backends handle those internally
pub(crate) enum PickerInput {
  /// key releases are ignored. modifier state comes via `Modifiers`
  KeyPressed {
    key: PickerKey,
    /// whether this is auto-repeat from a key still held
    repeat: bool,
  },
  PointerButton {
    button: PickerButton,
    pressed: bool,
  },
  /// pointer position in VD coords
  ///
  /// backends translate from native window-local coords before sending
  PointerMoved {
    position: (f64, f64),
  },
  /// vertical wheel or touchpad scroll, in logical steps
  ///
  /// one step per wheel notch. positive = scroll up (zoom in), negative =
  /// scroll down (zoom out). backends sign-normalize before sending
  PointerScroll {
    delta_steps: i32,
  },
  Modifiers {
    mods: Modifiers,
  },
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) enum PickerKey {
  Escape,
  /// window-mode toggle (macOS-style snap to the hovered toplevel)
  ///
  /// with no toplevels to snap to it snaps to the monitor under the cursor
  Space,
  ArrowUp,
  ArrowDown,
  ArrowLeft,
  ArrowRight,
  /// toggles the tooltip + magnifier overlay
  Tab,
}

impl PickerKey {
  /// whether holding the key keeps acting
  ///
  /// only the arrow nudge does. the others toggle or back out, and a held
  /// one would flip its state on every repeat
  pub(crate) const fn repeats(self) -> bool {
    matches!(
      self,
      Self::ArrowUp | Self::ArrowDown | Self::ArrowLeft | Self::ArrowRight
    )
  }
}

#[derive(Copy, Clone)]
pub(crate) enum PickerButton {
  Left,
}

/// whole scroll steps from high-resolution wheel deltas
///
/// wayland's `value120` and win32's `WHEEL_DELTA` both count 120 per
/// notch, and high-resolution wheels and touchpads send fractions of that
#[derive(Default)]
pub(crate) struct WheelSteps {
  /// the part of a notch not yet emitted, in (-120, 120)
  remainder: i32,
}

impl WheelSteps {
  const PER_NOTCH: i32 = 120;

  /// adds one event's delta and returns the whole steps it completes
  ///
  /// `delta_120` is positive for scroll up
  pub(crate) const fn push(&mut self, delta_120: i32) -> i32 {
    let total = self.remainder.saturating_add(delta_120);
    self.remainder = total % Self::PER_NOTCH;
    total / Self::PER_NOTCH
  }

  #[cfg_attr(
    all(not(target_os = "linux"), not(test)),
    expect(dead_code, reason = "only wayland reports pointer leave")
  )]
  pub(crate) const fn reset(&mut self) {
    self.remainder = 0;
  }
}

#[cfg(test)]
mod tests {
  use super::WheelSteps;

  #[test]
  fn partial_notches_add_up_to_a_step() {
    let mut wheel = WheelSteps::default();
    assert_eq!(wheel.push(30), 0);
    assert_eq!(wheel.push(30), 0);
    assert_eq!(wheel.push(30), 0);
    assert_eq!(wheel.push(30), 1);
    assert_eq!(wheel.push(-60), 0);
    assert_eq!(wheel.push(-60), -1);
  }

  #[test]
  fn whole_notches_keep_the_remainder() {
    let mut wheel = WheelSteps::default();
    assert_eq!(wheel.push(250), 2);
    assert_eq!(wheel.push(110), 1);
  }

  #[test]
  fn reset_drops_the_remainder() {
    let mut wheel = WheelSteps::default();
    assert_eq!(wheel.push(90), 0);
    wheel.reset();
    assert_eq!(wheel.push(90), 0);
  }
}
