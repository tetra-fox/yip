//! Hyprland IPC backend for toplevel enumeration
//!
//! talks to `$XDG_RUNTIME_DIR/hypr/$INSTANCE/.socket.sock` (the socket
//! `hyprctl` uses) and parses `j/clients` JSON

use std::io::{Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;

use anyhow::{Context, Result};
use serde::Deserialize;

use super::{WindowRect, WindowSource};
use yip_capture::WindowHandle;
use yip_capture::wait::COMPOSITOR_TIMEOUT;

/// fields read from one `hyprctl j/clients` entry
///
/// `at`/`size` are in compositor logical pixels (the VD coords).
/// `focusHistoryID` 0 is the focused window. `address` is Hyprland's
/// per-window pointer-as-hex-string, fed to `hyprland-toplevel-export-v1`
/// for unambiguous capture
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

impl HyprClient {
  fn rect(&self) -> yip_capture::Rect {
    yip_capture::Rect::from_xywh(
      self.at[0].into(),
      self.at[1].into(),
      self.size[0].into(),
      self.size[1].into(),
    )
  }
}

/// the running hyprland instance's command socket
pub struct HyprlandSource {
  socket_path: PathBuf,
}

impl HyprlandSource {
  /// finds the instance this process runs under, `None` outside hyprland
  ///
  /// errs under hyprland when `XDG_RUNTIME_DIR` is unset, since the socket
  /// lives there
  pub fn from_env() -> Result<Option<Self>> {
    let Ok(instance) = std::env::var("HYPRLAND_INSTANCE_SIGNATURE") else {
      return Ok(None);
    };
    let xrd = dirs::runtime_dir().context("XDG_RUNTIME_DIR unset or relative")?;
    let path = xrd.join("hypr").join(instance).join(".socket.sock");
    Ok(Some(Self { socket_path: path }))
  }

  fn query(&self, cmd: &str) -> Result<Vec<u8>> {
    tracing::trace!(cmd, "hyprland query");
    let mut stream = UnixStream::connect(&self.socket_path)
      .with_context(|| format!("connecting to {}", self.socket_path.display()))?;
    stream.set_read_timeout(Some(COMPOSITOR_TIMEOUT))?;
    stream.set_write_timeout(Some(COMPOSITOR_TIMEOUT))?;
    stream.write_all(cmd.as_bytes())?;
    // half-close: some older Hyprland versions wait for EOF before
    // parsing the command
    stream
      .shutdown(Shutdown::Write)
      .context("half-closing the hyprland socket")?;
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf)?;
    tracing::trace!(cmd, bytes = buf.len(), "hyprland reply");
    Ok(buf)
  }

  fn clients(&self) -> Result<Vec<HyprClient>> {
    let raw = self.query("j/clients").context("hyprctl j/clients")?;
    serde_json::from_slice(&raw).context("parsing hyprland clients JSON")
  }
}

impl WindowSource for HyprlandSource {
  fn list(self: Box<Self>) -> Result<Vec<WindowRect>> {
    let clients = self.clients()?;
    let total = clients.len();
    let mut paired: Vec<(i64, WindowRect)> = clients
      .into_iter()
      .filter(|c| c.visible && c.mapped && !c.hidden && c.size[0] > 0 && c.size[1] > 0)
      .map(|c| {
        (
          c.focus_history_id,
          WindowRect {
            rect: c.rect(),
            app_id: c.class,
            title: c.title,
            handle: Some(WindowHandle::Hyprland {
              address: c.address,
              identifier: None,
            }),
          },
        )
      })
      .collect();
    // ascending focus-history id -> most recently focused first, the
    // stand-in for z-order. cosmetic for tiled clients (no overlap),
    // meaningful for floating and fullscreen
    paired.sort_by_key(|(id, _)| *id);
    tracing::debug!(total, visible = paired.len(), "hyprland windows");
    Ok(paired.into_iter().map(|(_, r)| r).collect())
  }
}

impl HyprlandSource {
  /// returns the current rect of the window at hyprland address `address`
  ///
  /// the rect is in global logical pixels
  pub fn client_rect(&self, address: &str) -> Result<yip_capture::Rect> {
    self
      .clients()?
      .iter()
      .find(|c| c.address == address)
      .map(HyprClient::rect)
      .ok_or_else(|| anyhow::anyhow!("window {address} is gone"))
  }

  /// returns the cursor position in global logical pixels
  ///
  /// read from `j/cursorpos`, since no portable protocol exposes the
  /// pointer without a surface
  pub fn cursor_pos(&self) -> Result<(f64, f64)> {
    #[derive(Deserialize)]
    struct Pos {
      x: f64,
      y: f64,
    }
    let raw = self.query("j/cursorpos").context("hyprctl j/cursorpos")?;
    let pos: Pos = serde_json::from_slice(&raw).context("parsing hyprland cursorpos JSON")?;
    Ok((pos.x, pos.y))
  }
}

pub(super) fn detect() -> Option<Box<dyn WindowSource>> {
  match HyprlandSource::from_env() {
    Ok(source) => source.map(|s| {
      tracing::debug!(socket = %s.socket_path.display(), "window source is hyprland");
      Box::new(s) as Box<dyn WindowSource>
    }),
    Err(e) => {
      tracing::debug!("hyprland window list unavailable: {e:#}");
      None
    }
  }
}
