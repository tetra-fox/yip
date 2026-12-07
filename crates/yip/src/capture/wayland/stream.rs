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
//! can't record. the error says so instead of degrading.
//!
//! [`WaylandCapturer::open_output_feed`] and
//! [`WaylandCapturer::open_window_feed`] are where a recording picks this
//! session or KWin's screencast (`screencast.rs`)

use std::os::fd::AsFd;
use std::time::Instant;

use anyhow::{Context, Result, anyhow, bail};
use wayland_client::QueueHandle;
use wayland_client::protocol::wl_buffer;
use wayland_protocols::ext::image_capture_source::v1::client::ext_image_capture_source_v1::ExtImageCaptureSourceV1;
use wayland_protocols::ext::image_copy_capture::v1::client::{
  ext_image_copy_capture_frame_v1::{ExtImageCopyCaptureFrameV1, FailureReason},
  ext_image_copy_capture_session_v1::ExtImageCopyCaptureSessionV1,
};
use wayland_protocols::wp::linux_dmabuf::zv1::client::zwp_linux_buffer_params_v1;

use crate::capture::dmabuf::{Allocator, DmabufHandle, pick_dmabuf_format};
use crate::capture::{ModifierQuery, OutputInfo, WindowHandle};

use super::screencast::{Cast, Screencast};
use super::{
  ExtCapture, OutputPath, SessionState, State, TOPLEVEL_SESSION_ID, WaylandCapturer, cursor_opts,
};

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
  /// format picked at open, reused when the source resizes and the
  /// buffers reallocate
  fourcc: u32,
  modifiers: Vec<u64>,
  dev: u64,
}

/// what [`OutputStream::wait_ready`] resolved to
pub enum WaitOutcome {
  /// the compositor finished writing this buffer
  Ready(usize),
  /// deadline passed; the armed frame stays armed
  Deadline,
  /// the source changed size (window resized); the caller must
  /// [`OutputStream::renegotiate`] and re-import before arming again
  Resized,
}

/// a live feed of one output or window for recording, by whichever route
/// the compositor offers
// one value per recording, moved a few times before it settles, so the
// size gap costs nothing worth a box
#[allow(clippy::large_enum_variant)]
pub enum Feed<'a> {
  /// an ext-image-copy-capture session pumped through this connection
  Ext(OutputStream<'a>),
  /// KWin's cast into a PipeWire node, which the recorder reads directly
  Pipewire(Screencast),
}

impl WaylandCapturer {
  /// open a recording feed on `output`, the one place that picks the
  /// ext session or KWin's screencast for an output
  pub fn open_output_feed(
    &mut self,
    output: &OutputInfo,
    modifier_query: ModifierQuery<'_>,
    include_cursor: bool,
  ) -> Result<Feed<'_>> {
    match &self.bindings.output_path {
      OutputPath::Ext(_) => Ok(Feed::Ext(self.open_output_stream(
        output,
        modifier_query,
        include_cursor,
      )?)),
      OutputPath::Kwin { .. } => Ok(Feed::Pipewire(
        self.open_screencast(Cast::Output(output), include_cursor)?,
      )),
    }
  }

  /// open a recording feed on the window `handle` names, by the route its
  /// compositor keys that handle to
  pub fn open_window_feed(
    &mut self,
    handle: &WindowHandle,
    modifier_query: ModifierQuery<'_>,
    include_cursor: bool,
  ) -> Result<Feed<'_>> {
    match handle {
      WindowHandle::Hyprland { identifier, .. } => {
        let identifier = identifier.as_deref().context(
          "this window matched no ext-foreign-toplevel-list entry, which recording a hyprland window needs",
        )?;
        Ok(Feed::Ext(self.open_toplevel_stream(
          identifier,
          modifier_query,
          include_cursor,
        )?))
      }
      WindowHandle::Kwin { uuid } => Ok(Feed::Pipewire(
        self.open_screencast(Cast::Window(uuid), include_cursor)?,
      )),
    }
  }

  /// open a recording stream on `output`. negotiates the session's
  /// dmabuf format against the driver's modifiers, allocates the
  /// buffer pair, and leaves the stream ready to arm
  fn open_output_stream(
    &mut self,
    output: &OutputInfo,
    modifier_query: ModifierQuery<'_>,
    include_cursor: bool,
  ) -> Result<OutputStream<'_>> {
    let resolved = self.state.resolve(std::slice::from_ref(output))?;
    let info = &resolved[0];
    let id = info.global_name;
    let output = info.output.clone();
    self.open_stream_from(
      |ext, qh| Ok(ext.source_mgr.create_source(&output, qh, ())),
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
  fn open_toplevel_stream(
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
      .ok_or_else(|| anyhow!("toplevel {identifier:?} is no longer mapped or was never seen"))?;
    self.open_stream_from(
      |ext, qh| {
        let mgr = ext
          .toplevel_source_mgr
          .as_ref()
          .ok_or_else(|| anyhow!("compositor does not advertise ext toplevel capture"))?;
        Ok(mgr.create_source(&handle, qh, ()))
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
    make_source: impl FnOnce(&ExtCapture, &QueueHandle<State>) -> Result<ExtImageCaptureSourceV1>,
    id: u32,
    modifier_query: ModifierQuery<'_>,
    include_cursor: bool,
  ) -> Result<OutputStream<'_>> {
    let OutputPath::Ext(ext) = &self.bindings.output_path else {
      bail!("compositor does not advertise ext-image-copy-capture-v1; recording needs it");
    };
    if self.bindings.linux_dmabuf.is_none() {
      bail!("compositor does not advertise linux-dmabuf; recording needs dmabuf capture");
    }
    let source = make_source(ext, &self.bindings.qh)?;
    self.state.sessions.insert(id, SessionState::default());
    let session =
      ext
        .capture_mgr
        .create_session(&source, cursor_opts(include_cursor), &self.bindings.qh, id);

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
      allocate_pair(&self.bindings, width, height, dev, fourcc, &modifiers)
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
    let (dev, fourcc, modifiers) = {
      let s = &self.state.sessions[&id];
      let dev = s.dmabuf_device.expect("resolved during negotiation");
      let (fourcc, modifiers) =
        pick_dmabuf_format(&s.dmabuf_formats, modifier_query).expect("picked above");
      (dev, fourcc, modifiers)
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
      fourcc,
      modifiers,
      dev,
    })
  }
}

