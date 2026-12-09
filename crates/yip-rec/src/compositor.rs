//! compositor introspection that the portable wayland protocols don't cover
//!
//! which output the user is on and where a window is. compositors that
//! answer these through their own interface get an impl, and callers treat
//! `None` or an `Err` as "this compositor doesn't say", degrading to their
//! documented fallbacks (--fullscreen errors toward -d, the recording chrome
//! stays where the window was picked)
//!
//! - hyprland: its ipc socket
//! - sway: its ipc socket
//! - KWin: D-Bus
//! - COSMIC: its toplevel-info wayland protocol
//!
//! the windows port answers both questions from win32 in its own backend

use anyhow::{Context, Result, bail};

use yip_capture::{Compositor, OutputInfo, WindowHandle};
use yip_render::toplevels::{CosmicSource, HyprlandSource, SwaySource};

pub(crate) trait CompositorInfo {
  /// returns the output the user is on
  ///
  /// the one under the pointer on hyprland. on KWin, its active output, which
  /// follows pointer motion and window activation. on sway, the focused
  /// output, since sway IPC has no pointer position. on COSMIC, the
  /// activated window's output
  fn active_output<'o>(&mut self, outputs: &'o [OutputInfo]) -> Result<&'o OutputInfo>;

  /// returns a window's rect in global logical coords
  ///
  /// errors on a handle from another compositor
  fn window_rect(&mut self, handle: &WindowHandle) -> Result<yip_capture::Rect>;
}

/// returns the running compositor's introspection impl
///
/// `None` when it has no known source for these questions, or its source
/// is unreachable
pub(crate) fn detect(compositor: Compositor) -> Option<Box<dyn CompositorInfo>> {
  let info: Result<Box<dyn CompositorInfo>> = match compositor {
    Compositor::Hyprland => HyprlandSource::from_env()
      .and_then(|ipc| ipc.context("HYPRLAND_INSTANCE_SIGNATURE is unset"))
      .map(|ipc| Box::new(Hyprland { ipc }) as _),
    Compositor::Kwin => Kwin::connect().map(|kwin| Box::new(kwin) as _),
    Compositor::Sway => SwaySource::connect().map(|ipc| Box::new(Sway { ipc }) as _),
    Compositor::Cosmic => CosmicSource::connect().map(|info| Box::new(Cosmic { info }) as _),
    Compositor::Gnome | Compositor::Other => {
      tracing::debug!(?compositor, "no compositor introspection");
      return None;
    }
  };
  match info {
    Ok(info) => {
      tracing::debug!(?compositor, "compositor introspection connected");
      Some(info)
    }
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
  fn active_output<'o>(&mut self, outputs: &'o [OutputInfo]) -> Result<&'o OutputInfo> {
    let (x, y) = self.ipc.cursor_pos()?;
    tracing::debug!(x, y, "hyprland cursor position");
    outputs
      .iter()
      .find(|o| o.contains_logical(x, y))
      .with_context(|| format!("no monitor contains the cursor at {x},{y}"))
  }

  fn window_rect(&mut self, handle: &WindowHandle) -> Result<yip_capture::Rect> {
    let WindowHandle::Hyprland { address, .. } = handle else {
      bail!("{handle:?} is not a hyprland window");
    };
    self.ipc.client_rect(address)
  }
}

struct Cosmic {
  info: CosmicSource,
}

impl CompositorInfo for Cosmic {
  fn active_output<'o>(&mut self, outputs: &'o [OutputInfo]) -> Result<&'o OutputInfo> {
    let name = self.info.active_output()?;
    tracing::debug!(name = %name, "COSMIC active window's output");
    outputs
      .iter()
      .find(|o| o.name.as_deref() == Some(name.as_str()))
      .with_context(|| format!("COSMIC's active output {name:?} is not among the monitors"))
  }

  fn window_rect(&mut self, handle: &WindowHandle) -> Result<yip_capture::Rect> {
    let WindowHandle::Cosmic { identifier } = handle else {
      bail!("{handle:?} is not a COSMIC window");
    };
    self.info.window_rect(identifier)
  }
}

struct Sway {
  ipc: SwaySource,
}

impl CompositorInfo for Sway {
  fn active_output<'o>(&mut self, outputs: &'o [OutputInfo]) -> Result<&'o OutputInfo> {
    let name = self.ipc.focused_output()?;
    tracing::debug!(name = %name, "sway focused output");
    outputs
      .iter()
      .find(|o| o.name.as_deref() == Some(name.as_str()))
      .with_context(|| format!("sway's focused output {name:?} is not among the monitors"))
  }

  fn window_rect(&mut self, handle: &WindowHandle) -> Result<yip_capture::Rect> {
    let &WindowHandle::Sway { con_id, .. } = handle else {
      bail!("{handle:?} is not a sway window");
    };
    self.ipc.window_rect(con_id)
  }
}

const KWIN_SERVICE: &str = "org.kde.KWin";

/// the calls yip makes on KWin's `org.kde.KWin` interface at `/KWin`
#[zbus::proxy(interface = "org.kde.KWin", default_path = "/KWin")]
trait KwinDbus {
  /// returns the wl_output name of KWin's active output
  #[zbus(name = "activeOutputName")]
  fn active_output_name(&self) -> zbus::Result<String>;

  /// returns the properties of the window KWin knows by `uuid`
  #[zbus(name = "getWindowInfo")]
  fn get_window_info(&self, uuid: &str) -> zbus::Result<KwinWindowInfo>;
}

struct Kwin {
  proxy: KwinDbusProxy<'static>,
}

impl Kwin {
  fn connect() -> Result<Self> {
    let conn = yip_capture::dbus::session_bus_with(KWIN_SERVICE)?;
    let proxy =
      zbus::block_on(KwinDbusProxy::new(&conn, KWIN_SERVICE)).context("creating the KWin proxy")?;
    Ok(Self { proxy })
  }
}

impl CompositorInfo for Kwin {
  fn active_output<'o>(&mut self, outputs: &'o [OutputInfo]) -> Result<&'o OutputInfo> {
    let name = zbus::block_on(self.proxy.active_output_name())
      .context("asking KWin for its active output")?;
    tracing::debug!(name = %name, "KWin active output");
    outputs
      .iter()
      .find(|o| o.name.as_deref() == Some(name.as_str()))
      .with_context(|| format!("KWin's active output {name:?} is not among the monitors"))
  }

  fn window_rect(&mut self, handle: &WindowHandle) -> Result<yip_capture::Rect> {
    let WindowHandle::Kwin { uuid } = handle else {
      bail!("{handle:?} is not a KWin window");
    };
    let info = zbus::block_on(self.proxy.get_window_info(uuid))
      .context("asking KWin for the window's geometry")?;
    match info {
      KwinWindowInfo {
        x: Some(x),
        y: Some(y),
        width: Some(width),
        height: Some(height),
      } => Ok(yip_capture::Rect::from_xywh(x, y, width, height)),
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
