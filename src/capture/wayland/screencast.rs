//! recording feeds on KWin, which has no ext-image-copy-capture-v1. KWin's
//! private `zkde_screencast_unstable_v1` protocol casts an output into a
//! PipeWire node, and the recorder reads the frames from that node. KWin 6.8
//! and later expose the global to any unsandboxed client, and leave the
//! asking process's own windows out of the cast.

use anyhow::{Result, bail};
use wayland_client::Connection;
use wayland_protocols_plasma::screencast::v1::client::{
  zkde_screencast_stream_unstable_v1::ZkdeScreencastStreamUnstableV1,
  zkde_screencast_unstable_v1::{Pointer, ZkdeScreencastUnstableV1},
};

use crate::capture::OutputInfo;

use super::WaylandCapturer;

/// KWin's answer to a stream request, folded in by the Dispatch handler
pub(in crate::capture) enum Reply {
  Created(u32),
  Failed(String),
  Closed,
}

/// a live KWin cast of one output. dropping it closes the cast, which ends
/// KWin's PipeWire stream
pub struct Screencast {
  stream: ZkdeScreencastStreamUnstableV1,
  conn: Connection,
  /// the PipeWire node KWin streams the output into
  pub node: u32,
}

impl WaylandCapturer {
  /// ask KWin to cast `output` and wait for the PipeWire node it streams into
  pub(super) fn open_screencast(
    &mut self,
    manager: &ZkdeScreencastUnstableV1,
    output: &OutputInfo,
    include_cursor: bool,
  ) -> Result<Screencast> {
    let resolved = self.state.resolve(std::slice::from_ref(output))?;
    let pointer = if include_cursor {
      Pointer::Embedded
    } else {
      Pointer::Hidden
    };
    self.state.screencast = None;
    let stream = manager.stream_output(&resolved[0].output, pointer.into(), &self.bindings.qh, ());
    let reply = loop {
      if let Some(reply) = self.state.screencast.take() {
        break reply;
      }
      self.event_queue.blocking_dispatch(&mut self.state)?;
    };
    let name = output.name.as_deref().unwrap_or("the output");
    let error = match reply {
      Reply::Created(node) => {
        return Ok(Screencast {
          stream,
          conn: self.conn.clone(),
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
    self.stream.close();
    // the process may exit right after, and an unflushed close never reaches
    // KWin. a failed flush means the connection is gone, and KWin drops the
    // cast with it
    if let Err(e) = self.conn.flush() {
      tracing::debug!("flushing the screencast close: {e}");
    }
  }
}
