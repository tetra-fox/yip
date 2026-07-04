//! continuous per-output dmabuf capture for recording. one
//! ext-image-copy-capture session stays alive for the whole recording
//! (the session model is built for repeated frames); the compositor
//! alternates between two gbm buffers, with a fresh frame proxy armed
//! per capture. single-threaded sequencing makes the double buffer
//! safe: the caller arms the other buffer only after consuming the
//! ready one, so the compositor never writes a buffer the gpu is
//! still sampling.
//!
//! recording has no shm fallback: a readback-decode-upload round trip
//! per frame can't hold 4k60, so a compositor that can't do dmabuf
//! can't record. the error says so instead of degrading

use std::os::fd::AsFd;
use std::time::Instant;

use anyhow::{Context, Result, anyhow, bail};
use wayland_client::protocol::wl_buffer;
use wayland_protocols::ext::image_capture_source::v1::client::ext_image_capture_source_v1::ExtImageCaptureSourceV1;
use wayland_protocols::ext::image_copy_capture::v1::client::{
    ext_image_copy_capture_frame_v1::ExtImageCopyCaptureFrameV1,
    ext_image_copy_capture_session_v1::ExtImageCopyCaptureSessionV1,
};
use wayland_protocols::wp::linux_dmabuf::zv1::client::zwp_linux_buffer_params_v1;

use crate::capture::dmabuf::{Allocator, DmabufHandle, pick_dmabuf_format};
use crate::capture::{ModifierQuery, OutputInfo};

use super::{SessionState, TOPLEVEL_SESSION_ID, WaylandCapturer, cursor_opts};

/// how many buffers the compositor rotates through. two suffices for
/// the arm-after-consume sequencing; a third would only matter if the
/// consumer overlapped reads across ticks, which the recording loop
/// doesn't
pub const STREAM_BUFFERS: usize = 2;

/// a live recording stream on one output. exclusive-borrows the
/// capturer: recording never captures anything else concurrently, and
/// the borrow keeps the screenshot paths from clearing this session's
/// state out from under it
pub struct OutputStream<'a> {
    cap: &'a mut WaylandCapturer,
    session_id: u32,
    source: ExtImageCaptureSourceV1,
    session: ExtImageCopyCaptureSessionV1,
    buffers: [wl_buffer::WlBuffer; STREAM_BUFFERS],
    /// import descriptions for the two buffers, handed to the caller
    /// once (the fds are consumed by the wgpu import)
    handles: Option<[DmabufHandle; STREAM_BUFFERS]>,
    /// the in-flight frame proxy and which buffer it captures into
    armed: Option<(ExtImageCopyCaptureFrameV1, usize)>,
    pub width: u32,
    pub height: u32,
}

