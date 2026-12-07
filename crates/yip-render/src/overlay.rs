//! what the layer-shell overlays need to know about the compositor
//!
//! the overlays are the picker and the recording chrome. both read it from the
//! registry of the connection that creates their surfaces

use smithay_client_toolkit::reexports::calloop;
use wayland_client::Connection;
use wayland_client::globals::GlobalList;

/// returns the wl_surface buffer scale for an overlay without wp_viewporter
///
/// the physical/logical ratio rounded up, so the buffer has at least one pixel
/// per physical pixel and the compositor scales down
pub fn integer_buffer_scale(physical_w: u32, logical_w: u32) -> u32 {
  (f64::from(physical_w) / f64::from(logical_w.max(1)))
    .ceil()
    .max(1.0) as u32
}

/// the compositor, as far as the overlays treat it differently
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Host {
  Kwin,
  Other,
}

impl Host {
  /// detects KWin by its `org_kde_plasma_shell` global
  ///
  /// KWin advertises that global to every client
  pub fn detect(globals: &GlobalList) -> Self {
    let kwin = globals.contents().with_list(|list| {
      list
        .iter()
        .any(|global| global.interface == "org_kde_plasma_shell")
    });
    if kwin { Self::Kwin } else { Self::Other }
  }

  /// returns the layer-shell namespace for an overlay
  ///
  /// KWin types a layer surface by its namespace and gives names it doesn't know
  /// the normal window type, which its open and close effects animate and
  /// KRunner lists. utility is a type it knows that no stock effect animates.
  /// elsewhere the namespace is only a name to match layer rules against
  pub const fn namespace(self) -> &'static str {
    match self {
      Self::Kwin => "utility",
      Self::Other => yip_capture::NAME,
    }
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

#[cfg(test)]
mod tests {
  use super::*;
  use std::io::Write as _;
  use std::os::unix::net::UnixStream;
  use wayland_client::protocol::wl_callback::WlCallback;

  struct Client;
  wayland_client::delegate_noop!(Client: ignore WlCallback);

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
}
