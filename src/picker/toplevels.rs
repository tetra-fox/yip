//! Backend-agnostic toplevel enumeration. No portable wayland protocol
//! gives window bounds, so each backend glues to its compositor (or host
//! OS) - see [`super::wayland::toplevels`] for the Hyprland impl.

use anyhow::Result;

/// One window's footprint in compositor VD (logical) pixels.
#[derive(Clone, Debug)]
pub(crate) struct WindowRect {
    /// `(x, y, width, height)`. Width/height > 0.
    pub vd_rect: (f64, f64, f64, f64),
    /// Wayland app_id / X11 WM_CLASS / Win32 window class. Reserved for
    /// the planned hover tooltip; hit-test only uses `vd_rect` today.
    #[allow(dead_code)]
    pub app_id: String,
    #[allow(dead_code)]
    pub title: String,
}

impl WindowRect {
    pub(crate) fn contains(&self, x: f64, y: f64) -> bool {
        let (rx, ry, rw, rh) = self.vd_rect;
        x >= rx && x < rx + rw && y >= ry && y < ry + rh
    }
}

/// Backends return visible toplevels in **z-order, topmost first** -
/// hit-tests pick the first match.
pub(crate) trait WindowSource {
    /// Called once at picker entry (picker freezes the UI under a
    /// screenshot, so re-querying mid-session would be pointless).
    fn list(&self) -> Result<Vec<WindowRect>>;
}

/// Returns `None` when no backend matches - window-mode then silently
/// degrades to per-monitor fallback.
pub(crate) fn detect() -> Option<Box<dyn WindowSource>> {
    #[cfg(target_os = "linux")]
    {
        if let Some(src) = super::wayland::toplevels::detect() {
            return Some(src);
        }
    }
    None
}