impl WaylandCapturer {
    /// open a recording stream on `output`. negotiates the session's
    /// dmabuf format against the driver's modifiers, allocates the
    /// buffer pair, and leaves the stream ready to arm
    pub fn open_output_stream(
        &mut self,
        output: &OutputInfo,
        modifier_query: ModifierQuery<'_>,
        include_cursor: bool,
    ) -> Result<OutputStream<'_>> {
        let resolved = self.resolve(std::slice::from_ref(output))?;
        let info = &resolved[0];
        let id = info.global_name;
        let output = info.output.clone();
        self.open_stream_from(
            |cap| {
                Ok(cap
                    .bindings
                    .source_mgr
                    .create_source(&output, &cap.bindings.qh, ()))
            },
            id,
            modifier_query,
            include_cursor,
        )
    }

    /// like [`Self::open_output_stream`] for a window, via the ext
    /// foreign-toplevel source addressed by its ext-foreign-toplevel-list
    /// identifier. the session machinery past the source is identical.
    /// windows only get the ext path (the session model is what makes
    /// continuous capture work); hyprland-toplevel-export stays
    /// screenshot-only
    pub fn open_toplevel_stream(
        &mut self,
        identifier: &str,
        modifier_query: ModifierQuery<'_>,
        include_cursor: bool,
    ) -> Result<OutputStream<'_>> {
        // flush any closed events so we don't use a stale handle
        self.roundtrip()?;
        let handle = self
            .state
            .toplevels
            .values()
            .find(|t| t.ready && t.identifier == identifier)
            .map(|t| t.handle.clone())
            .ok_or_else(|| {
                anyhow!("toplevel {identifier:?} is no longer mapped or was never seen")
            })?;
        self.open_stream_from(
            |cap| {
                let mgr =
                    cap.bindings.toplevel_source_mgr.as_ref().ok_or_else(|| {
                        anyhow!("compositor does not advertise ext toplevel capture")
                    })?;
                Ok(mgr.create_source(&handle, &cap.bindings.qh, ()))
            },
            TOPLEVEL_SESSION_ID,
            modifier_query,
            include_cursor,
        )
    }

    /// shared body: create the session on a source, negotiate, allocate
    /// the buffer pair
    fn open_stream_from(
        &mut self,
        make_source: impl FnOnce(&Self) -> Result<ExtImageCaptureSourceV1>,
        id: u32,
        modifier_query: ModifierQuery<'_>,
        include_cursor: bool,
    ) -> Result<OutputStream<'_>> {
        if self.bindings.linux_dmabuf.is_none() {
            bail!("compositor does not advertise linux-dmabuf; recording needs dmabuf capture");
        }
        let source = make_source(self)?;
        self.state.sessions.insert(id, SessionState::default());
        let session = self.bindings.capture_mgr.create_session(
            &source,
            cursor_opts(include_cursor),
            &self.bindings.qh,
            id,
        );

        // negotiation: await Done, then resolve device + format the same
        // way the one-shot dmabuf path does, minus its multi-output and
        // shm-fallback shapes
        let setup = (|| -> Result<[(DmabufHandle, wl_buffer::WlBuffer); STREAM_BUFFERS]> {
            while {
                let s = &self.state.sessions[&id];
                !s.done && s.failed.is_none()
            } {
                self.event_queue.blocking_dispatch(&mut self.state)?;
            }
            let s = &self.state.sessions[&id];
            if let Some(reason) = s.failed {
                bail!("capture session failed during negotiation: {reason:?}");
            }
            let (width, height) = (s.width, s.height);
            if width == 0 || height == 0 {
                bail!("compositor advertised a zero-sized capture buffer");
            }
            let dev = s
                .dmabuf_device
                .context("compositor offered no dmabuf device for this output")?;
            let (fourcc, modifiers) = pick_dmabuf_format(&s.dmabuf_formats, modifier_query)
                .context("no (fourcc, modifier) overlap between compositor and driver")?;
            let allocator = Allocator::from_dev_t(dev)?;
            let linux_dmabuf = self
                .bindings
                .linux_dmabuf
                .as_ref()
                .expect("checked at entry");

            let mut out: Vec<(DmabufHandle, wl_buffer::WlBuffer)> =
                Vec::with_capacity(STREAM_BUFFERS);
            for _ in 0..STREAM_BUFFERS {
                let bo = allocator.allocate(width, height, fourcc, &modifiers)?;
                if bo.plane_count() != 1 {
                    bail!("multi-plane buffer from gbm; recording handles single-plane only");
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
                // wayland dupped the fd internally; the bo can go too,
                // dmabuf memory is kernel-refcounted via the fds
                drop(fd_for_wayland);
                drop(bo);
                out.push((
                    DmabufHandle {
                        fd: fd_for_import,
                        width,
                        height,
                        stride,
                        offset,
                        fourcc,
                        modifier,
                    },
                    buffer,
                ));
            }
            Ok(out
                .try_into()
                .unwrap_or_else(|_| unreachable!("built exactly STREAM_BUFFERS entries")))
        })();

        let pairs = match setup {
            Ok(pairs) => pairs,
            Err(e) => {
                // the stream never existed; tear the session down so a
                // fallback screenshot on this connection isn't poisoned
                session.destroy();
                source.destroy();
                let _ = self.event_queue.roundtrip(&mut self.state);
                self.state.sessions.remove(&id);
                return Err(e);
            }
        };

        let mut handles = Vec::with_capacity(STREAM_BUFFERS);
        let mut buffers = Vec::with_capacity(STREAM_BUFFERS);
        for (handle, buffer) in pairs {
            handles.push(handle);
            buffers.push(buffer);
        }
        let (width, height) = {
            let s = &self.state.sessions[&id];
            (s.width, s.height)
        };
        Ok(OutputStream {
            cap: self,
            session_id: id,
            source,
            session,
            buffers: buffers
                .try_into()
                .unwrap_or_else(|_| unreachable!("exactly STREAM_BUFFERS buffers")),
            handles: Some(
                handles
                    .try_into()
                    .unwrap_or_else(|_| unreachable!("exactly STREAM_BUFFERS handles")),
            ),
            armed: None,
            width,
            height,
        })
    }
}

