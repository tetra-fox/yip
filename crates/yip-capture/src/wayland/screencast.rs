//! recording feeds over KWin's screencast protocol
//!
//! the path on KWin without ext-image-copy-capture-v1. KWin's private
//! `zkde_screencast_unstable_v1` protocol casts an output or a window into a
//! PipeWire node, and the recorder reads the frames from that node. KWin 6.8
//! and later expose the global to any unsandboxed client, and leave the
//! asking process's own windows out of an output cast

use anyhow::{Context as _, Result, bail};
use wayland_client::Connection;
use wayland_protocols_plasma::screencast::v1::client::{
  zkde_screencast_stream_unstable_v1::ZkdeScreencastStreamUnstableV1,
  zkde_screencast_unstable_v1::{Pointer, ZkdeScreencastUnstableV1},
};

use crate::OutputInfo;

use super::{OutputPath, WaylandCapturer, wait};

/// KWin's answer to a stream request, folded in by the Dispatch handler
pub(crate) enum Reply {
  Created(u32),
  Failed(String),
  Closed,
}

/// the stream request in flight and KWin's answer to it, once it came
pub(crate) struct Pending {
  pub(super) stream: ZkdeScreencastStreamUnstableV1,
  pub(super) reply: Option<Reply>,
}

/// what KWin casts
pub(super) enum Cast<'a> {
  Output(&'a OutputInfo),
  /// a window by KWin's internal uuid
  Window(&'a str),
}

/// a live KWin cast of one output or window
///
/// dropping it closes the cast, which ends KWin's PipeWire stream
pub struct Screencast {
  stream: ZkdeScreencastStreamUnstableV1,
  conn: Connection,
  /// the PipeWire node KWin streams into
  pub node: u32,
}

impl WaylandCapturer {
  /// asks KWin to cast `what` and waits for the PipeWire node it streams into
  pub(super) fn open_screencast(
    &mut self,
    what: Cast<'_>,
    include_cursor: bool,
  ) -> Result<Screencast> {
    let OutputPath::Kwin { screencast, .. } = &self.bindings.output_path else {
      bail!(
        "recording a KWin window needs KWin's screencast, which yip only uses without ext-image-copy-capture"
      );
    };
    // a proxy is a refcounted handle. the clone lets the request go out while
    // the reply wait borrows the capturer mutably
    let manager: ZkdeScreencastUnstableV1 = screencast.clone().context(
      "KWin doesn't expose zkde_screencast_unstable_v1 to yip. \
       Plasma before 6.8 only lets apps allowlisted in a .desktop file record",
    )?;
    let pointer = u32::from(if include_cursor {
      Pointer::Embedded
    } else {
      Pointer::Hidden
    });
    let (stream, name) = match what {
      Cast::Output(output) => {
        let resolved = self.state.resolve(std::slice::from_ref(output))?;
        let stream = manager.stream_output(&resolved[0].output, pointer, &self.bindings.qh, ());
        let name = output.name.as_deref().unwrap_or("the output").to_owned();
        (stream, name)
      }
      Cast::Window(uuid) => {
        let stream = manager.stream_window(uuid.to_owned(), pointer, &self.bindings.qh, ());
        (stream, format!("window {uuid}"))
      }
    };
    tracing::debug!(cast = %name, cursor = include_cursor, "requesting KWin screencast");
    self.state.screencast = Some(Pending {
      stream: stream.clone(),
      reply: None,
    });
    let answered = wait::wait_for(
      &mut self.event_queue,
      &mut self.state,
      "answer the screencast request",
      |state| state.screencast.as_ref().is_some_and(|p| p.reply.is_some()),
    );
    let pending = self.state.screencast.take().expect("set before the wait");
    if let Err(e) = answered {
      stream.close();
      self.event_queue.flush()?;
      return Err(e);
    }
    let reply = pending.reply.expect("the wait saw a reply");
    let error = match reply {
      Reply::Created(node) => {
        return Ok(Screencast {
          stream,
          conn: self.state.conn.clone(),
          node,
        });
      }
      Reply::Failed(error) => format!("KWin can't cast {name}: {error}"),
      Reply::Closed => format!("KWin closed the cast of {name} before it started"),
    };
    stream.close();
    self.event_queue.flush()?;
    bail!(error)
  }
}

impl Drop for Screencast {
  fn drop(&mut self) {
    tracing::debug!(node = self.node, "closing KWin screencast");
    self.stream.close();
    // the process may exit right after, and an unflushed close never reaches
    // KWin. a failed flush means the connection is gone, and KWin drops the
    // cast with it
    if let Err(e) = self.conn.flush() {
      tracing::debug!("flushing the screencast close: {e}");
    }
  }
}
