//! DMA-BUF capture path: zero-copy from compositor framebuffer to our
//! process. Allocates a tiled buffer via gbm on the same DRM render node
//! the compositor picked, wraps it as a wl_buffer through linux-dmabuf-v1,
//! and hands the fd back to caller (`DmabufHandle`) for the picker / stitch
//! to import as a wgpu texture without any CPU touches.
//!
//! Falls back transparently: on any negotiation hiccup (no dmabuf-v1, multi-
//! GPU layout, no compositor/driver (fourcc, modifier) overlap, allocation
//! failure, multi-plane formats, compositor rejects the dmabuf at capture
//! time) this returns `Ok(None)` and the caller retries via the shm path

use std::os::fd::{AsFd, OwnedFd};

use anyhow::{Result, anyhow, bail};
use wayland_client::{
    EventQueue,
    protocol::{wl_buffer, wl_output},
};
use wayland_protocols::ext::image_copy_capture::v1::client::ext_image_copy_capture_frame_v1::ExtImageCopyCaptureFrameV1;
use wayland_protocols::wp::linux_dmabuf::zv1::client::zwp_linux_buffer_params_v1;

use crate::capture::dmabuf::{Allocator as DmabufAllocator, DmabufHandle, pick_dmabuf_format};

use super::{Bindings, CaptureSession, SessionState, State, WaylandOutput, cursor_opts};

/// per-output result of a successful dmabuf capture. pairs the dmabuf handle
/// (owns the fd + keeps the gbm BO alive) with the frame's effective transform
/// so the picker can flip y-inverted captures the same way the shm path does
pub struct DmabufCapture {
    pub handle: DmabufHandle,
    pub y_invert: bool,
}

impl Bindings {
    /// whether the compositor exposed linux-dmabuf-v1 at setup time. cheap;
    /// callers use this to decide whether to even try `capture_outputs_dmabuf`
    pub fn dmabuf_available(&self) -> bool {
        self.linux_dmabuf.is_some()
    }

    /// capture every output into a freshly-allocated dmabuf. all-or-nothing:
    /// if the compositor doesn't advertise dmabuf for every requested output,
    /// or if any gbm allocation fails, returns `Ok(None)` so the caller can
    /// fall back to [`Self::capture_outputs`] (shm). hard errors (protocol
    /// failures, dispatch errors) still propagate as `Err`.
    ///
    /// `driver_modifiers` queries the vulkan driver's supported modifier
    /// list for a given DRM fourcc. passed in as a closure so the capture
    /// trait stays decoupled from wgpu - the caller builds the closure
    /// from its own GPU state. implementation:
    /// see `crate::capture::dmabuf::driver_supported_modifiers`
    pub fn capture_outputs_dmabuf(
        &self,
        outputs: &[WaylandOutput],
        event_queue: &mut EventQueue<State>,
        state: &mut State,
        driver_modifiers: &dyn Fn(u32) -> Vec<u64>,
        include_cursor: bool,
    ) -> Result<Option<Vec<DmabufCapture>>> {
        if self.linux_dmabuf.is_none() {
            return Ok(None);
        }
        let opts = cursor_opts(include_cursor);
        let mut sessions = Vec::with_capacity(outputs.len());
        for info in outputs {
            let id = info.global_name;
            state.sessions.insert(id, SessionState::default());
            let source = self.source_mgr.create_source(&info.output, &self.qh, ());
            let session = self.capture_mgr.create_session(&source, opts, &self.qh, id);
            sessions.push((id, source, session));
        }
        self.drive_dmabuf_capture(sessions, event_queue, state, driver_modifiers)
    }

