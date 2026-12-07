//! compositor introspection that no wayland protocol covers
//!
//! which output the user is on and where a window is. compositors that
//! expose an ipc for these get an impl, and callers treat `None` or an `Err`
//! as "this compositor doesn't say", degrading to their documented fallbacks
//! (--fullscreen errors toward -d, the recording chrome stays where the
//! window was picked)
//!
//! implemented for hyprland, found by its env var, and KWin, found by its
//! D-Bus service. both answer window geometry. the windows port answers both
//! from win32 in its own backend instead of through this detection

use anyhow::{Context, Result, bail};

use yip_capture::{OutputInfo, WindowHandle};
use yip_render::picker::HyprlandSource;

pub(crate) trait CompositorInfo {
  /// returns the output the user is on
  ///
  /// the one under the pointer on hyprland. on KWin, its active output, which
  /// follows pointer motion and window activation
  fn active_output<'o>(&self, outputs: &'o [OutputInfo]) -> Result<&'o OutputInfo>;

  /// returns a window's rect in global logical coords `(x, y, w, h)`
  ///
  /// errors on a handle from another compositor
  fn window_rect(&self, handle: &WindowHandle) -> Result<(f64, f64, f64, f64)>;
}

/// returns the running compositor's introspection impl
///
/// `None` when it has no known ipc for these questions
pub(crate) fn detect() -> Option<Box<dyn CompositorInfo>> {
  match HyprlandSource::from_env() {
    Ok(Some(ipc)) => return Some(Box::new(Hyprland { ipc })),
    Ok(None) => {}
    Err(e) => {
      tracing::debug!("no compositor introspection: {e:#}");
      return None;
    }
  }
  match Kwin::connect() {
    Ok(kwin) => Some(Box::new(kwin)),
    Err(e) => {
      tracing::debug!("no compositor introspection: {e:#}");
      None
    }
  }
}

struct Hyprland {
  ipc: HyprlandSource,
}

impl CompositorInfo for Hyprland {
  fn active_output<'o>(&self, outputs: &'o [OutputInfo]) -> Result<&'o OutputInfo> {
    let (x, y) = self.ipc.cursor_pos()?;
    outputs
      .iter()
      .find(|o| o.contains_logical(x, y))
      .with_context(|| format!("no monitor contains the cursor at {x},{y}"))
  }

  fn window_rect(&self, handle: &WindowHandle) -> Result<(f64, f64, f64, f64)> {
    match handle {
      WindowHandle::Hyprland { address, .. } => self.ipc.client_rect(address),
      WindowHandle::Kwin { .. } => bail!("a KWin window has no hyprland address"),
    }
  }
}

const KWIN_SERVICE: &str = "org.kde.KWin";

struct Kwin {
  conn: zbus::Connection,
}

impl Kwin {
  fn connect() -> Result<Self> {
    Ok(Self {
      conn: yip_capture::kwin::session_bus_with(KWIN_SERVICE)?,
    })
  }
}

impl CompositorInfo for Kwin {
  fn active_output<'o>(&self, outputs: &'o [OutputInfo]) -> Result<&'o OutputInfo> {
    let reply = zbus::block_on(self.conn.call_method(
      Some(KWIN_SERVICE),
      "/KWin",
      Some(KWIN_SERVICE),
      "activeOutputName",
      &(),
    ))
    .context("asking KWin for its active output")?;
    let name: String = reply
      .body()
      .deserialize()
      .context("decoding KWin's active output name")?;
    outputs
      .iter()
      .find(|o| o.name.as_deref() == Some(name.as_str()))
      .with_context(|| format!("KWin's active output {name:?} is not among the monitors"))
  }

  fn window_rect(&self, handle: &WindowHandle) -> Result<(f64, f64, f64, f64)> {
    let WindowHandle::Kwin { uuid } = handle else {
      bail!("a hyprland window has no KWin uuid");
    };
    let reply = zbus::block_on(self.conn.call_method(
      Some(KWIN_SERVICE),
      "/KWin",
      Some(KWIN_SERVICE),
      "getWindowInfo",
      &(uuid.as_str(),),
    ))
    .context("asking KWin for the window's geometry")?;
    let info: KwinWindowInfo = reply
      .body()
      .deserialize()
      .context("decoding KWin's window info")?;
    match info {
      KwinWindowInfo {
        x: Some(x),
        y: Some(y),
        width: Some(width),
        height: Some(height),
      } => Ok((x, y, width, height)),
      // KWin answers a window it no longer has with an empty map
      KwinWindowInfo {
        x: None,
        y: None,
        width: None,
        height: None,
      } => bail!("KWin has no window {uuid}"),
      _ => bail!("KWin's info for window {uuid} lacks part of its geometry"),
    }
  }
}

/// the geometry fields of KWin's getWindowInfo reply
#[derive(zbus::DeserializeDict, zbus::Type)]
#[zbus(signature = "a{sv}")]
struct KwinWindowInfo {
  x: Option<f64>,
  y: Option<f64>,
  width: Option<f64>,
  height: Option<f64>,
}
