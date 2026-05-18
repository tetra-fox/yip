//! Backend-agnostic enumeration of the user's application windows
//! (toplevels). Used by the picker's window-mode: press Space to snap the
//! selection to whatever window the cursor is over.
//!
//! There's no portable wayland protocol for window bounds, so each backend
//! has to glue to its compositor (or, eventually, to the host OS). The
//! shared types here define the lowest-common-denominator shape:
//! everything else is a backend impl.
//!
//! - Linux/Wayland → [`super::wayland::toplevels`] (Hyprland IPC today; Sway
//!   / KDE later).
//! - Windows OS → `picker/windows/toplevels.rs` (planned: `EnumWindows` +
//!   `GetWindowRect`).

use anyhow::Result;

/// One application window's on-screen footprint, in compositor VD (logical)
/// coords — the same space the picker uses for hit-tests and the same space
/// xdg-output reports monitor positions in. Backends are responsible for
/// converting from their native coord system before yielding `WindowRect`s.
#[derive(Clone, Debug)]
pub(crate) struct WindowRect {
    /// `(x, y, width, height)` in VD logical pixels. Width/height > 0.
    pub vd_rect: (f64, f64, f64, f64),
    /// Wayland app_id / X11 WM_CLASS / Win32 window class. Empty if unknown.
    /// Reserved for the planned hover tooltip ("Firefox — page title"); the
    /// hit-test logic only uses `vd_rect` today.
    #[allow(dead_code)]
    pub app_id: String,
    /// Window title. Empty if unknown. See `app_id` re: future use.
    #[allow(dead_code)]
    pub title: String,
}

impl WindowRect {
    pub(crate) fn contains(&self, x: f64, y: f64) -> bool {
        let (rx, ry, rw, rh) = self.vd_rect;
        x >= rx && x < rx + rw && y >= ry && y < ry + rh
    }
}

/// Backend hook for enumerating toplevels at picker entry. Backends return
/// the full visible window list in **z-order, topmost first** — hit-tests
/// pick the first match, so the natural "the window I see under my cursor"
/// behavior falls out for free.
pub(crate) trait WindowSource {
    /// Snapshot the current toplevels. Called once at picker entry per the
    /// "picker freezes the UI on launch" model, so this doesn't need to be
    /// cheap; just correct.
    fn list(&self) -> Result<Vec<WindowRect>>;
}

/// Pick the right backend for the running environment. Returns `None` when
/// no backend can enumerate windows here — callers should silently degrade
/// (window-mode becomes a no-op, with at most a one-line stderr hint).
pub(crate) fn detect() -> Option<Box<dyn WindowSource>> {
    #[cfg(target_os = "linux")]
    {
        if let Some(src) = super::wayland::toplevels::detect() {
            return Some(src);
        }
    }
    None
}
