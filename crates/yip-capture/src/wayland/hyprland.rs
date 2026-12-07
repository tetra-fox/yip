//! Hyprland-native window capture by hyprctl address
//!
//! per-window capture via `hyprland-toplevel-export-v1`, addressed by the
//! hyprctl window address (no metadata-matching ambiguity), preferred over
//! the ext path in `toplevel.rs` whenever the picker resolved an address.
//! dmabuf first when the caller passes a modifier query, shm otherwise. the
//! export protocol names neither a DRM device nor a modifier list, so the
//! dmabuf attempt allocates on the device remembered from the preceding
//! output capture with every modifier the driver can sample, and a
//! compositor rejection at copy time drops to shm

use anyhow::{Context, Result};
use wayland_client::protocol::{wl_buffer, wl_shm, wl_shm_pool};

use crate::Picture;
use crate::dmabuf::{Allocator, DmabufHandle, fourcc_importable};
use crate::{BufferTransform, ModifierQuery, OutputCapture};

use super::dmabuf::allocate_wl_buffer;
use super::{HyprSessionState, WaylandCapturer, shm};

impl WaylandCapturer {
  /// captures the Hyprland window at `handle`
  ///
  /// Hyprland-native capture. `handle` is the truncated-to-u32 address from
  /// [`parse_hyprland_address`]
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
    self
      .hyprland_toplevel_shm(handle, include_cursor)
      .map(OutputCapture::from_toplevel_frame)
  }

  /// tries the dmabuf path for a Hyprland window
  ///
  /// `Ok(None)` means fall back to shm (no known DRM device, no dmabuf offer,
  /// unimportable format, allocation failure, or the compositor rejected the
  /// buffer). protocol-level failures are `Err`
  fn hyprland_toplevel_dmabuf(
    &mut self,
    handle: u32,
    query: ModifierQuery<'_>,
    include_cursor: bool,
  ) -> Result<Option<OutputCapture>> {
    // no DRM device seen on this connection yet means shm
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
    let result = (|| -> Result<Option<(DmabufHandle, BufferTransform)>> {
      // phase 1: wait for buffer_done (or failure)
      self.await_hyprland_buffer_done(handle)?;
      let Some((fourcc, width, height)) = self.state.hypr_session.as_ref().unwrap().dmabuf else {
        return Ok(None);
      };
      if width == 0 || height == 0 {
        anyhow::bail!("compositor advertised zero-sized dmabuf for hyprland export");
      }
      if !fourcc_importable(fourcc) {
        return Ok(None);
      }
      let modifiers = query(fourcc);
      if modifiers.is_empty() {
        return Ok(None);
      }
      let allocator = match Allocator::from_dev_t(dev) {
        Ok(a) => a,
        Err(e) => {
          tracing::warn!("dmabuf allocator init failed, falling back to shm: {e:#}");
          return Ok(None);
        }
      };
      let (dmabuf, buffer) = match allocate_wl_buffer(
        &allocator,
        &linux_dmabuf,
        &self.bindings.qh,
        width,
        height,
        fourcc,
        &modifiers,
      ) {
        Ok(pair) => pair,
        Err(e) => {
          tracing::warn!("dmabuf buffer for hyprland toplevel failed, falling back to shm: {e:#}");
          return Ok(None);
        }
      };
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
        tracing::warn!("hyprland export rejected the dmabuf, falling back to shm");
        return Ok(None);
      }
      Ok(Some((dmabuf, s.transform)))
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
    Ok(out.map(|(handle, transform)| OutputCapture::from_toplevel_dmabuf(handle, transform)))
  }

  /// blocks until the Hyprland frame announces its buffer layout
  ///
  /// fails when the compositor rejected the window address
  fn await_hyprland_buffer_done(&mut self, handle: u32) -> Result<()> {
    while {
      let s = self.state.hypr_session.as_ref().unwrap();
      !s.buffer_done && !s.failed
    } {
      self.event_queue.blocking_dispatch(&mut self.state)?;
    }
    if self.state.hypr_session.as_ref().unwrap().failed {
      anyhow::bail!(
        "hyprland-toplevel-export-v1 rejected window address {handle:#x}, \
         the window may have closed since the picker listed it"
      );
    }
    Ok(())
  }

  /// captures the Hyprland window at `handle` over shm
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
    let result = (|| -> Result<(MmapMut, usize, u32, u32, u32, wl_shm::Format, BufferTransform)> {
      // phase 1: wait for buffer_done (or failure)
      self.await_hyprland_buffer_done(handle)?;
      let (format, width, height, stride, pool_size) = {
        let s = self.state.hypr_session.as_ref().unwrap();
        let format = s.format.ok_or_else(|| {
          anyhow::anyhow!("compositor advertised no wl_shm format for hyprland toplevel export")
        })?;
        let pool_size = shm_pool_size(s.width, s.height, s.stride)?;
        (format, s.width, s.height, s.stride, pool_size)
      };
      // phase 2: allocate matching shm buffer + request copy
      let size = pool_size as usize;
      let fd = shm::create_memfd(&format!("{}-hypr-frame", crate::NAME), size)?;
      // SAFETY: the fd is a fresh memfd shared only with the compositor,
      // which writes it only between copy() and ready. the map is read
      // only after ready
      let mmap = unsafe { MmapMut::map_mut(&fd)? };
      let pool = self
        .bindings
        .shm
        .create_pool(fd.as_fd(), pool_size, &self.bindings.qh, ());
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
      Ok((mmap, size, width, height, stride, format, s.transform))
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
    let (mmap, size, width, height, stride, format, transform) = result?;
    roundtrip?;
    shm::decode_to_rgba(&mmap[..size], width, height, stride, format, transform)
  }
}

/// returns the shm pool's byte size for the announced layout
///
/// the compositor announces the layout, and it's checked before anything is
/// sized from it. decode reads `width * 4` bytes from each stride-spaced
/// row, and `wl_shm.create_pool` takes an i32
fn shm_pool_size(width: u32, height: u32, stride: u32) -> Result<i32> {
  if width == 0 || height == 0 {
    anyhow::bail!("compositor advertised a {width}x{height} buffer for hyprland export");
  }
  if u64::from(stride) < u64::from(width) * 4 {
    anyhow::bail!(
      "compositor advertised stride {stride} for hyprland export, too short for {width} pixels of 4 bytes"
    );
  }
  i32::try_from(u64::from(stride) * u64::from(height)).with_context(|| {
    format!("hyprland export's {stride}x{height} buffer is too large for a wl_shm pool")
  })
}

/// parses a hyprctl `address` into the protocol's u32 handle
///
/// the string is hex with an optional `0x` prefix. it's truncated to the low
/// 32 bits `hyprland-toplevel-export-v1` uses: Hyprland casts its CWindow
/// pointer to `uint32_t` and the protocol's `uint` arg passes that verbatim
pub(super) fn parse_hyprland_address(s: &str) -> Result<u32> {
  let trimmed = s.strip_prefix("0x").unwrap_or(s);
  let full =
    u64::from_str_radix(trimmed, 16).with_context(|| format!("not a hex integer: {s:?}"))?;
  Ok(full as u32)
}

#[cfg(test)]
mod tests {
  use super::shm_pool_size;

  #[test]
  fn shm_pool_size_rejects_layouts_decode_cant_read() {
    assert!(shm_pool_size(100, 10, 4).is_err());
    assert!(shm_pool_size(0, 10, 400).is_err());
    assert!(shm_pool_size(100, 0, 400).is_err());
    // fits u64 but not the i32 create_pool takes
    assert!(shm_pool_size(1 << 20, 1 << 12, 4 << 20).is_err());
  }

  #[test]
  fn shm_pool_size_accepts_padded_rows() {
    assert_eq!(shm_pool_size(100, 10, 400).unwrap(), 4000);
    assert_eq!(shm_pool_size(100, 10, 512).unwrap(), 5120);
  }
}
