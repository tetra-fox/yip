//! Hyprland-native per-window capture via `hyprland-toplevel-export-v1`,
//! addressed by the hyprctl window address (no metadata-matching
//! ambiguity), preferred over the ext path in `toplevel.rs` whenever the
//! picker resolved an address. dmabuf first when the caller passes a
//! modifier query, shm otherwise. the export protocol names neither a
//! DRM device nor a modifier list, so the dmabuf attempt allocates on
//! the device remembered from the preceding output capture with every
//! modifier our driver can sample, and a compositor rejection at copy
//! time drops to shm

use anyhow::{Context, Result, anyhow};
use wayland_client::protocol::{wl_buffer, wl_shm, wl_shm_pool};
use wayland_protocols::wp::linux_dmabuf::zv1::client::zwp_linux_buffer_params_v1;

use crate::capture::dmabuf::{Allocator, DmabufHandle, fourcc_importable};
use crate::capture::{ModifierQuery, OutputCapture};
use crate::image::Picture;

use super::{HyprSessionState, WaylandCapturer, shm};

impl WaylandCapturer {
    /// Hyprland-native capture via `hyprland-toplevel-export-v1`, `handle`
    /// being the truncated-to-u32 address from [`parse_hyprland_address`].
    /// dmabuf first when the caller can import one; shm when it can't,
    /// when the compositor offers no dmabuf layout, or when it rejects
    /// our buffer at copy time
    pub(super) fn capture_hyprland_toplevel(
        &mut self,
        handle: u32,
        modifier_query: Option<ModifierQuery<'_>>,
        include_cursor: bool,
    ) -> Result<OutputCapture> {
        if let Some(query) = modifier_query
            && let Some(capture) = self.hyprland_toplevel_dmabuf(handle, query, include_cursor)?
        {
            return Ok(capture);
        }
        self.hyprland_toplevel_shm(handle, include_cursor)
            .map(OutputCapture::from_toplevel_frame)
    }

