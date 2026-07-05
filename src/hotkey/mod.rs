//! global hotkey backend. the resident daemon registers system-wide chords
//! and fires the bound yip request on press. this is a cross-platform seam:
//! windows implements it with RegisterHotKey; wayland has no client-side
//! global-key protocol (the compositor owns global keys), so `for_platform`
//! returns None there and users bind `yip ...` in their compositor config

use anyhow::Result;
use clap::Parser;

use crate::cli::Cli;

#[cfg(windows)]
mod windows;

/// a modifier + key chord. plain data so a future config parser
/// (`ctrl+shift+3`) can build one without going through a backend
pub(crate) struct Chord {
    pub ctrl: bool,
    pub shift: bool,
    pub alt: bool,
    /// the super / windows / meta key
    pub super_: bool,
    pub key: Key,
}

/// the non-modifier key of a chord. only what the defaults need is modelled;
/// widen this when rebinding lands
pub(crate) enum Key {
    Digit(u8),
}

/// what a chord runs on press. `Screenshot` carries the same [`Cli`] a
/// client would have sent, so the daemon serves it through the identical
/// path. an interactive-region `Record` variant slots in here once
/// recording reaches windows (see [`default_bindings`])
pub(crate) enum Action {
    Screenshot(Cli),
}

/// a chord bound to an action, with a label for logs
pub(crate) struct Binding {
    pub chord: Chord,
    pub action: Action,
    pub label: &'static str,
}

/// how a backend delivers a triggered action: the daemon supplies a closure
/// that injects it into its request loop
pub(crate) type ActionSink = Box<dyn Fn(&Action) + Send>;

/// the platform global-hotkey backend. `run` registers `bindings` and blocks
/// on the platform event loop, calling `sink` on each press
pub(crate) trait HotkeyBackend: Send {
    fn run(self: Box<Self>, bindings: Vec<Binding>, sink: ActionSink) -> Result<()>;
}

/// the backend for this platform, or None where the OS owns global keys
/// (wayland: bound in the compositor instead)
// clippy sees only the windows cfg here, where it always returns Some; the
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

/// the built-in chords: ctrl+shift+3 whole desktop, ctrl+shift+4 interactive
/// region, both to the clipboard (yip's hotkey identity, matching
/// win+shift+s). a future config file overrides these.
///
/// ctrl+shift+5 -> interactive-region recording is the intended third
/// binding; it waits on the rec feature reaching windows and the daemon
/// gaining a recording path (video also needs a file destination, since it
/// can't go to the clipboard). when that lands, add a `Record` action here
pub(crate) fn default_bindings() -> Vec<Binding> {
    vec![
        Binding {
            chord: chord(Key::Digit(3)),
            action: Action::Screenshot(Cli::parse_from([crate::NAME, "-c"])),
            label: "ctrl+shift+3 full desktop -> clipboard",
        },
        Binding {
            chord: chord(Key::Digit(4)),
            action: Action::Screenshot(Cli::parse_from([crate::NAME, "-i", "-c"])),
            label: "ctrl+shift+4 region -> clipboard",
        },
    ]
}

/// ctrl+shift+<key>, the shared shape of the defaults
const fn chord(key: Key) -> Chord {
    Chord {
        ctrl: true,
        shift: true,
        alt: false,
        super_: false,
        key,
    }
}