impl OutputStream<'_> {
    /// whether the newest frame arrived y-inverted (compositor
    /// Transform::Flipped180). per-session in practice; read after a
    /// ready so the transform event has landed
    pub fn y_invert(&self) -> bool {
        matches!(
            self.cap.state.sessions[&self.session_id].transform,
            Some(wayland_client::protocol::wl_output::Transform::Flipped180)
        )
    }

    /// the import descriptions for the buffer pair, in arm-index order.
    /// callable once; the fds transfer to the gpu import
    pub const fn take_handles(&mut self) -> [DmabufHandle; STREAM_BUFFERS] {
        self.handles.take().expect("take_handles called once")
    }

    /// request the next frame into buffer `index`. the compositor
    /// writes it and signals ready; exactly one frame may be armed at
    /// a time
    pub fn arm(&mut self, index: usize) -> Result<()> {
        assert!(self.armed.is_none(), "one armed frame at a time");
        let s = self
            .cap
            .state
            .sessions
            .get_mut(&self.session_id)
            .expect("stream session is registered");
        // ready/failed are per-frame; reset before reuse
        s.ready = false;
        s.failed = None;
        let frame = self
            .session
            .create_frame(&self.cap.bindings.qh, self.session_id);
        frame.attach_buffer(&self.buffers[index]);
        frame.damage_buffer(0, 0, self.width as i32, self.height as i32);
        frame.capture();
        self.cap.event_queue.flush()?;
        self.armed = Some((frame, index));
        Ok(())
    }

    /// pump events until the armed frame completes or `deadline`
    /// passes. `Ok(Some(index))` hands back the buffer the compositor
    /// just finished writing; `Ok(None)` means deadline (frame stays
    /// armed). the socket is drained with a zero timeout even when the
    /// deadline has already passed: a consumer running slower than the
    /// frame rate (debug builds, encoder hiccups) arrives here with
    /// every deadline expired, and returning early without reading
    /// would pin the recording to the last frame ever read. a frame
    /// failure or session stop is fatal: recording has no fallback
    /// path, per the module doc
    pub fn wait_ready(&mut self, deadline: Instant) -> Result<Option<usize>> {
        if self.armed.is_none() {
            bail!("wait_ready without an armed frame");
        }
        let mut final_pass = false;
        loop {
            self.cap.event_queue.dispatch_pending(&mut self.cap.state)?;
            let s = &self.cap.state.sessions[&self.session_id];
            if let Some(reason) = s.failed {
                bail!(
                    "capture failed mid-recording: {reason:?} (source resized, \
                     closed, or unplugged?)"
                );
            }
            if s.ready {
                let (frame, index) = self.armed.take().expect("checked at entry");
                frame.destroy();
                return Ok(Some(index));
            }
            if final_pass {
                return Ok(None);
            }
            self.cap.event_queue.flush()?;
            let remaining = deadline.saturating_duration_since(Instant::now());
            // an expired deadline still gets one non-blocking drain +
            // dispatch pass before giving up
            final_pass = remaining.is_zero();
            let Some(guard) = self.cap.event_queue.prepare_read() else {
                // events already queued; dispatch them before deciding
                continue;
            };
            let timeout_ms = remaining.as_millis().min(i32::MAX as u128) as i32;
            let mut pfd = libc::pollfd {
                fd: std::os::fd::AsRawFd::as_raw_fd(&guard.connection_fd()),
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: one valid pollfd, timeout in ms; EINTR retries via
            // the outer loop
            let n = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
            if n > 0 {
                // events readable; a failed read means another thread won
                // the race, which can't happen on this single-threaded
                // connection, so surface real errors
                if let Err(e) = guard.read()
                    && !matches!(
                        e,
                        wayland_client::backend::WaylandError::Io(ref io)
                            if io.kind() == std::io::ErrorKind::WouldBlock
                    )
                {
                    return Err(anyhow!("wayland read: {e}"));
                }
            }
            // n == 0 -> timeout; the loop's final pass dispatches
            // whatever arrived and then returns None. n < 0 -> EINTR or
            // real error; retrying surfaces persistent failures
        }
    }
}

impl Drop for OutputStream<'_> {
    fn drop(&mut self) {
        if let Some((frame, _)) = self.armed.take() {
            frame.destroy();
        }
        for buffer in &self.buffers {
            buffer.destroy();
        }
        self.session.destroy();
        self.source.destroy();
        // flush destroys and let the compositor finish teardown so a
        // fallback screenshot on this connection starts clean
        let _ = self.cap.event_queue.roundtrip(&mut self.cap.state);
        self.cap.state.sessions.remove(&self.session_id);
    }
}
