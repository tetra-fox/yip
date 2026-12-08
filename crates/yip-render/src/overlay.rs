//! what the layer-shell overlays share: the namespace they name their
//! surfaces with, and wayland connection errors that print each cause once
//!
//! the overlays are the picker and the recording chrome. the picker also
//! covers an output with a fullscreen xdg_toplevel where the compositor has
//! no layer-shell (GNOME). mutter backs a fullscreen window that isn't opaque
//! with black, so only the frozen picker, whose screenshot is opaque, can
//! use one. a toplevel shows in the window list, the compositor may animate
//! it opening, and clicking another window raises that window over it

use anyhow::{Context, Result};
use smithay_client_toolkit::globals::GlobalData;
use smithay_client_toolkit::reexports::calloop;
use smithay_client_toolkit::shell::WaylandSurface;
use smithay_client_toolkit::shell::wlr_layer::{
  Anchor, KeyboardInteractivity, Layer, LayerShell, LayerShellHandler, LayerSurface,
  LayerSurfaceData,
};
use smithay_client_toolkit::shell::xdg::XdgShell;
use smithay_client_toolkit::shell::xdg::window::{
  Window, WindowData, WindowDecorations, WindowHandler,
};
use wayland_client::globals::{GlobalError, GlobalList};
use wayland_client::protocol::{wl_output::WlOutput, wl_surface::WlSurface};
use wayland_client::{Connection, Dispatch, DispatchError, QueueHandle};
use wayland_protocols::xdg::decoration::zv1::client::{
  zxdg_decoration_manager_v1::ZxdgDecorationManagerV1,
  zxdg_toplevel_decoration_v1::ZxdgToplevelDecorationV1,
};
use wayland_protocols::xdg::shell::client::{
  xdg_surface::XdgSurface, xdg_toplevel::XdgToplevel, xdg_wm_base::XdgWmBase,
};
use wayland_protocols_wlr::layer_shell::v1::client::{
  zwlr_layer_shell_v1::ZwlrLayerShellV1, zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
};
use yip_capture::Compositor;

/// returns the wl_surface buffer scale for an overlay without wp_viewporter
///
/// the physical/logical ratio rounded up, so the buffer has at least one pixel
/// per physical pixel and the compositor scales down
pub fn integer_buffer_scale(physical_w: u32, logical_w: u32) -> u32 {
  (f64::from(physical_w) / f64::from(logical_w.max(1)))
    .ceil()
    .max(1.0) as u32
}

/// the shell the picker gets its surfaces from
pub(crate) enum OverlayShell {
  Layer(LayerShell),
  /// where the compositor has no layer-shell
  Xdg(XdgShell),
}

impl OverlayShell {
  /// binds layer-shell, else xdg-shell
  pub(crate) fn bind<D>(globals: &GlobalList, qh: &QueueHandle<D>) -> Result<Self>
  where
    D: Dispatch<ZwlrLayerShellV1, GlobalData>
      + Dispatch<XdgWmBase, GlobalData>
      + Dispatch<ZxdgDecorationManagerV1, GlobalData>
      + LayerShellHandler
      + 'static,
  {
    match LayerShell::bind(globals, qh) {
      Ok(shell) => Ok(Self::Layer(shell)),
      // no layer-shell is GNOME's normal case, and xdg-shell takes over
      Err(e) => {
        tracing::debug!("zwlr_layer_shell_v1: {e}, overlays are fullscreen toplevels");
        XdgShell::bind(globals, qh)
          .map(Self::Xdg)
          .context("the compositor has neither zwlr_layer_shell_v1 nor xdg_wm_base")
      }
    }
  }

  /// creates an overlay covering `output`, unmapped until its first commit
  ///
  /// `keyboard` applies to a layer surface. a toplevel takes the keyboard
  /// whenever the compositor activates it
  pub(crate) fn create<D>(
    &self,
    qh: &QueueHandle<D>,
    surface: WlSurface,
    output: &WlOutput,
    compositor: Compositor,
    keyboard: KeyboardInteractivity,
  ) -> OverlaySurface
  where
    D: Dispatch<ZwlrLayerSurfaceV1, LayerSurfaceData>
      + Dispatch<XdgSurface, WindowData>
      + Dispatch<XdgToplevel, WindowData>
      + Dispatch<ZxdgToplevelDecorationV1, WindowData>
      + WindowHandler
      + 'static,
  {
    match self {
      Self::Layer(shell) => {
        let layer = shell.create_layer_surface(
          qh,
          surface,
          Layer::Overlay,
          Some(namespace(compositor)),
          Some(output),
        );
        layer.set_anchor(Anchor::TOP | Anchor::BOTTOM | Anchor::LEFT | Anchor::RIGHT);
        layer.set_exclusive_zone(-1);
        layer.set_keyboard_interactivity(keyboard);
        OverlaySurface::Layer(layer)
      }
      Self::Xdg(shell) => {
        let window = shell.create_window(surface, WindowDecorations::None, qh);
        window.set_title(yip_capture::NAME);
        window.set_app_id(yip_capture::NAME);
        window.set_fullscreen(Some(output));
        OverlaySurface::Toplevel(window)
      }
    }
  }
}

/// one picker surface, covering one output
pub(crate) enum OverlaySurface {
  Layer(LayerSurface),
  Toplevel(Window),
}

