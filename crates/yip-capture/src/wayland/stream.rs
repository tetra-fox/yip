//! continuous dmabuf capture of an output or window
//!
//! the capture feeds recording. one ext-image-copy-capture session stays
//! alive for the whole recording (the session model is built for repeated
//! frames). the compositor alternates between two gbm buffers, with a fresh
//! frame proxy armed per capture. single-threaded sequencing makes the
//! double buffer safe: the caller arms the other buffer only after consuming
//! the ready one, so the compositor never writes a buffer the gpu is still
//! sampling
//!
//! this path has no shm fallback: a readback-decode-upload round trip
//! per frame can't hold 4k60, so an ext-image-copy-capture compositor
//! without dmabuf can't record. the error says so instead of degrading
//!
//! [`WaylandCapturer::open_output_feed`] and
//! [`WaylandCapturer::open_window_feed`] are where a recording picks this
//! session, KWin's screencast (`screencast.rs`) or mutter's ScreenCast
//! (`mutter.rs`)

use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use wayland_client::QueueHandle;
use wayland_client::protocol::wl_buffer;
use wayland_protocols::ext::image_capture_source::v1::client::ext_image_capture_source_v1::ExtImageCaptureSourceV1;
use wayland_protocols::ext::image_copy_capture::v1::client::{
  ext_image_copy_capture_frame_v1::{ExtImageCopyCaptureFrameV1, FailureReason},
  ext_image_copy_capture_session_v1::ExtImageCopyCaptureSessionV1,
};

use crate::dmabuf::{Allocator, DmabufHandle, pick_dmabuf_format};

use super::dmabuf::allocate_wl_buffer;
use crate::{BufferTransform, ModifierQuery, OutputInfo, WindowHandle};

use super::pipewire::PipewireNode;
use super::screencast::Cast;
use super::{
  ExtCapture, OutputPath, SessionState, State, TOPLEVEL_SESSION_ID, WaylandCapturer, cursor_opts,
};

/// how many buffers the compositor rotates through
///
/// two suffice for the arm-after-consume sequencing. a third would only
/// matter if the consumer overlapped reads across ticks, which the
/// recording loop doesn't
pub const STREAM_BUFFERS: usize = 2;

/// how long a stream waits for its first frame
///
/// applies at open. a frame request makes the compositor render one, so this
/// only bounds a stuck source or a switched-off output
const FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(2);

/// a live recording stream on one output or window
///
/// exclusive-borrows the capturer: recording never captures anything else
/// concurrently, and the borrow keeps the screenshot paths from clearing
/// this session's state out from under it
pub struct OutputStream<'a> {
  cap: &'a mut WaylandCapturer,
  session_id: u32,
  source: ExtImageCaptureSourceV1,
  session: ExtImageCopyCaptureSessionV1,
  buffers: [wl_buffer::WlBuffer; STREAM_BUFFERS],
  /// import descriptions for the two buffers
  ///
  /// handed to the caller once (the fds are consumed by the wgpu import)
  handles: Option<[DmabufHandle; STREAM_BUFFERS]>,
  /// the in-flight frame proxy and which buffer it captures into
  armed: Option<(ExtImageCopyCaptureFrameV1, usize)>,
  /// the buffer holding the frame captured at open
  first_frame: usize,
  pub width: u32,
  pub height: u32,
  /// the driver's modifiers per fourcc
  ///
  /// matched against each constraint batch the session sends
  modifier_query: ModifierQuery<'a>,
}

/// what [`OutputStream::wait_ready`] resolved to
pub enum WaitOutcome {
  /// the compositor finished writing this buffer
  Ready(usize),
  /// deadline passed, the armed frame stays armed
  Deadline,
  /// the source changed size (window resized)
  ///
  /// the caller must [`OutputStream::renegotiate`] and re-import before
  /// arming again
  Resized,
}

/// a live recording feed of one output or window, by either route
// one value per recording, moved a few times before it settles, so the
// size gap costs nothing worth a box
#[allow(clippy::large_enum_variant)]
pub enum Feed<'a> {
  /// an ext-image-copy-capture session pumped through this connection
  Ext(OutputStream<'a>),
  /// a compositor's cast into a PipeWire node, which the recorder reads
  /// directly
  Pipewire(PipewireNode),
}