    /// run the negotiation, allocation and capture loop against a list of
    /// already-opened sessions. shared by the per-output and per-toplevel
    /// paths; only the source-creation step differs upstream. caller must
    /// ensure `self.linux_dmabuf` is `Some` before opening sessions
    pub(super) fn drive_dmabuf_capture(
        &self,
        sessions: Vec<CaptureSession>,
        event_queue: &mut EventQueue<State>,
        state: &mut State,
        driver_modifiers: &dyn Fn(u32) -> Vec<u64>,
    ) -> Result<Option<Vec<DmabufCapture>>> {
        let linux_dmabuf = self
            .linux_dmabuf
            .as_ref()
            .expect("caller must check linux_dmabuf before opening sessions");

        // phase 1: negotiate. await Done on each session, collect each
        // session's (dmabuf_device, dmabuf_formats). Identical shape to the
        // shm path so the teardown semantics line up
        while sessions.iter().any(|(id, _, _)| {
            let s = &state.sessions[id];
            !s.done && s.failed.is_none()
        }) {
            event_queue.blocking_dispatch(state)?;
        }
        for (id, _, _) in &sessions {
            if let Some(reason) = state.sessions[id].failed {
                bail!("session {id} failed during dmabuf negotiation: {reason:?}");
            }
        }

        // decide whether every session can go dmabuf. Single dev_t across all
        // outputs (shared GPU on a typical desktop); pick one (fourcc,
        // modifier-intersection) per session by intersecting the compositor's
        // advertised list with what the driver supports
        let mut chosen: Vec<(u64, u32, Vec<u64>)> = Vec::with_capacity(sessions.len());
        let mut common_dev: Option<u64> = None;
        for (id, _, _) in &sessions {
            let s = &state.sessions[id];
            let Some(dev) = s.dmabuf_device else {
                return Ok(self.dmabuf_negotiation_teardown(sessions, state, event_queue));
            };
            if let Some(prev) = common_dev
                && prev != dev
            {
                // multi-GPU layout; for v1 we punt to shm rather than try to
                // import dmabufs from a different render node into wgpu's gpu
                return Ok(self.dmabuf_negotiation_teardown(sessions, state, event_queue));
            }
            common_dev = Some(dev);
            let Some((fourcc, mods)) = pick_dmabuf_format(&s.dmabuf_formats, driver_modifiers)
            else {
                if tracing::enabled!(tracing::Level::DEBUG) {
                    let advertised: Vec<String> = s
                        .dmabuf_formats
                        .iter()
                        .map(|(f, m)| {
                            format!(
                                "fourcc={:#x} mods=[{}]",
                                f,
                                m.iter()
                                    .map(|m| format!("{m:#x}"))
                                    .collect::<Vec<_>>()
                                    .join(", ")
                            )
                        })
                        .collect();
                    tracing::debug!(
                        output = id,
                        advertised = advertised.join("; "),
                        "dmabuf: no (fourcc, modifier) overlap; falling back to shm",
                    );
                }
                return Ok(self.dmabuf_negotiation_teardown(sessions, state, event_queue));
            };
            if tracing::enabled!(tracing::Level::DEBUG) {
                tracing::debug!(
                    output = id,
                    fourcc = format!("{fourcc:#x}"),
                    intersection_mods = mods
                        .iter()
                        .map(|m| format!("{m:#x}"))
                        .collect::<Vec<_>>()
                        .join(", "),
                    "dmabuf picked format",
                );
            }
            chosen.push((dev, fourcc, mods));
        }

        // phase 2: allocate + attach + capture. Build per-output dmabufs via
        // gbm, wrap as wl_buffer via linux-dmabuf params, attach to a frame,
        // fire capture
        let dev = common_dev.expect("at least one session implies a dev_t");
        let allocator = match DmabufAllocator::from_dev_t(dev) {
            Ok(a) => a,
            Err(e) => {
                tracing::warn!("dmabuf allocator init failed ({e:#}); falling back to shm");
                return Ok(self.dmabuf_negotiation_teardown(sessions, state, event_queue));
            }
        };

        struct PerCapture {
            id: u32,
            width: u32,
            height: u32,
            fourcc: u32,
            modifier: u64,
            stride: u32,
            offset: u32,
            // dup of the gbm bo's fd, kept for the dmabuf import path. gbm's
            // fd() dups each call; the gbm BO itself is dropped after we
            // extract this fd because dmabuf memory is kernel-refcounted via
            // the fds, not via the BO's userspace bookkeeping
            fd_for_import: OwnedFd,
            buffer: wl_buffer::WlBuffer,
            frame: ExtImageCopyCaptureFrameV1,
        }
        let mut per_capture: Vec<PerCapture> = Vec::with_capacity(sessions.len());
        for ((id, _source, session), (_dev, fourcc, mods)) in sessions.iter().zip(chosen.iter()) {
            let s = &state.sessions[id];
            if s.width == 0 || s.height == 0 {
                bail!("compositor advertised zero-sized dmabuf for session {id}");
            }
            let width = s.width;
            let height = s.height;
            let bo = match allocator.allocate(width, height, *fourcc, mods) {
                Ok(bo) => bo,
                Err(e) => {
                    tracing::warn!(
                        "gbm allocate failed for output {id} \
                         ({width}x{height} fourcc={fourcc:#x}): {e:#}; falling back to shm"
                    );
                    drop(per_capture);
                    return Ok(self.dmabuf_negotiation_teardown(sessions, state, event_queue));
                }
            };
            if bo.plane_count() != 1 {
                tracing::warn!(
                    planes = bo.plane_count(),
                    "compositor's chosen format yielded multi-plane buffer; \
                     dmabuf path only handles single-plane formats; falling back to shm",
                );
                drop(bo);
                drop(per_capture);
                return Ok(self.dmabuf_negotiation_teardown(sessions, state, event_queue));
            }
            let stride = bo.stride_for_plane(0);
            let offset = bo.offset(0);
            let modifier: u64 = bo.modifier().into();
            let fd_for_wayland = bo.fd_for_plane(0).map_err(|e| anyhow!("gbm fd: {e}"))?;
            let fd_for_import = bo.fd_for_plane(0).map_err(|e| anyhow!("gbm fd: {e}"))?;

            // wrap dmabuf as wl_buffer via params + create_immed
            let params = linux_dmabuf.create_params(&self.qh, ());
            params.add(
                fd_for_wayland.as_fd(),
                0,
                offset,
                stride,
                (modifier >> 32) as u32,
                (modifier & 0xFFFF_FFFF) as u32,
            );
            let buffer = params.create_immed(
                width as i32,
                height as i32,
                *fourcc,
                zwp_linux_buffer_params_v1::Flags::empty(),
                &self.qh,
                (),
            );
            params.destroy();
            // wayland dupped the fd internally - drop ours now
            drop(fd_for_wayland);
            // gbm BO bookkeeping no longer needed: the compositor (via its
            // wl_buffer dup) and `fd_for_import` are both independent
            // kernel-level refcounts to the same memory. Dropping the BO
            // closes its internal fd; the memory stays alive via the other
            // refs and is freed when the last fd closes (after wgpu drops
            // the imported texture and our drop_cb calls vkFreeMemory)
            drop(bo);

            let frame = session.create_frame(&self.qh, *id);
            frame.attach_buffer(&buffer);
            frame.damage_buffer(0, 0, width as i32, height as i32);
            frame.capture();

            per_capture.push(PerCapture {
                id: *id,
                width,
                height,
                fourcc: *fourcc,
                modifier,
                stride,
                offset,
                fd_for_import,
                buffer,
                frame,
            });
        }

        if tracing::enabled!(tracing::Level::TRACE) {
            for p in &per_capture {
                let advertised = &state.sessions[&p.id].dmabuf_formats;
                let chosen_mods: Vec<u64> = advertised
                    .iter()
                    .find(|(f, _)| *f == p.fourcc)
                    .map(|(_, m)| m.clone())
                    .unwrap_or_default();
                tracing::trace!(
                    output = p.id,
                    fourcc = format!("{:#x}", p.fourcc),
                    chosen_mod = format!("{:#x}", p.modifier),
                    stride = p.stride,
                    offset = p.offset,
                    advertised_mods = chosen_mods
                        .iter()
                        .map(|m| format!("{m:#x}"))
                        .collect::<Vec<_>>()
                        .join(", "),
                    "dmabuf attach",
                );
            }
        }

        // phase 3: await Ready on every frame
        while per_capture.iter().any(|p| {
            let s = &state.sessions[&p.id];
            !s.ready && s.failed.is_none()
        }) {
            event_queue.blocking_dispatch(state)?;
        }
        // capture-side failure (compositor rejected our dmabuf) is recoverable
        // - tear down and let the caller fall back to shm. only protocol-level
        // failures bail
        for p in &per_capture {
            if let Some(reason) = state.sessions[&p.id].failed {
                tracing::warn!(
                    output = p.id,
                    reason = ?reason,
                    "compositor rejected dmabuf; falling back to shm",
                );
                for p in &per_capture {
                    p.frame.destroy();
                    p.buffer.destroy();
                }
                drop(per_capture);
                return Ok(self.dmabuf_negotiation_teardown(sessions, state, event_queue));
            }
        }

        // consume per_capture by value, moving each bo + fd into a DmabufHandle
        // and destroying its frame/buffer along the way
        let mut results: Vec<DmabufCapture> = Vec::with_capacity(per_capture.len());
        for p in per_capture {
            let y_invert = matches!(
                state.sessions[&p.id].transform,
                Some(wl_output::Transform::Flipped180)
            );
            p.frame.destroy();
            p.buffer.destroy();
            results.push(DmabufCapture {
                handle: DmabufHandle {
                    fd: p.fd_for_import,
                    width: p.width,
                    height: p.height,
                    stride: p.stride,
                    offset: p.offset,
                    fourcc: p.fourcc,
                    modifier: p.modifier,
                },
                y_invert,
            });
        }
        for (_, _, session) in &sessions {
            session.destroy();
        }
        for (_, source, _) in &sessions {
            source.destroy();
        }
        event_queue.roundtrip(state)?;
        state.sessions.clear();
        Ok(Some(results))
    }

    /// teardown helper used by the dmabuf path when negotiation rejects the
    /// dmabuf attempt and we want to fall back to shm. destroys the sessions
    /// and sources and clears the session map. the caller will re-create them
    /// in the shm path
    fn dmabuf_negotiation_teardown(
        &self,
        sessions: Vec<CaptureSession>,
        state: &mut State,
        event_queue: &mut EventQueue<State>,
    ) -> Option<Vec<DmabufCapture>> {
        for (_, _, session) in &sessions {
            session.destroy();
        }
        for (_, source, _) in &sessions {
            source.destroy();
        }
        drop(sessions);
        let _ = event_queue.roundtrip(state);
        state.sessions.clear();
        None
    }
}
