//! SHM (`wl_shm`) capture path: allocates a CPU-side memfd per output, asks
//! the compositor to memcpy frames into it, then converts each output's
//! buffer to RGBA on a rayon pool. Slower than the dmabuf path (forced GPU->
//! CPU readback in the compositor), but works on every compositor that
//! implements `ext-image-copy-capture-v1` and needs no driver bits

use std::ffi::CString;
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};

use anyhow::{Context, Result, bail};
use memmap2::MmapMut;
use rayon::prelude::*;
use wayland_client::{
    EventQueue,
    protocol::{wl_buffer, wl_output, wl_shm, wl_shm_pool},
};
use wayland_protocols::ext::image_copy_capture::v1::client::ext_image_copy_capture_frame_v1::ExtImageCopyCaptureFrameV1;

use crate::NAME;
use crate::image::Picture;

use super::{Bindings, CaptureSession, SessionState, State, WaylandOutput, cursor_opts};

impl Bindings {
    /// capture every passed output in parallel. all sessions are created up
    /// front, then all frames are kicked off together, then we wait for every
    /// ready event before tearing down. wall time on multi-monitor setups
    /// drops from `sum(per-monitor)` to roughly `max(per-monitor)`
    pub fn capture_outputs(
        &self,
        outputs: &[WaylandOutput],
        event_queue: &mut EventQueue<State>,
        state: &mut State,
        include_cursor: bool,
    ) -> Result<Vec<Picture>> {
        let opts = cursor_opts(include_cursor);
        let mut sessions = Vec::with_capacity(outputs.len());
        for info in outputs {
            let id = info.global_name;
            state.sessions.insert(id, SessionState::default());
            let source = self.source_mgr.create_source(&info.output, &self.qh, ());
            let session = self.capture_mgr.create_session(&source, opts, &self.qh, id);
            sessions.push((id, source, session));
        }
        self.drive_shm_capture(sessions, event_queue, state)
    }

    /// run the capture+decode loop against a list of already-opened sessions.
    /// shared by the per-output path and the per-toplevel path; the only
    /// difference between the two is what kind of capture source the
    /// session was created from
    pub(super) fn drive_shm_capture(
        &self,
        sessions: Vec<CaptureSession>,
        event_queue: &mut EventQueue<State>,
        state: &mut State,
    ) -> Result<Vec<Picture>> {
        // wait until every session has reported BufferSize / ShmFormat / Done
        while sessions.iter().any(|(id, _, _)| {
            let s = &state.sessions[id];
            !s.done && s.failed.is_none()
        }) {
            event_queue.blocking_dispatch(state)?;
        }
        for (id, _, _) in &sessions {
            if let Some(reason) = state.sessions[id].failed {
                bail!("session {id} failed during negotiation: {reason:?}");
            }
        }

        struct PerCapture {
            id: u32,
            width: u32,
            height: u32,
            stride: u32,
            format: wl_shm::Format,
            size: usize,
            mmap: MmapMut,
            pool: wl_shm_pool::WlShmPool,
            buffer: wl_buffer::WlBuffer,
            frame: ExtImageCopyCaptureFrameV1,
        }
        let mut per_capture = Vec::with_capacity(sessions.len());
        for (id, _source, session) in &sessions {
            let s = &state.sessions[id];
            if s.width == 0 || s.height == 0 {
                bail!("compositor advertised zero-sized buffer for session {id}");
            }
            let format = pick_format(&s.formats).context(
                "compositor offered no supported shm format (need ARGB/XRGB/ABGR/XBGR 8888)",
            )?;
            let width = s.width;
            let height = s.height;
            let stride = width * 4;
            let size = (stride as usize) * (height as usize);

            let fd = create_memfd(&format!("{NAME}-frame"), size)?;
            let mmap = unsafe { MmapMut::map_mut(&fd)? };
            let pool = self.shm.create_pool(fd.as_fd(), size as i32, &self.qh, ());
            let buffer = pool.create_buffer(
                0,
                width as i32,
                height as i32,
                stride as i32,
                format,
                &self.qh,
                (),
            );
            let frame = session.create_frame(&self.qh, *id);
            frame.attach_buffer(&buffer);
            frame.damage_buffer(0, 0, width as i32, height as i32);
            frame.capture();

            per_capture.push(PerCapture {
                id: *id,
                width,
                height,
                stride,
                format,
                size,
                mmap,
                pool,
                buffer,
                frame,
            });
        }

        while per_capture.iter().any(|p| {
            let s = &state.sessions[&p.id];
            !s.ready && s.failed.is_none()
        }) {
            event_queue.blocking_dispatch(state)?;
        }

        // pre-check failures serially so we can bail with the right session id,
        // then parallelize the actual decode work across rayon's pool. each 4K
        // decode is ~3-5ms on its own thread; multi-monitor goes from
        // sum(per-monitor) to roughly max(per-monitor) wall time.
        // per_capture is built in the same order as `outputs`, so the slice
        // index is the output index - no separate id->index lookup needed
        let y_inverts: Vec<bool> = per_capture
            .iter()
            .map(|p| {
                let s = &state.sessions[&p.id];
                if let Some(reason) = s.failed {
                    bail!("capture for session {} failed: {reason:?}", p.id);
                }
                Ok(matches!(
                    s.transform,
                    Some(wl_output::Transform::Flipped180)
                ))
            })
            .collect::<Result<_>>()?;

        let frames: Vec<Picture> = per_capture
            .par_iter()
            .zip(y_inverts.par_iter())
            .map(|(p, &y_invert)| -> Result<Picture> {
                let rgba = decode_to_rgba(
                    &p.mmap[..p.size],
                    p.width,
                    p.height,
                    p.stride,
                    p.format,
                    y_invert,
                )?;
                Ok(Picture {
                    rgba,
                    width: p.width,
                    height: p.height,
                })
            })
            .collect::<Result<Vec<_>>>()?;

        // tear down in dependency order, then a single roundtrip so the
        // compositor fully cleans up before the next capture starts. without
        // this, sequential captures from the same client return empty buffers
        // for every output after the first (observed on Hyprland; other
        // compositors may not need the roundtrip but it's cheap insurance)
        for p in &per_capture {
            p.frame.destroy();
            p.buffer.destroy();
            p.pool.destroy();
        }
        for (_, _, session) in &sessions {
            session.destroy();
        }
        for (_, source, _) in &sessions {
            source.destroy();
        }
        drop(per_capture);
        event_queue.roundtrip(state)?;

        state.sessions.clear();

        Ok(frames)
    }
}