impl WaylandCapturer {
  /// opens a recording feed on `output`
  ///
  /// the one place that picks the ext session or a compositor's cast for
  /// an output
  pub fn open_output_feed<'a>(
    &'a mut self,
    output: &OutputInfo,
    modifier_query: ModifierQuery<'a>,
    include_cursor: bool,
  ) -> Result<Feed<'a>> {
    match &self.bindings.output_path {
      OutputPath::Ext(_) => {
        tracing::debug!(output = ?output.name, "recording output over ext-image-copy-capture");
        Ok(Feed::Ext(self.open_output_stream(
          output,
          modifier_query,
          include_cursor,
        )?))
      }
      OutputPath::Kwin { .. } => {
        tracing::debug!(output = ?output.name, "recording output over KWin screencast");
        Ok(Feed::Pipewire(
          self
            .open_screencast(Cast::Output(output), include_cursor)?
            .into(),
        ))
      }
      OutputPath::Mutter(mutter) => {
        tracing::debug!(output = ?output.name, "recording output over mutter ScreenCast");
        Ok(Feed::Pipewire(
          mutter.cast(output, include_cursor, true)?.into(),
        ))
      }
    }
  }

  /// whether [`Self::open_window_feed`] has a feed for `handle`
  ///
  /// a window without one records as the region it covers
  pub fn has_window_feed(&self, handle: &WindowHandle) -> bool {
    matches!(handle, WindowHandle::Kwin { .. })
      || (handle.ext_identifier().is_some() && self.captures_ext_toplevels())
  }

  /// opens a recording feed on the window `handle` names
  pub fn open_window_feed<'a>(
    &'a mut self,
    handle: &WindowHandle,
    modifier_query: ModifierQuery<'a>,
    include_cursor: bool,
  ) -> Result<Feed<'a>> {
    if let WindowHandle::Kwin { uuid } = handle {
      tracing::debug!(uuid, "recording window over KWin screencast");
      return Ok(Feed::Pipewire(
        self
          .open_screencast(Cast::Window(uuid), include_cursor)?
          .into(),
      ));
    }
    let identifier = handle.ext_identifier().context(
      "this window matched no ext-foreign-toplevel-list entry, which recording it needs",
    )?;
    tracing::debug!(identifier, "recording window over ext-image-copy-capture");
    Ok(Feed::Ext(self.open_toplevel_stream(
      identifier,
      modifier_query,
      include_cursor,
    )?))
  }

  /// opens a recording stream on `output`
  ///
  /// negotiates the session's dmabuf format against the driver's modifiers,
  /// allocates the buffer pair, and leaves the stream ready to arm
  fn open_output_stream<'a>(
    &'a mut self,
    output: &OutputInfo,
    modifier_query: ModifierQuery<'a>,
    include_cursor: bool,
  ) -> Result<OutputStream<'a>> {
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

  /// opens a recording stream on a window by its ext identifier
  ///
  /// like [`Self::open_output_stream`] for a window, via the ext
  /// foreign-toplevel source addressed by its ext-foreign-toplevel-list
  /// identifier. the session machinery past the source is identical.
  /// hyprland windows record only through this path.
  /// hyprland-toplevel-export-v1 stays screenshot-only, and the ext session
  /// model is what captures continuously
  fn open_toplevel_stream<'a>(
    &'a mut self,
    identifier: &str,
    modifier_query: ModifierQuery<'a>,
    include_cursor: bool,
  ) -> Result<OutputStream<'a>> {
    // flush any closed events so we don't use a stale handle
    self.roundtrip()?;
    let handle = self
      .state
      .toplevel(identifier)
      .ok_or_else(|| anyhow!("toplevel {identifier:?} is no longer mapped or was never seen"))?;
    self.open_stream_from(
      |ext, qh| {
        let mgr = ext.toplevel_source_mgr.as_ref().ok_or_else(|| {
          anyhow!(
            "compositor does not advertise ext-foreign-toplevel-image-capture-source-manager-v1"
          )
        })?;
        Ok(mgr.create_source(&handle, qh, ()))
      },
      TOPLEVEL_SESSION_ID,
      modifier_query,
      include_cursor,
    )
  }

  /// opens a stream on a source and captures a first frame
  ///
  /// the shared body of both openers: creates the session on a source,
  /// negotiates, allocates the buffer pair, and captures a first frame for
  /// its transform
  #[tracing::instrument(
    level = "debug",
    name = "open_stream",
    skip_all,
    fields(session = id, cursor = include_cursor)
  )]
  fn open_stream_from<'a>(
    &'a mut self,
    make_source: impl FnOnce(&ExtCapture, &QueueHandle<State>) -> Result<ExtImageCaptureSourceV1>,
    id: u32,
    modifier_query: ModifierQuery<'a>,
    include_cursor: bool,
  ) -> Result<OutputStream<'a>> {
    let OutputPath::Ext(ext) = &self.bindings.output_path else {
      bail!("compositor lacks ext-image-copy-capture-v1, which recording needs");
    };
    if self.bindings.linux_dmabuf.is_none() {
      bail!("compositor lacks linux-dmabuf-v1, which recording needs");
    }
    let source = make_source(ext, &self.bindings.qh)?;
    self.state.sessions.insert(id, SessionState::default());
    let session =
      ext
        .capture_mgr
        .create_session(&source, cursor_opts(include_cursor), &self.bindings.qh, id);

    let setup = self
      .negotiate(id, modifier_query)
      .and_then(|layout| Ok((allocate_pair(&self.bindings, &layout)?, layout)));
    let (pairs, layout) = match setup {
      Ok(setup) => setup,
      Err(e) => {
        // the stream never existed; tear the session down so a
        // fallback screenshot on this connection isn't poisoned
        session.destroy();
        source.destroy();
        let teardown = self.event_queue.roundtrip(&mut self.state);
        self.state.sessions.remove(&id);
        // the negotiation error is what the caller needs, a teardown
        // failure on top only goes to the log
        if let Err(te) = teardown {
          tracing::debug!("teardown roundtrip after a failed stream open: {te}");
        }
        return Err(e);
      }
    };
    let (handles, buffers) = split_pair(pairs);
    let mut stream = OutputStream {
      cap: self,
      session_id: id,
      source,
      session,
      buffers,
      handles: Some(handles),
      armed: None,
      first_frame: 0,
      width: layout.width,
      height: layout.height,
      modifier_query,
    };
    // a rotated or mirrored source records upright, which needs its
    // transform before the encoder is sized
    stream.capture_first_frame()?;
    Ok(stream)
  }

  /// resolves the buffer layout once session `id` finishes negotiating
  ///
  /// resolves it the way the one-shot dmabuf path does, minus that path's
  /// multi-output and shm-fallback shapes
  fn negotiate(&mut self, id: u32, modifier_query: ModifierQuery<'_>) -> Result<Layout> {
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
      .context("compositor offered no dmabuf device for this source")?;
    let (fourcc, modifiers) = pick_dmabuf_format(&s.dmabuf_formats, modifier_query)
      .context("no (fourcc, modifier) overlap between compositor and driver")?;
    tracing::debug!(
      session = id,
      width,
      height,
      dev = format_args!("{dev:#x}"),
      fourcc = format_args!("{fourcc:#x}"),
      modifiers = modifiers.len(),
      "stream layout negotiated",
    );
    Ok(Layout {
      width,
      height,
      dev,
      fourcc,
      modifiers,
    })
  }
}