/// allocate the double-buffer pair: gbm dmabufs wrapped as wl_buffers,
/// plus their import descriptions. shared by open and renegotiate
fn allocate_pair(
  bindings: &super::Bindings,
  width: u32,
  height: u32,
  dev: u64,
  fourcc: u32,
  modifiers: &[u64],
) -> Result<[(DmabufHandle, wl_buffer::WlBuffer); STREAM_BUFFERS]> {
  let allocator = Allocator::from_dev_t(dev)?;
  let linux_dmabuf = bindings
    .linux_dmabuf
    .as_ref()
    .expect("caller checked dmabuf availability");
  let mut out: Vec<(DmabufHandle, wl_buffer::WlBuffer)> = Vec::with_capacity(STREAM_BUFFERS);
  for _ in 0..STREAM_BUFFERS {
    let bo = allocator.allocate(width, height, fourcc, modifiers)?;
    if bo.plane_count() != 1 {
      bail!("multi-plane buffer from gbm; recording handles single-plane only");
    }
    let stride = bo.stride_for_plane(0);
    let offset = bo.offset(0);
    let modifier: u64 = bo.modifier().into();
    let fd_for_wayland = bo.fd_for_plane(0).map_err(|e| anyhow!("gbm fd: {e}"))?;
    let fd_for_import = bo.fd_for_plane(0).map_err(|e| anyhow!("gbm fd: {e}"))?;
    let params = linux_dmabuf.create_params(&bindings.qh, ());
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
      &bindings.qh,
      (),
    );
    params.destroy();
    // wayland dupped the fd internally; the bo can go too, dmabuf
    // memory is kernel-refcounted via the fds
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
  Ok(
    out
      .try_into()
      .unwrap_or_else(|_| unreachable!("built exactly STREAM_BUFFERS entries")),
  )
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
  /// passes. the socket is drained with a zero timeout even when the
  /// deadline has already passed: a consumer running slower than the
  /// frame rate (debug builds, encoder hiccups) arrives here with
  /// every deadline expired, and returning early without reading
  /// would pin the recording to the last frame ever read. a
  /// buffer-constraints failure (the window resized) reports
  /// [`WaitOutcome::Resized`] for the caller to renegotiate; a stop
  /// (source closed, output unplugged) stays fatal
  pub fn wait_ready(&mut self, deadline: Instant) -> Result<WaitOutcome> {
    if self.armed.is_none() {
      bail!("wait_ready without an armed frame");
    }
    let mut final_pass = false;
    loop {
      self.cap.event_queue.dispatch_pending(&mut self.cap.state)?;
      let s = &self.cap.state.sessions[&self.session_id];
      if let Some(reason) = s.failed {
        if reason == FailureReason::BufferConstraints {
          if let Some((frame, _)) = self.armed.take() {
            frame.destroy();
          }
          let s = self
            .cap
            .state
            .sessions
            .get_mut(&self.session_id)
            .expect("stream session is registered");
          s.failed = None;
          s.ready = false;
          return Ok(WaitOutcome::Resized);
        }
        bail!("capture failed mid-recording: {reason:?} (source closed or unplugged?)");
      }
      if s.ready {
        let (frame, index) = self.armed.take().expect("checked at entry");
        frame.destroy();
        return Ok(WaitOutcome::Ready(index));
      }
      if final_pass {
        return Ok(WaitOutcome::Deadline);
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

impl OutputStream<'_> {
  /// the source changed size: reallocate the buffer pair against the
  /// session's new constraints and hand back fresh import
  /// descriptions. the caller rebuilds its gpu side and re-arms
  pub fn renegotiate(&mut self) -> Result<[DmabufHandle; STREAM_BUFFERS]> {
    // the compositor sent the new constraints alongside the frame
    // failure; a roundtrip flushes any that are still in the socket
    self.cap.event_queue.roundtrip(&mut self.cap.state)?;
    let (width, height) = {
      let s = &self.cap.state.sessions[&self.session_id];
      (s.width, s.height)
    };
    if width == 0 || height == 0 {
      bail!("source resized to zero; nothing to capture");
    }
    for buffer in &self.buffers {
      buffer.destroy();
    }
    let pairs = allocate_pair(
      &self.cap.bindings,
      width,
      height,
      self.dev,
      self.fourcc,
      &self.modifiers,
    )?;
    let mut handles = Vec::with_capacity(STREAM_BUFFERS);
    let mut buffers = Vec::with_capacity(STREAM_BUFFERS);
    for (handle, buffer) in pairs {
      handles.push(handle);
      buffers.push(buffer);
    }
    self.buffers = buffers
      .try_into()
      .unwrap_or_else(|_| unreachable!("exactly STREAM_BUFFERS buffers"));
    self.width = width;
    self.height = height;
    Ok(
      handles
        .try_into()
        .unwrap_or_else(|_| unreachable!("exactly STREAM_BUFFERS handles")),
    )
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
