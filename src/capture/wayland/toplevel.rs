//! per-window (toplevel) capture for the Wayland backend. two protocol
//! paths, both producing a single CPU-side [`Picture`]:
//!
//! - Hyprland-native `hyprland-toplevel-export-v1`, addressed by the
//!   hyprctl window address (no metadata-matching ambiguity)
//! - portable `ext-foreign-toplevel-image-capture-source-manager-v1`,
//!   addressed by the ext-foreign-toplevel-list identifier
//!
//! [`WaylandCapturer::capture_toplevel`] in `capturer.rs` picks between them;
//! the two drivers live here. both are shm-only: a window buffer becomes one
//! Picture for the caller, so a dmabuf would just need a readback to RGBA
//! that wipes out the zero-copy win, and window buffers are small enough
//! that the shm decode is in the noise

use anyhow::{Context, Result};
use wayland_client::protocol::{wl_buffer, wl_shm, wl_shm_pool};

use crate::image::Picture;

use super::{HyprSessionState, SessionState, TOPLEVEL_SESSION_ID, WaylandCapturer, cursor_opts, shm};

impl WaylandCapturer {
    /// shm-only capture against
    /// `ext-foreign-toplevel-image-capture-source-manager-v1`. the fallback
    /// when the Hyprland-native path isn't available or the picker only has
    /// a wayland identifier
    pub(super) fn capture_ext_toplevel(
        &mut self,
        identifier: &str,
        include_cursor: bool,
    ) -> Result<Picture> {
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
        let sessions = vec![(id, source, session)];
        let mut pictures =
            self.bindings
                .drive_shm_capture(sessions, &mut self.event_queue, &mut self.state)?;
        Ok(pictures.pop().expect("single-session shm capture"))
    }

    /// Hyprland-native capture via `hyprland-toplevel-export-v1`. `handle`
    /// is the truncated-to-u32 address that [`parse_hyprland_address`]
    /// returned. flow:
    /// 1. `capture_toplevel(handle)` creates a frame proxy
    /// 2. compositor sends `buffer` / `buffer_done` (and ignored
    ///    `linux_dmabuf`); we wait for buffer_done before allocating
    /// 3. allocate a memfd-backed wl_shm buffer matching the announced
    ///    format/size and call `frame.copy(buffer, ignore_damage=1)`
    /// 4. wait for `ready` (or `failed`) and decode the buffer to RGBA
    pub(super) fn capture_hyprland_toplevel(
        &mut self,
        handle: u32,
        include_cursor: bool,
    ) -> Result<Picture> {
        use memmap2::MmapMut;
        use std::os::fd::AsFd;

        let Some(mgr) = self.bindings.hypr_export_mgr.as_ref() else {
            anyhow::bail!("hyprland-toplevel-export-v1 not bound");
        };
        self.state.hypr_session = Some(HyprSessionState::default());
        let frame = mgr.capture_toplevel(
            i32::from(include_cursor),
            handle,
            &self.bindings.qh,
            (),
        );
        // fallible flow in a closure so every error path shares the proxy
        // teardown + session-slot reset below. the daemon keeps this
        // connection alive, so a leaked frame would persist for its lifetime
        let mut shm_objects: Option<(wl_buffer::WlBuffer, wl_shm_pool::WlShmPool)> = None;
        let result = (|| -> Result<(MmapMut, usize, u32, u32, u32, wl_shm::Format, bool)> {
            // phase 1: wait for buffer_done (or failure)
            while {
                let s = self.state.hypr_session.as_ref().unwrap();
                !s.buffer_done && !s.failed
            } {
                self.event_queue.blocking_dispatch(&mut self.state)?;
            }
            if self.state.hypr_session.as_ref().unwrap().failed {
                anyhow::bail!(
                    "hyprland-toplevel-export-v1 rejected window address {handle:#x} \
                     (window may have closed since picker enumeration)"
                );
            }
            let (format, width, height, stride) = {
                let s = self.state.hypr_session.as_ref().unwrap();
                let format = s.format.ok_or_else(|| {
                    anyhow::anyhow!(
                        "compositor advertised no wl_shm format for hyprland toplevel export"
                    )
                })?;
                if s.width == 0 || s.height == 0 {
                    anyhow::bail!("compositor advertised zero-sized buffer for hyprland export");
                }
                (format, s.width, s.height, s.stride)
            };
            // phase 2: allocate matching shm buffer + request copy
            let size = (stride as usize) * (height as usize);
            let fd = shm::create_memfd(&format!("{}-hypr-frame", crate::NAME), size)?;
            // SAFETY: `fd` is a freshly-created memfd we own; nothing else
            // maps or writes to it. the resulting MmapMut lives until we
            // drop it after decode, so the address range stays valid
            let mmap = unsafe { MmapMut::map_mut(&fd)? };
            let pool =
                self.bindings
                    .shm
                    .create_pool(fd.as_fd(), size as i32, &self.bindings.qh, ());
            let buffer = pool.create_buffer(
                0,
                width as i32,
                height as i32,
                stride as i32,
                format,
                &self.bindings.qh,
                (),
            );
            // ignore_damage=1: damage tracking is for incremental
            // screencast, irrelevant for a one-shot capture
            frame.copy(&buffer, 1);
            shm_objects = Some((buffer, pool));
            // phase 3: wait for ready (or failure)
            while {
                let s = self.state.hypr_session.as_ref().unwrap();
                !s.ready && !s.failed
            } {
                self.event_queue.blocking_dispatch(&mut self.state)?;
            }
            let s = self.state.hypr_session.as_ref().unwrap();
            if s.failed {
                anyhow::bail!("hyprland-toplevel-export-v1 capture failed during copy");
            }
            Ok((mmap, size, width, height, stride, format, s.y_invert))
        })();
        frame.destroy();
        if let Some((buffer, pool)) = shm_objects {
            buffer.destroy();
            pool.destroy();
        }
        // roundtrip so the compositor finishes cleanup before the next
        // request, mirroring the shm path's teardown
        let roundtrip = self.event_queue.roundtrip(&mut self.state);
        self.state.hypr_session = None;
        // capture error wins over a teardown roundtrip error
        let (mmap, size, width, height, stride, format, y_invert) = result?;
        roundtrip?;
        let rgba = shm::decode_to_rgba(&mmap[..size], width, height, stride, format, y_invert)?;
        Ok(Picture {
            rgba,
            width,
            height,
        })
    }
}

/// parse a hyprctl `address` string (hex, optional `0x` prefix) and
/// truncate to the low 32 bits `hyprland-toplevel-export-v1` uses: Hyprland
/// casts its CWindow pointer to `uint32_t` and the protocol's `uint` arg
/// passes that verbatim
pub(super) fn parse_hyprland_address(s: &str) -> Result<u32> {
    let trimmed = s.strip_prefix("0x").unwrap_or(s);
    let full =
        u64::from_str_radix(trimmed, 16).with_context(|| format!("not a hex integer: {s:?}"))?;
    Ok(full as u32)
}
