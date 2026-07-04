//! compositor introspection that no wayland protocol covers: where the
//! cursor is, where a window is. compositors that expose an ipc for
//! these get an impl; detection is env-based, and callers treat `None`
//! or an `Err` as "this compositor doesn't say", degrading to their
//! documented fallbacks (--fullscreen errors toward -d, the recording
//! chrome stays where the window was picked).
//!
//! today: hyprland. sway's i3 ipc tree is the obvious second impl for
//! window geometry; the windows port answers both from win32 in its
//! own backend rather than through this detection

use anyhow::Result;

use crate::capture::WindowHandles;

pub trait CompositorInfo {
    /// cursor position in global logical coords
    fn cursor_pos(&self) -> Result<(f64, f64)>;

    /// a window's rect in global logical coords `(x, y, w, h)`, keyed
    /// by whichever handle in `handles` this compositor understands
    fn window_rect(&self, handles: &WindowHandles) -> Result<(f64, f64, f64, f64)>;
}

/// the running compositor's introspection impl, or `None` when it has
/// no known ipc for these questions
pub fn detect() -> Option<Box<dyn CompositorInfo>> {
    if std::env::var("HYPRLAND_INSTANCE_SIGNATURE").is_ok() {
        return Some(Box::new(Hyprland));
    }
    None
}

struct Hyprland;

impl CompositorInfo for Hyprland {
    fn cursor_pos(&self) -> Result<(f64, f64)> {
        crate::picker::toplevels::cursor_pos()
    }

    fn window_rect(&self, handles: &WindowHandles) -> Result<(f64, f64, f64, f64)> {
        let address = handles
            .hyprland_address
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("window has no hyprland address"))?;
        crate::picker::toplevels::client_rect(address)
    }
}