/// the buffers one constraint batch asks for
///
/// the format is matched against the driver's modifiers
struct Layout {
  width: u32,
  height: u32,
  dev: u64,
  fourcc: u32,
  modifiers: Vec<u64>,
}

/// allocates the double-buffer pair for `layout`
///
/// the pair is gbm dmabufs wrapped as wl_buffers, plus their import
/// descriptions. shared by open and renegotiate
fn allocate_pair(
  bindings: &super::Bindings,
  layout: &Layout,
) -> Result<[(DmabufHandle, wl_buffer::WlBuffer); STREAM_BUFFERS]> {
  let allocator = Allocator::from_dev_t(layout.dev)?;
  let linux_dmabuf = bindings
    .linux_dmabuf
    .as_ref()
    .expect("caller checked dmabuf availability");
  let mut out: Vec<(DmabufHandle, wl_buffer::WlBuffer)> = Vec::with_capacity(STREAM_BUFFERS);
  for _ in 0..STREAM_BUFFERS {
    out.push(allocate_wl_buffer(
      &allocator,
      linux_dmabuf,
      &bindings.qh,
      layout.width,
      layout.height,
      layout.fourcc,
      &layout.modifiers,
    )?);
  }
  Ok(
    out
      .try_into()
      .unwrap_or_else(|_| unreachable!("built exactly STREAM_BUFFERS entries")),
  )
}

