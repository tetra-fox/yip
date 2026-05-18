//! Wayland-side toplevel enumeration for the picker's window-mode.
//!
//! No portable wayland protocol exposes window bounds, so every backend
//! here is compositor-specific. Today: Hyprland (over its IPC socket).
//! Sway/KDE/etc. would slot in as parallel impls behind the same
//! [`WindowSource`] trait.
//!
//! Per the project's parity rule (see memory:feedback-cross-platform-parity),
//! when no backend matches we return `None` from [`detect`] and the picker
//! silently degrades window-mode to a no-op — never a crash, never a
//! confusing partial feature.

use std::io::{Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;

use anyhow::{Context, Result};
use serde::Deserialize;

use crate::picker::toplevels::{WindowRect, WindowSource};

/// Subset of Hyprland's `j/clients` JSON we actually read. Everything else
/// (pid, workspace, address, …) is ignored by serde.
#[derive(Deserialize)]
struct HyprClient {
    /// `[x, y]` in compositor logical pixels — same coord space as VD.
    at: [i32; 2],
    /// `[w, h]` in compositor logical pixels.
    size: [i32; 2],
    /// Wayland app_id (or X11 WM_CLASS for xwayland clients).
    class: String,
    title: String,
    /// True when the client is on a workspace currently shown on a monitor.
    visible: bool,
    /// True when the surface is mapped (has a buffer attached).
    mapped: bool,
    /// True for special-workspace clients hidden off-screen, etc.
    hidden: bool,
    /// 0 = most-recently focused. We sort ascending → topmost-first.
    #[serde(rename = "focusHistoryID")]
    focus_history_id: i64,
}

pub(super) struct HyprlandSource {
    socket_path: PathBuf,
}

impl HyprlandSource {
    fn new(instance: &str) -> Result<Self> {
        let xrd = std::env::var("XDG_RUNTIME_DIR").context("XDG_RUNTIME_DIR not set")?;
        let path = PathBuf::from(xrd)
            .join("hypr")
            .join(instance)
            .join(".socket.sock");
        Ok(Self { socket_path: path })
    }

    /// Round-trip a command on Hyprland's request socket. The compositor
    /// closes the connection after responding, so we just read to EOF.
    fn query(&self, cmd: &str) -> Result<Vec<u8>> {
        let mut stream = UnixStream::connect(&self.socket_path)
            .with_context(|| format!("connecting to {}", self.socket_path.display()))?;
        stream.write_all(cmd.as_bytes())?;
        // half-close so the server flushes even on older versions that
        // wait for EOF instead of parsing the command eagerly
        let _ = stream.shutdown(Shutdown::Write);
        let mut buf = Vec::new();
        stream.read_to_end(&mut buf)?;
        Ok(buf)
    }
}

impl WindowSource for HyprlandSource {
    fn list(&self) -> Result<Vec<WindowRect>> {
        let raw = self.query("j/clients").context("hyprctl j/clients")?;
        let clients: Vec<HyprClient> =
            serde_json::from_slice(&raw).context("parse hyprland clients JSON")?;
        let mut paired: Vec<(i64, WindowRect)> = clients
            .into_iter()
            .filter(|c| c.visible && c.mapped && !c.hidden && c.size[0] > 0 && c.size[1] > 0)
            .map(|c| {
                (
                    c.focus_history_id,
                    WindowRect {
                        vd_rect: (
                            c.at[0] as f64,
                            c.at[1] as f64,
                            c.size[0] as f64,
                            c.size[1] as f64,
                        ),
                        app_id: c.class,
                        title: c.title,
                    },
                )
            })
            .collect();
        // Hyprland reports `focusHistoryID` with 0 = most-recently focused.
        // For tiled clients there's no overlap so the order is cosmetic; for
        // floating clients (and fullscreen-over-tiled), most-recently-focused
        // is the natural "what the user sees on top."
        paired.sort_by_key(|(id, _)| *id);
        Ok(paired.into_iter().map(|(_, r)| r).collect())
    }
}

/// Returns a `HyprlandSource` iff `HYPRLAND_INSTANCE_SIGNATURE` is set in
/// the environment (which Hyprland always sets for its clients).
pub(crate) fn detect() -> Option<Box<dyn WindowSource>> {
    let instance = std::env::var("HYPRLAND_INSTANCE_SIGNATURE").ok()?;
    HyprlandSource::new(&instance).ok().map(|s| Box::new(s) as Box<dyn WindowSource>)
}