impl OverlaySurface {
  pub(crate) fn wl_surface(&self) -> &WlSurface {
    match self {
      Self::Layer(layer) => layer.wl_surface(),
      Self::Toplevel(window) => window.wl_surface(),
    }
  }

  pub(crate) fn commit(&self) {
    self.wl_surface().commit();
  }
}

/// returns the layer-shell namespace for an overlay
///
/// KWin types a layer surface by its namespace and gives names it doesn't know
/// the normal window type, which its open and close effects animate and
/// KRunner lists. utility is a type it knows that no stock effect animates.
/// elsewhere the namespace is only a name to match layer rules against
pub const fn namespace(compositor: Compositor) -> &'static str {
  match compositor {
    Compositor::Kwin => "utility",
    Compositor::Hyprland
    | Compositor::Sway
    | Compositor::Cosmic
    | Compositor::Gnome
    | Compositor::Other => yip_capture::NAME,
  }
}

/// returns the cause of a failed overlay event loop dispatch on `conn`
///
/// calloop-wayland-source reports a protocol error as a bare EPROTO. the
/// connection keeps the protocol error itself, which names the object and code
pub fn dispatch_error(conn: &Connection, err: calloop::Error) -> anyhow::Error {
  conn
    .protocol_error()
    .map_or_else(|| std::io::Error::from(err).into(), anyhow::Error::new)
}

/// returns a roundtrip error with its backend cause printed once
///
/// `DispatchError::Backend` writes its cause into its own message and returns
/// it as the source too, so an error chain would print it twice
pub fn roundtrip_error(err: DispatchError) -> anyhow::Error {
  match err {
    DispatchError::Backend(cause) => cause.into(),
    err @ DispatchError::BadMessage { .. } => err.into(),
  }
}

/// returns a registry listing error with its backend cause printed once
///
/// `GlobalError::Backend` doubles its cause the way `DispatchError` does
pub fn registry_error(err: GlobalError) -> anyhow::Error {
  match err {
    GlobalError::Backend(cause) => cause.into(),
    err @ GlobalError::InvalidId(_) => err.into(),
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use std::io::Write as _;
  use std::os::unix::net::UnixStream;
  use wayland_client::QueueHandle;
  use wayland_client::globals::GlobalListContents;
  use wayland_client::protocol::wl_callback::WlCallback;
  use wayland_client::protocol::wl_registry::{self, WlRegistry};

  struct Client;
  wayland_client::delegate_noop!(Client: ignore WlCallback);

  impl wayland_client::Dispatch<WlRegistry, GlobalListContents> for Client {
    fn event(
      _: &mut Self,
      _: &WlRegistry,
      _: wl_registry::Event,
      _: &GlobalListContents,
      _: &Connection,
      _: &QueueHandle<Self>,
    ) {
    }
  }

  fn wire_error(object: u32, code: u32, message: &str) -> Vec<u8> {
    let mut text = message.as_bytes().to_vec();
    text.push(0);
    let text_len = text.len() as u32;
    text.resize(text.len().next_multiple_of(4), 0);
    let size = 8 + 4 + 4 + 4 + text.len() as u32;
    // wl_display (object 1) event 0 is error(object, code, message)
    let mut msg = Vec::new();
    for word in [1, size << 16, object, code, text_len] {
      msg.extend_from_slice(&u32::to_ne_bytes(word));
    }
    msg.extend(text);
    msg
  }

  #[test]
  fn dispatch_error_names_the_protocol_error() {
    let (client, mut server) = UnixStream::pair().expect("a socket pair");
    let conn = Connection::from_socket(client).expect("a connection on the socket");
    let failed = || {
      dispatch_error(
        &conn,
        calloop::Error::IoError(std::io::Error::from_raw_os_error(71)),
      )
      .context("dispatching")
    };
    assert_eq!(
      format!("{:#}", failed()),
      "dispatching: Protocol error (os error 71)"
    );

    // libwayland treats an error on wl_display itself as fatal, with no
    // protocol error to read back, so the error names the client's first object.
    // it keeps no message for the backend to pass on
    let mut queue = conn.new_event_queue::<Client>();
    let _callback = conn.display().sync(&queue.handle(), ());
    server
      .write_all(&wire_error(2, 7, "boom"))
      .expect("the client end is open");
    queue
      .blocking_dispatch(&mut Client)
      .expect_err("the server raised an error");
    assert_eq!(
      format!("{:#}", failed()),
      "dispatching: Protocol error 7 on object wl_callback@2"
    );
  }

  #[test]
  fn setup_errors_print_the_backend_cause_once() {
    use anyhow::Context as _;
    use wayland_client::globals::registry_queue_init;

    let (client, server) = UnixStream::pair().expect("a socket pair");
    drop(server);
    let conn = Connection::from_socket(client).expect("a connection on the socket");
    let listed = registry_queue_init::<Client>(&conn)
      .map_err(registry_error)
      .context("listing")
      .expect_err("the server end is closed");
    let mut queue = conn.new_event_queue::<Client>();
    let roundtrip = queue
      .roundtrip(&mut Client)
      .map_err(roundtrip_error)
      .context("reading")
      .expect_err("the server end is closed");
    assert_eq!(
      format!("{listed:#}"),
      "listing: Io error: Broken pipe (os error 32)"
    );
    assert_eq!(
      format!("{roundtrip:#}"),
      "reading: Io error: Broken pipe (os error 32)"
    );
  }
}