/// splits the allocated pair into the import descriptions and the wl_buffers
fn split_pair(
  pairs: [(DmabufHandle, wl_buffer::WlBuffer); STREAM_BUFFERS],
) -> (
  [DmabufHandle; STREAM_BUFFERS],
  [wl_buffer::WlBuffer; STREAM_BUFFERS],
) {
  let (handles, buffers): (Vec<_>, Vec<_>) = pairs.into_iter().unzip();
  (
    handles
      .try_into()
      .unwrap_or_else(|_| unreachable!("exactly STREAM_BUFFERS handles")),
    buffers
      .try_into()
      .unwrap_or_else(|_| unreachable!("exactly STREAM_BUFFERS buffers")),
  )
}

impl OutputStream<'_> {
  /// how the newest frame's buffer is rotated or mirrored against the screen
  ///
  /// the transform only arrives with a frame, so the stream captures one at
  /// open and this holds from then on
  pub fn transform(&self) -> BufferTransform {
    self.cap.state.sessions[&self.session_id].buffer_transform()
  }

  /// the buffer's size as it shows on screen, with [`Self::transform`] undone
  pub fn screen_size(&self) -> (u32, u32) {
    self.transform().screen_size((self.width, self.height))
  }

  /// captures one frame to learn the source's transform
  ///
  /// [`Self::transform`] is then the source's before the caller sizes the
  /// encoder or maps a crop. the frame stays in [`Self::first_frame`] for
  /// the recording to start from
  fn capture_first_frame(&mut self) -> Result<()> {
    let deadline = Instant::now() + FIRST_FRAME_TIMEOUT;
    loop {
      self.arm(0)?;
      match self.wait_ready(deadline)? {
        WaitOutcome::Ready(i) => {
          self.first_frame = i;
          tracing::debug!(
            buffer = i,
            transform = ?self.transform(),
            "stream first frame captured",
          );
          return Ok(());
        }
        WaitOutcome::Resized => self.handles = Some(self.renegotiate()?),
        WaitOutcome::Deadline => bail!(
          "the compositor sent no frame within {FIRST_FRAME_TIMEOUT:?} of opening the capture"
        ),
      }
    }
  }

  /// the buffer holding the frame captured at open
  ///
  /// ext-image-copy-capture only promises a prompt copy for a session's
  /// first frame, later ones may wait for damage, so a static source has
  /// nothing else to start from
  pub const fn first_frame(&self) -> usize {
    self.first_frame
  }

  /// the import descriptions for the buffer pair, in arm-index order
  ///
  /// callable once. the fds transfer to the gpu import
  pub const fn take_handles(&mut self) -> [DmabufHandle; STREAM_BUFFERS] {
    self.handles.take().expect("take_handles called once")
  }

  /// requests the next frame into buffer `index`
  ///
  /// the compositor writes it and signals ready. exactly one frame may be
  /// armed at a time
  pub fn arm(&mut self, index: usize) -> Result<()> {
    assert!(self.armed.is_none(), "one armed frame at a time");
    let s = self
      .cap
      .state
      .sessions
      .get_mut(&self.session_id)
      .expect("stream session is registered");
    // ready/failed are per-frame, reset before reuse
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
    tracing::trace!(buffer = index, "stream frame armed");
    Ok(())
  }

  /// pumps events until the armed frame completes or `deadline` passes
  ///
  /// the socket is drained with a zero timeout even when the
  /// deadline has already passed: a consumer running slower than the
  /// frame rate (debug builds, encoder stalls) arrives here with
  /// every deadline expired, and returning early without reading
  /// would pin the recording to the last frame ever read. a
  /// buffer-constraints failure (the window resized) reports
  /// [`WaitOutcome::Resized`] for the caller to renegotiate. a stop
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
          tracing::debug!(session = self.session_id, "stream source resized");
          return Ok(WaitOutcome::Resized);
        }
        bail!(
          "capture failed mid-recording with {reason:?}, the source may have closed or been unplugged"
        );
      }
      if s.ready {
        let (frame, index) = self.armed.take().expect("checked at entry");
        frame.destroy();
        tracing::trace!(buffer = index, "stream frame ready");
        return Ok(WaitOutcome::Ready(index));
      }
      if final_pass {
        tracing::trace!("stream frame deadline passed");
        return Ok(WaitOutcome::Deadline);
      }
      self.cap.event_queue.flush()?;
      let remaining = deadline.saturating_duration_since(Instant::now());
      // an expired deadline still gets one non-blocking drain +
      // dispatch pass before giving up
      final_pass = remaining.is_zero();
      let Some(guard) = self.cap.event_queue.prepare_read() else {
        // events already queued, dispatch them before deciding
        continue;
      };
      let timeout_ms = remaining.as_millis().min(i32::MAX as u128) as i32;
      let mut pfd = libc::pollfd {
        fd: std::os::fd::AsRawFd::as_raw_fd(&guard.connection_fd()),
        events: libc::POLLIN,
        revents: 0,
      };
      // SAFETY: one valid pollfd, timeout in ms
      let n = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
      if n < 0 {
        let err = std::io::Error::last_os_error();
        // a signal cut the wait short, the loop polls again
        if err.kind() == std::io::ErrorKind::Interrupted {
          continue;
        }
        return Err(err).context("polling the wayland socket");
      }
      if n > 0 {
        // WouldBlock means POLLIN left nothing to read. every other read
        // error is real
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
      // n == 0 is the timeout. the final pass dispatches whatever
      // arrived and then returns Deadline
    }
  }
}

