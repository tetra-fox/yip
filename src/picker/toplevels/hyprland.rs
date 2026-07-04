//! Hyprland IPC backend for toplevel enumeration. talks to
//! `$XDG_RUNTIME_DIR/hypr/$INSTANCE/.socket.sock` (the socket `hyprctl`
//! uses) and parses `j/clients` JSON

use std::io::{Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;

use anyhow::{Context, Result};
use serde::Deserialize;

use super::{WindowRect, WindowSource};

/// subset of `hyprctl j/clients` we read. `at`/`size` are in compositor
/// logical pixels (our VD coords). `focusHistoryID == 0` is topmost.
/// `address` is Hyprland's per-window pointer-as-hex-string, fed to
/// `hyprland-toplevel-export-v1` for unambiguous capture
#[derive(Deserialize)]
struct HyprClient {
    address: String,
    at: [i32; 2],
    size: [i32; 2],
    class: String,
    title: String,
    visible: bool,
    mapped: bool,
    hidden: bool,
    #[serde(rename = "focusHistoryID")]
    focus_history_id: i64,
}

struct HyprlandSource {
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

    fn query(&self, cmd: &str) -> Result<Vec<u8>> {
        let mut stream = UnixStream::connect(&self.socket_path)
            .with_context(|| format!("connecting to {}", self.socket_path.display()))?;
        stream.write_all(cmd.as_bytes())?;
        // half-close: some older Hyprland versions wait for EOF before
        // parsing the command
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
                        identifier: None,
                        hyprland_address: Some(c.address),
                        windows_hwnd: None,
                    },
                )
            })
            .collect();
        // ascending focus-history id -> topmost-first. cosmetic for tiled
        // clients (no overlap), meaningful for floating + fullscreen
        paired.sort_by_key(|(id, _)| *id);
        Ok(paired.into_iter().map(|(_, r)| r).collect())
    }
}

/// current cursor position in compositor logical pixels via
/// `j/cursorpos`. no portable protocol exposes the pointer without a
/// surface, so recording's --fullscreen leans on hyprland's IPC and
/// other compositors get told to use -d
#[cfg(feature = "rec")]
/// current geometry of the window with hyprland address `address`, in
/// global logical coords. recording's window-follow panel polls this;
/// no portable protocol reports toplevel geometry, so non-hyprland
/// compositors keep a stationary panel
#[cfg(feature = "rec")]
pub(crate) fn client_rect(address: &str) -> Result<(f64, f64, f64, f64)> {
    #[derive(Deserialize)]
    struct Client {
        address: String,
        at: (f64, f64),
        size: (f64, f64),
    }
    let instance = std::env::var("HYPRLAND_INSTANCE_SIGNATURE")
        .context("HYPRLAND_INSTANCE_SIGNATURE not set")?;
    let src = HyprlandSource::new(&instance)?;
    let raw = src.query("j/clients").context("hyprctl j/clients")?;
    let clients: Vec<Client> = serde_json::from_slice(&raw).context("parse clients JSON")?;
    clients
        .iter()
        .find(|c| c.address == address)
        .map(|c| (c.at.0, c.at.1, c.size.0, c.size.1))
        .ok_or_else(|| anyhow::anyhow!("window {address} is gone"))
}

pub(crate) fn cursor_pos() -> Result<(f64, f64)> {
    #[derive(Deserialize)]
    struct Pos {
        x: f64,
        y: f64,
    }
    let instance = std::env::var("HYPRLAND_INSTANCE_SIGNATURE").context(
        "--fullscreen resolves the monitor under the cursor via hyprland's IPC; \
         on other compositors pick the monitor with -d",
    )?;
    let src = HyprlandSource::new(&instance)?;
    let raw = src.query("j/cursorpos").context("hyprctl j/cursorpos")?;
    let pos: Pos = serde_json::from_slice(&raw).context("parse cursorpos JSON")?;
    Ok((pos.x, pos.y))
}

pub(super) fn detect() -> Option<Box<dyn WindowSource>> {
    let instance = std::env::var("HYPRLAND_INSTANCE_SIGNATURE").ok()?;
    HyprlandSource::new(&instance)
        .ok()
        .map(|s| Box::new(s) as Box<dyn WindowSource>)
}
