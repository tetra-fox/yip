//! per-window capture via the portable
//! `ext-foreign-toplevel-image-capture-source-manager-v1`, addressed by
//! the ext-foreign-toplevel-list identifier. the fallback when the
//! Hyprland-native path in `hyprland.rs` isn't available or the picker
//! only resolved a wayland identifier. toplevel sessions ride the same
//! ext-image-copy-capture machinery as output captures, so the dmabuf
//! negotiation (and its shm fallback) is entirely shared

use anyhow::Result;

use crate::capture::{ModifierQuery, OutputCapture};

use super::{CaptureSession, SessionState, TOPLEVEL_SESSION_ID, WaylandCapturer, cursor_opts};

impl WaylandCapturer {
    /// open one image-copy-capture session against the ext toplevel
    /// source manager, keyed by [`TOPLEVEL_SESSION_ID`]. both the dmabuf
    /// and shm drivers consume the result; each attempt opens a fresh
    /// session because the drive functions tear theirs down on every exit
    fn open_ext_toplevel_session(
        &mut self,
        identifier: &str,
        include_cursor: bool,
    ) -> Result<Vec<CaptureSession>> {
        // flush any closed events so we don't try to use a stale handle
        self.roundtrip()?;
        let Some(toplevel_source_mgr) = self.bindings.toplevel_source_mgr.as_ref() else {
            anyhow::bail!("compositor does not advertise ext toplevel capture");
        };
        let handle = self
            .state
            .toplevels
            .values()
            .find(|t| t.ready && t.identifier == identifier)
            .map(|t| t.handle.clone())
            .ok_or_else(|| {
                anyhow::anyhow!("toplevel {identifier:?} is no longer mapped or was never seen")
            })?;
        let opts = cursor_opts(include_cursor);
        let id = TOPLEVEL_SESSION_ID;
        self.state.sessions.insert(id, SessionState::default());
        let source = toplevel_source_mgr.create_source(&handle, &self.bindings.qh, ());
        let session =
            self.bindings
                .capture_mgr
                .create_session(&source, opts, &self.bindings.qh, id);
        Ok(vec![(id, source, session)])
    }

    /// capture against `ext-foreign-toplevel-image-capture-source-manager-v1`.
    /// toplevel sessions ride the same ext-image-copy-capture machinery as
    /// outputs, so the dmabuf negotiation is entirely shared; any hiccup
    /// falls through to a fresh shm session, mirroring the output path
    pub(super) fn capture_ext_toplevel(
        &mut self,
        identifier: &str,
        modifier_query: Option<ModifierQuery<'_>>,
        include_cursor: bool,
    ) -> Result<OutputCapture> {
        if let Some(query) = modifier_query
            && self.bindings.dmabuf_available()
        {
            let sessions = self.open_ext_toplevel_session(identifier, include_cursor)?;
            if let Some(mut captures) = self.bindings.drive_dmabuf_capture(
                sessions,
                &mut self.event_queue,
                &mut self.state,
                query,
            )? {
                let capture = captures.pop().expect("single-session dmabuf capture");
                return Ok(OutputCapture::from_toplevel_dmabuf(
                    capture.handle,
                    capture.y_invert,
                ));
            }
        }
        let sessions = self.open_ext_toplevel_session(identifier, include_cursor)?;
        let mut pictures =
            self.bindings
                .drive_shm_capture(sessions, &mut self.event_queue, &mut self.state)?;
        Ok(OutputCapture::from_toplevel_frame(
            pictures.pop().expect("single-session shm capture"),
        ))
    }
}