impl OutputStream<'_> {
  /// reallocates the buffer pair after the source changed size
  ///
  /// the session's new constraint batch may name another device or
  /// format. returns fresh import descriptions, and the caller rebuilds
  /// its gpu side and re-arms
  pub fn renegotiate(&mut self) -> Result<[DmabufHandle; STREAM_BUFFERS]> {
    // the compositor sends the new batch alongside the frame failure. a
    // roundtrip flushes any of it still in the socket, and negotiate waits
    // out the rest
    self.cap.event_queue.roundtrip(&mut self.cap.state)?;
    let layout = self.cap.negotiate(self.session_id, self.modifier_query)?;
    for buffer in &self.buffers {
      buffer.destroy();
    }
    let (handles, buffers) = split_pair(allocate_pair(&self.cap.bindings, &layout)?);
    self.buffers = buffers;
    self.width = layout.width;
    self.height = layout.height;
    Ok(handles)
  }
}

impl Drop for OutputStream<'_> {
  fn drop(&mut self) {
    tracing::debug!(session = self.session_id, "closing capture stream");
    if let Some((frame, _)) = self.armed.take() {
      frame.destroy();
    }
    for buffer in &self.buffers {
      buffer.destroy();
    }
    self.session.destroy();
    self.source.destroy();
    // flush destroys and let the compositor finish teardown so a
    // fallback screenshot on this connection starts clean. drop can't
    // return the error, and a dead connection fails the next request anyway
    if let Err(e) = self.cap.event_queue.roundtrip(&mut self.cap.state) {
      tracing::debug!("stream teardown roundtrip: {e}");
    }
    self.cap.state.sessions.remove(&self.session_id);
  }
}
