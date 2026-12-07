//! global hotkey backend for the resident daemon
//!
//! the resident daemon registers system-wide chords and fires the bound yip
//! request on press. this is a cross-platform seam: windows implements it
//! with RegisterHotKey. wayland has no client-side global-key protocol (the
//! compositor owns global keys), so `for_platform` returns None there and
//! users bind `yip ...` in their compositor config

use anyhow::Result;
use clap::Parser;

use crate::cli::Cli;

#[cfg(windows)]
mod windows;

/// a modifier + key chord
///
/// plain data so a future config parser (`ctrl+shift+3`) can build one
/// without going through a backend
pub(crate) struct Chord {
  pub ctrl: bool,
  pub shift: bool,
  pub alt: bool,
  /// the super / windows / meta key
  pub super_: bool,
  pub key: Key,
}

/// non-modifier key of a chord
///
/// only what the defaults need is modelled. widen this when rebinding lands
pub(crate) enum Key {
  Digit(u8),
}

/// what a chord runs on press
///
/// `Screenshot` carries the same [`Cli`] a client would have sent, so the
/// daemon serves it through the identical path
pub(crate) enum Action {
  Screenshot(Cli),
}

/// a chord bound to an action, with a label for logs
pub(crate) struct Binding {
  pub chord: Chord,
  pub action: Action,
  pub label: &'static str,
}

/// callback the daemon supplies to receive triggered actions
///
/// it is how a backend delivers a triggered action: the closure injects it
/// into the daemon's request loop
pub(crate) type ActionSink = Box<dyn Fn(&Action) + Send>;

/// platform global-hotkey backend
///
/// `run` registers `bindings` and blocks on the platform event loop,
/// calling `sink` on each press
pub(crate) trait HotkeyBackend: Send {
  fn run(self: Box<Self>, bindings: Vec<Binding>, sink: ActionSink) -> Result<()>;
}

/// returns this platform's hotkey backend, if the OS allows one
///
/// None where the OS owns global keys (wayland: bound in the compositor
/// instead)
// clippy sees only the windows cfg here, where it always returns Some. the
// None arm is live on every other target, so the Option is needed
#[allow(clippy::unnecessary_wraps)]
pub(crate) fn for_platform() -> Option<Box<dyn HotkeyBackend>> {
  #[cfg(windows)]
  {
    Some(Box::new(windows::WindowsHotkeys))
  }
  #[cfg(not(windows))]
  {
    None
  }
}

/// returns the built-in chords, ctrl+shift+3 and ctrl+shift+4
///
/// ctrl+shift+3 captures the whole desktop and ctrl+shift+4 an interactive
/// region, both to the clipboard, matching win+shift+s
// TODO: bind ctrl+shift+5 to interactive-region recording once the windows
// recorder has the picker and the daemon can record to a file
pub(crate) fn default_bindings() -> Vec<Binding> {
  vec![
    Binding {
      chord: chord(Key::Digit(3)),
      action: Action::Screenshot(Cli::parse_from([yip_capture::NAME, "-c"])),
      label: "ctrl+shift+3 full desktop -> clipboard",
    },
    Binding {
      chord: chord(Key::Digit(4)),
      action: Action::Screenshot(Cli::parse_from([yip_capture::NAME, "-i", "-c"])),
      label: "ctrl+shift+4 region -> clipboard",
    },
  ]
}

/// builds the `ctrl+shift+<key>` chord the defaults share
const fn chord(key: Key) -> Chord {
  Chord {
    ctrl: true,
    shift: true,
    alt: false,
    super_: false,
    key,
  }
}