fn pick_format(offered: &[wl_shm::Format]) -> Option<wl_shm::Format> {
    [
        wl_shm::Format::Argb8888,
        wl_shm::Format::Xrgb8888,
        wl_shm::Format::Abgr8888,
        wl_shm::Format::Xbgr8888,
    ]
    .into_iter()
    .find(|p| offered.contains(p))
}

pub(super) fn create_memfd(name: &str, size: usize) -> Result<OwnedFd> {
    let cname = CString::new(name)?;
    let raw = unsafe { libc::memfd_create(cname.as_ptr(), libc::MFD_CLOEXEC) };
    if raw < 0 {
        bail!("memfd_create: {}", std::io::Error::last_os_error());
    }
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    let r = unsafe { libc::ftruncate(fd.as_raw_fd(), size as libc::off_t) };
    if r < 0 {
        bail!("ftruncate: {}", std::io::Error::last_os_error());
    }
    Ok(fd)
}

/// convert a compositor shm buffer to RGBA. wl_shm formats are little-endian
/// so the in-memory byte order is the reverse of the format name (Argb8888
/// -> B, G, R, A in memory). hoisting the format branch out of the per-pixel
/// loop turns the inner body into one of four tight loops LLVM can
/// auto-vectorize on a 33MB buffer
pub(super) fn decode_to_rgba(
    data: &[u8],
    width: u32,
    height: u32,
    stride: u32,
    format: wl_shm::Format,
    y_invert: bool,
) -> Result<Vec<u8>> {
    let w = width as usize;
    let h = height as usize;
    let row_bytes = w * 4;
    let stride = stride as usize;
    let mut rgba = vec![0u8; h * row_bytes];

    let src_row_of = |y: usize| -> usize {
        let sy = if y_invert { h - 1 - y } else { y };
        sy * stride
    };

    match format {
        wl_shm::Format::Argb8888 | wl_shm::Format::Xrgb8888 => {
            let force_alpha = matches!(format, wl_shm::Format::Xrgb8888);
            for y in 0..h {
                let src = &data[src_row_of(y)..src_row_of(y) + row_bytes];
                let dst = &mut rgba[y * row_bytes..(y + 1) * row_bytes];
                for (s, d) in src.chunks_exact(4).zip(dst.chunks_exact_mut(4)) {
                    d[0] = s[2];
                    d[1] = s[1];
                    d[2] = s[0];
                    d[3] = if force_alpha { 0xff } else { s[3] };
                }
            }
        }
        wl_shm::Format::Abgr8888 | wl_shm::Format::Xbgr8888 => {
            // memory order is already R, G, B, A; copy whole rows, then force
            // alpha for the X-variant
            let force_alpha = matches!(format, wl_shm::Format::Xbgr8888);
            for y in 0..h {
                let src = &data[src_row_of(y)..src_row_of(y) + row_bytes];
                let dst = &mut rgba[y * row_bytes..(y + 1) * row_bytes];
                dst.copy_from_slice(src);
                if force_alpha {
                    for px in dst.chunks_exact_mut(4) {
                        px[3] = 0xff;
                    }
                }
            }
        }
        other => bail!("unsupported shm format: {other:?}"),
    }
    Ok(rgba)
}