    /// dmabuf attempt for the hyprland path. `Ok(None)` means fall back
    /// to shm (no known DRM device, no dmabuf offer, unimportable format,
    /// allocation failure, or the compositor rejected the buffer);
    /// protocol-level failures are `Err`
    fn hyprland_toplevel_dmabuf(
        &mut self,
        handle: u32,
        query: ModifierQuery<'_>,
        include_cursor: bool,
    ) -> Result<Option<OutputCapture>> {
        use std::os::fd::AsFd;

        // the export protocol never names a DRM device; allocate on the
        // one the preceding output capture negotiated. none seen on this
        // connection yet means shm
        let Some(dev) = self.state.last_dmabuf_dev else {
            return Ok(None);
        };
        // proxy clone: wire-object handles are cheap and this keeps the
        // binding out of the closure's &mut self captures
        let Some(linux_dmabuf) = self.bindings.linux_dmabuf.clone() else {
            return Ok(None);
        };
        let Some(mgr) = self.bindings.hypr_export_mgr.as_ref() else {
            anyhow::bail!("hyprland-toplevel-export-v1 not bound");
        };
        self.state.hypr_session = Some(HyprSessionState::default());
        let frame = mgr.capture_toplevel(i32::from(include_cursor), handle, &self.bindings.qh, ());
        // fallible flow in a closure so every exit shares the proxy
        // teardown + session-slot reset below, same as the shm driver
        let mut wl_buffer: Option<wl_buffer::WlBuffer> = None;
        let result = (|| -> Result<Option<(DmabufHandle, bool)>> {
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
            let Some((fourcc, width, height)) = self.state.hypr_session.as_ref().unwrap().dmabuf
            else {
                return Ok(None);
            };
            if width == 0 || height == 0 {
                anyhow::bail!("compositor advertised zero-sized dmabuf for hyprland export");
            }
            if !fourcc_importable(fourcc) {
                return Ok(None);
            }
            // no compositor modifier list either; offer everything our
            // driver can sample and let the compositor's copy reject the
            // buffer if its renderer can't write that layout (failed
            // event, recovered below as the shm fallback)
            let modifiers = query(fourcc);
            if modifiers.is_empty() {
                return Ok(None);
            }
            let allocator = match Allocator::from_dev_t(dev) {
                Ok(a) => a,
                Err(e) => {
                    tracing::warn!("dmabuf allocator init failed ({e:#}); falling back to shm");
                    return Ok(None);
                }
            };
            let bo = match allocator.allocate(width, height, fourcc, &modifiers) {
                Ok(bo) => bo,
                Err(e) => {
                    tracing::warn!(
                        "gbm allocate failed for hyprland toplevel \
                         ({width}x{height} fourcc={fourcc:#x}): {e:#}; falling back to shm"
                    );
                    return Ok(None);
                }
            };
            if bo.plane_count() != 1 {
                tracing::warn!(
                    planes = bo.plane_count(),
                    "multi-plane buffer for hyprland toplevel export; falling back to shm",
                );
                return Ok(None);
            }
            let stride = bo.stride_for_plane(0);
            let offset = bo.offset(0);
            let modifier: u64 = bo.modifier().into();
            let fd_for_wayland = bo.fd_for_plane(0).map_err(|e| anyhow!("gbm fd: {e}"))?;
            let fd_for_import = bo.fd_for_plane(0).map_err(|e| anyhow!("gbm fd: {e}"))?;
            let params = linux_dmabuf.create_params(&self.bindings.qh, ());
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
                fourcc,
                zwp_linux_buffer_params_v1::Flags::empty(),
                &self.bindings.qh,
                (),
            );
            params.destroy();
            // wayland dupped the fd internally; drop ours. the bo can go
            // too, dmabuf memory is kernel-refcounted via the fds
            drop(fd_for_wayland);
            drop(bo);
            // ignore_damage=1: damage tracking is for incremental
            // screencast, irrelevant for a one-shot capture
            frame.copy(&buffer, 1);
            wl_buffer = Some(buffer);
            // phase 2: wait for ready (or failure)
            while {
                let s = self.state.hypr_session.as_ref().unwrap();
                !s.ready && !s.failed
            } {
                self.event_queue.blocking_dispatch(&mut self.state)?;
            }
            let s = self.state.hypr_session.as_ref().unwrap();
            if s.failed {
                tracing::warn!("hyprland export rejected the dmabuf; falling back to shm");
                return Ok(None);
            }
            Ok(Some((
                DmabufHandle {
                    fd: fd_for_import,
                    width,
                    height,
                    stride,
                    offset,
                    fourcc,
                    modifier,
                },
                s.y_invert,
            )))
        })();
        frame.destroy();
        if let Some(buffer) = wl_buffer {
            buffer.destroy();
        }
        // roundtrip so the compositor finishes cleanup before the next
        // request (the shm retry creates a fresh frame right after)
        let roundtrip = self.event_queue.roundtrip(&mut self.state);
        self.state.hypr_session = None;
        // capture error wins over a teardown roundtrip error
        let out = result?;
        roundtrip?;
        Ok(out.map(|(handle, y_invert)| OutputCapture::from_toplevel_dmabuf(handle, y_invert)))
    }

    /// shm driver for the hyprland path. flow:
    /// 1. `capture_toplevel(handle)` creates a frame proxy
    /// 2. compositor sends `buffer` / `linux_dmabuf` / `buffer_done`; we
    ///    wait for buffer_done before allocating
    /// 3. allocate a memfd-backed wl_shm buffer matching the announced
    ///    format/size and call `frame.copy(buffer, ignore_damage=1)`
    /// 4. wait for `ready` (or `failed`) and decode the buffer to RGBA
    fn hyprland_toplevel_shm(&mut self, handle: u32, include_cursor: bool) -> Result<Picture> {
        use std::os::fd::AsFd;

        use memmap2::MmapMut;

        let Some(mgr) = self.bindings.hypr_export_mgr.as_ref() else {
            anyhow::bail!("hyprland-toplevel-export-v1 not bound");
        };
        self.state.hypr_session = Some(HyprSessionState::default());
        let frame = mgr.capture_toplevel(i32::from(include_cursor), handle, &self.bindings.qh, ());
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
