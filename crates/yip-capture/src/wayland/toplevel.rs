//! per-window capture via the portable ext toplevel source
//!
//! captures through `ext-foreign-toplevel-image-capture-source-manager-v1`,
//! addressed by the ext-foreign-toplevel-list identifier. the fallback when
//! the Hyprland-native path in `hyprland.rs` isn't available or the picker
//! only resolved a wayland identifier. toplevel sessions ride the same
//! ext-image-copy-capture machinery as output captures, so the dmabuf
//! negotiation (and its shm fallback) is entirely shared

use anyhow::Result;
use wayland_client::EventQueue;

use crate::{ModifierQuery, OutputCapture};

use super::{
  Bindings, CaptureSession, ExtCapture, OutputPath, SessionState, State, TOPLEVEL_SESSION_ID,
  WaylandCapturer, cursor_opts,
};

impl Bindings {
  /// opens an image-copy-capture session on a toplevel
  ///
  /// opens one session against the ext toplevel source manager, keyed by
  /// [`TOPLEVEL_SESSION_ID`]. both the dmabuf and shm drivers consume the
  /// result. each attempt opens a fresh session because the drive functions
  /// tear theirs down on every exit
  fn open_ext_toplevel_session(
    &self,
    event_queue: &mut EventQueue<State>,
    state: &mut State,
    identifier: &str,
    include_cursor: bool,
  ) -> Result<Vec<CaptureSession>> {
    // flush any closed events so we don't try to use a stale handle
    event_queue.roundtrip(state)?;
    let OutputPath::Ext(ExtCapture {
      capture_mgr,
      toplevel_source_mgr: Some(toplevel_source_mgr),
      ..
    }) = &self.output_path
    else {
      anyhow::bail!(
        "compositor does not advertise ext-foreign-toplevel-image-capture-source-manager-v1"
      );
    };
    let handle = state.toplevel(identifier).ok_or_else(|| {
      anyhow::anyhow!("toplevel {identifier:?} is no longer mapped or was never seen")
    })?;
    let opts = cursor_opts(include_cursor);
    let id = TOPLEVEL_SESSION_ID;
    state.sessions.insert(id, SessionState::default());
    let source = toplevel_source_mgr.create_source(&handle, &self.qh, ());
    let session = capture_mgr.create_session(&source, opts, &self.qh, id);
    Ok(vec![(id, source, session)])
  }
}

impl WaylandCapturer {
  /// captures a window via the ext toplevel source, dmabuf first
  ///
  /// captures against `ext-foreign-toplevel-image-capture-source-manager-v1`,
  /// dmabuf first, then a fresh shm session like the output path
  pub(super) fn capture_ext_toplevel(
    &mut self,
    identifier: &str,
    modifier_query: Option<ModifierQuery<'_>>,
    include_cursor: bool,
  ) -> Result<OutputCapture> {
    let Self {
      bindings,
      state,
      event_queue,
      ..
    } = self;
    if let Some(query) = modifier_query
      && let Some(linux_dmabuf) = &bindings.linux_dmabuf
    {
      let sessions =
        bindings.open_ext_toplevel_session(event_queue, state, identifier, include_cursor)?;
      if let Some(mut captures) =
        bindings.drive_dmabuf_capture(linux_dmabuf, sessions, event_queue, state, query)?
      {
        let capture = captures.pop().expect("single-session dmabuf capture");
        tracing::debug!(
          width = capture.handle.width,
          height = capture.handle.height,
          "captured window over dmabuf",
        );
        return Ok(OutputCapture::from_toplevel_dmabuf(
          capture.handle,
          capture.transform,
        ));
      }
    }
    let sessions =
      bindings.open_ext_toplevel_session(event_queue, state, identifier, include_cursor)?;
    let picture = bindings
      .drive_shm_capture(sessions, event_queue, state)?
      .pop()
      .expect("single-session shm capture");
    tracing::debug!(
      width = picture.width,
      height = picture.height,
      "captured window over shm",
    );
    Ok(OutputCapture::from_toplevel_frame(picture))
  }
}
