//! a [`FrameSource`] reading dmabuf frames from a PipeWire video node
//!
//! the route KWin's screencast takes. the stream runs on the calling thread:
//! [`FrameSource::next_frame`] iterates the PipeWire loop, and the stream's
//! `process` callback converts the newest frame while it's still dequeued,
//! so the producer can't reuse the buffer before the gpu has read it
//!
//! dmabuf only, like the ext path: every format offered is one
//! [`import_to_wgpu`](yip_capture::import_to_wgpu) samples, with
//! the driver's modifiers and nothing else, so a producer that can't share a
//! dmabuf fails negotiation instead of falling back to memfd
//!
//! PipeWire negotiates a format only for an active stream, so the stream
//! connects active and pauses as soon as the producer has fixated one. that
//! settles the frame size before the countdown, and nothing flows until
//! [`PipewireFrameSource::start`] reactivates it
//!
//! a producer may renegotiate the size mid-recording (a cast window
//! resizing). the encoder keeps the size it started at, so
//! [`FrameSource::next_frame`] rebuilds the converter to letterbox the new
//! size into it, the same as the wayland source

use std::cell::RefCell;
use std::os::fd::{AsRawFd, BorrowedFd};
use std::rc::Rc;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, anyhow, bail};
use drm_fourcc::DrmFourcc;
use pipewire as pw;
use pw::properties::properties;
use pw::spa;
use pw::stream::{StreamFlags, StreamListener, StreamRc, StreamState};
use spa::buffer::{ChunkFlags, DataType};
use spa::param::ParamType;
use spa::param::format::{FormatProperties, MediaSubtype, MediaType};
use spa::param::video::{VideoFormat, VideoInfoRaw};
use spa::pod::serialize::PodSerializer;
use spa::pod::{ChoiceValue, Object, Pod, PodPropFlags, Property, PropertyFlags, Value};
use spa::utils::{Choice, ChoiceEnum, ChoiceFlags, Fraction, Id, SpaTypes};

use super::FrameSource;
use yip_capture::ModifierQuery;
use yip_capture::{BufferTransform, DmabufHandle, FOURCC_PREFERENCE};
use yip_render::frames::FrameConverter;
use yip_render::gpu::Prewarmed;

/// SPA's name for each DRM fourcc
///
/// SPA names bytes in memory order, DRM names little-endian words
const SPA_FORMATS: [(u32, VideoFormat); 4] = [
  (DrmFourcc::Argb8888 as u32, VideoFormat::BGRA),
  (DrmFourcc::Xrgb8888 as u32, VideoFormat::BGRx),
  (DrmFourcc::Abgr8888 as u32, VideoFormat::RGBA),
  (DrmFourcc::Xbgr8888 as u32, VideoFormat::RGBx),
];

/// how long the producer gets to settle on a format
///
/// past this the recording gives up on a stalled negotiation
const NEGOTIATION_TIMEOUT: Duration = Duration::from_secs(5);

/// the format the producer fixated: one fourcc, one modifier, one size
#[derive(Clone, Copy)]
struct Negotiated {
  fourcc: u32,
  modifier: u64,
  width: u32,
  height: u32,
}

/// state the stream callbacks and the source share
///
/// a C-callback listener and its owner on one thread, which is what
/// `Rc<RefCell>` is for here. the callbacks only run inside `Loop::iterate`,
/// which is never called with a borrow held
#[derive(Default)]
struct Shared {
  /// the newest fixated format
  ///
  /// its size moves when the producer renegotiates
  format: Option<Negotiated>,
  /// the converter and the source size it was built for
  ///
  /// set by [`PipewireFrameSource::start`]. frames from before that are
  /// handed straight back
  conv: Option<(FrameConverter, (u32, u32))>,
  /// a frame landed in `conv.rgba` since the last `next_frame`
  fresh: bool,
  /// why the stream can't deliver frames any more. the first one wins
  error: Option<String>,
}

impl Shared {
  fn fail(&mut self, error: String) {
    self.error.get_or_insert(error);
  }
}

pub(crate) struct PipewireFrameSource<'w> {
  // fields drop in order: the listener unregisters before the stream goes,
  // and the stream before the loop it runs on
  _listener: StreamListener<()>,
  stream: StreamRc,
  mainloop: pw::main_loop::MainLoopRc,
  shared: Rc<RefCell<Shared>>,
  /// rebuilds the converter when the size changes
  warmed: &'w Prewarmed,
  /// the newest frame, swapped out of the converter after each convert
  ///
  /// it stays the last frame across a converter rebuild, so a resize shows
  /// no black frames
  rgba: Vec<u8>,
  /// the size at connect, which the first converter is built for
  pub width: u32,
  pub height: u32,
}

impl<'w> PipewireFrameSource<'w> {
  /// connects to `node` and negotiates an importable dmabuf format
  ///
  /// the format is one the `warmed` device imports, at most `fps` frames a
  /// second. returns once the producer has fixated one, with the stream
  /// paused
  #[tracing::instrument(
    level = "debug",
    name = "pipewire_connect",
    skip_all,
    fields(node = node, fps = fps)
  )]
  pub(crate) fn connect(node: u32, warmed: &'w Prewarmed, fps: u32) -> Result<Self> {
    let formats = format_pods(&yip_render::gpu::dmabuf_modifier_query(warmed), fps)?;
    pw::init();
    let mainloop =
      pw::main_loop::MainLoopRc::new(None).context("creating the PipeWire main loop")?;
    let context =
      pw::context::ContextRc::new(&mainloop, None).context("creating the PipeWire context")?;
    let core = context
      .connect_rc(None)
      .context("connecting to PipeWire (is the PipeWire daemon running?)")?;
    let props = properties! {
      *pw::keys::MEDIA_TYPE => "Video",
      *pw::keys::MEDIA_CATEGORY => "Capture",
      *pw::keys::MEDIA_ROLE => "Screen",
    };
    let stream = StreamRc::new(core, "yip-video", props)?;
    let shared = Rc::new(RefCell::new(Shared::default()));
    let listener = stream
      .add_local_listener_with_user_data(())
      .state_changed({
        let shared = Rc::clone(&shared);
        move |_, (), old, new| {
          tracing::debug!(?old, ?new, "PipeWire video stream state");
          match new {
            StreamState::Error(e) => shared
              .borrow_mut()
              .fail(format!("PipeWire stream error: {e}")),
            StreamState::Unconnected => shared
              .borrow_mut()
              .fail("the PipeWire stream disconnected".into()),
            _ => {}
          }
        }
      })
      .param_changed({
        let shared = Rc::clone(&shared);
        move |stream, (), id, param| {
          let Some(param) = param else { return };
          if id != ParamType::Format.as_raw() {
            return;
          }
          if let Err(e) = on_format(stream, &shared, param) {
            shared.borrow_mut().fail(format!("{e:#}"));
          }
        }
      })
      .process({
        let shared = Rc::clone(&shared);
        move |stream, ()| {
          if let Err(e) = on_process(stream, &shared) {
            shared.borrow_mut().fail(format!("{e:#}"));
          }
        }
      })
      .register()?;
    let mut params: Vec<&Pod> = formats
      .iter()
      .map(|bytes| Pod::from_bytes(bytes).context("format pod"))
      .collect::<Result<_>>()?;
    stream
      .connect(
        spa::utils::Direction::Input,
        Some(node),
        StreamFlags::AUTOCONNECT | StreamFlags::DONT_RECONNECT,
        &mut params,
      )
      .with_context(|| format!("connecting to PipeWire node {node}"))?;

    let deadline = Instant::now() + NEGOTIATION_TIMEOUT;
    let format = loop {
      {
        let s = shared.borrow();
        if let Some(e) = &s.error {
          bail!("negotiating with PipeWire node {node}: {e}");
        }
        if let Some(format) = s.format {
          break format;
        }
      }
      let left = deadline.saturating_duration_since(Instant::now());
      if left.is_zero() {
        bail!(
          "PipeWire node {node} settled on no dmabuf format within {}s",
          NEGOTIATION_TIMEOUT.as_secs()
        );
      }
      mainloop.loop_().iterate(pw::loop_::Timeout::Finite(left));
    };
    stream
      .set_active(false)
      .context("pausing the PipeWire stream")?;
    tracing::debug!(
      fourcc = format_args!("{:#x}", format.fourcc),
      modifier = format_args!("{:#x}", format.modifier),
      width = format.width,
      height = format.height,
      "PipeWire video format",
    );
    Ok(Self {
      _listener: listener,
      stream,
      mainloop,
      shared,
      warmed,
      rgba: Vec::new(),
      width: format.width,
      height: format.height,
    })
  }

  /// hands over the converter and lets frames flow
  ///
  /// the converter is built for the size at connect
  pub(crate) fn start(&mut self, conv: FrameConverter) -> Result<()> {
    self.rgba = vec![0u8; conv.rgba.len()];
    self.shared.borrow_mut().conv = Some((conv, (self.width, self.height)));
    self
      .stream
      .set_active(true)
      .context("activating the PipeWire stream")?;
    tracing::debug!("PipeWire video stream activated");
    Ok(())
  }
}

impl FrameSource for PipewireFrameSource<'_> {
  fn next_frame(&mut self, deadline: Instant) -> Result<bool> {
    loop {
      if self.take_frame()? {
        return Ok(true);
      }
      // an expired deadline still gets one non-blocking pass, so a consumer
      // running behind the frame rate keeps reading frames
      let left = deadline.saturating_duration_since(Instant::now());
      self
        .mainloop
        .loop_()
        .iterate(pw::loop_::Timeout::Finite(left));
      self.refit()?;
      if left.is_zero() {
        return self.take_frame();
      }
    }
  }

  fn rgba(&self) -> &[u8] {
    &self.rgba
  }
}

impl PipewireFrameSource<'_> {
  /// rebuilds the converter when the producer renegotiated a new size
  ///
  /// then converts the frame [`on_process`] left queued for it. the new size
  /// letterboxes into the converter's output, which is the encoder's size
  fn refit(&mut self) -> Result<()> {
    {
      let mut s = self.shared.borrow_mut();
      let format = s.format.expect("connect waited for a format");
      let size = (format.width, format.height);
      let (conv, src) = s.conv.as_mut().expect("frames flow only after start");
      if *src == size {
        return Ok(());
      }
      // debug, since a resizing cast window renegotiates every animation frame
      tracing::debug!(
        width = size.0,
        height = size.1,
        "source resized, letterboxing into the original canvas",
      );
      *conv = FrameConverter::new_fit(self.warmed, size, BufferTransform::Normal, conv.size());
      *src = size;
    }
    on_process(&self.stream, &self.shared)
  }

  /// moves a frame the callbacks converted into `self.rgba`
  ///
  /// false when none landed since the last call
  fn take_frame(&mut self) -> Result<bool> {
    let mut s = self.shared.borrow_mut();
    if let Some(e) = &s.error {
      bail!("{e}");
    }
    if !std::mem::take(&mut s.fresh) {
      return Ok(false);
    }
    let (conv, _) = s.conv.as_mut().expect("frames flow only after start");
    std::mem::swap(&mut self.rgba, &mut conv.rgba);
    Ok(true)
  }
}

/// builds one EnumFormat per importable fourcc, in preference order
///
/// only fourccs the driver has modifiers for, each with every modifier left
/// for the producer to pick
fn format_pods(modifier_query: ModifierQuery<'_>, fps: u32) -> Result<Vec<Vec<u8>>> {
  let max_rate = Fraction { num: fps, denom: 1 };
  let mut pods = Vec::new();
  for fourcc in FOURCC_PREFERENCE {
    let (_, spa_format) = SPA_FORMATS
      .iter()
      .find(|(f, _)| *f == fourcc)
      .expect("SPA_FORMATS names every FOURCC_PREFERENCE entry");
    let modifiers: Vec<i64> = modifier_query(fourcc)
      .into_iter()
      .map(u64::cast_signed)
      .collect();
    let Some(&first) = modifiers.first() else {
      tracing::debug!(
        fourcc = format_args!("{fourcc:#x}"),
        "no driver modifiers, format not offered"
      );
      continue;
    };
    tracing::debug!(
      fourcc = format_args!("{fourcc:#x}"),
      ?spa_format,
      modifiers = modifiers.len(),
      "offering format"
    );
    let object = Object {
      type_: SpaTypes::ObjectParamFormat.as_raw(),
      id: ParamType::EnumFormat.as_raw(),
      properties: vec![
        Property::new(
          FormatProperties::MediaType.as_raw(),
          Value::Id(Id(MediaType::Video.as_raw())),
        ),
        Property::new(
          FormatProperties::MediaSubtype.as_raw(),
          Value::Id(Id(MediaSubtype::Raw.as_raw())),
        ),
        Property::new(
          FormatProperties::VideoFormat.as_raw(),
          Value::Id(Id(spa_format.as_raw())),
        ),
        Property {
          key: FormatProperties::VideoModifier.as_raw(),
          flags: PropertyFlags::MANDATORY | PropertyFlags::DONT_FIXATE,
          value: Value::Choice(ChoiceValue::Long(Choice(
            ChoiceFlags::empty(),
            ChoiceEnum::Enum {
              default: first,
              alternatives: modifiers,
            },
          ))),
        },
        // 0/1 is variable framerate: a frame comes when the producer has new
        // content
        Property::new(
          FormatProperties::VideoFramerate.as_raw(),
          Value::Fraction(Fraction { num: 0, denom: 1 }),
        ),
        Property::new(
          FormatProperties::VideoMaxFramerate.as_raw(),
          Value::Choice(ChoiceValue::Fraction(Choice(
            ChoiceFlags::empty(),
            ChoiceEnum::Range {
              default: max_rate,
              min: Fraction { num: 1, denom: 1 },
              max: max_rate,
            },
          ))),
        ),
      ],
    };
    pods.push(serialize(object)?);
  }
  if pods.is_empty() {
    bail!(
      "the gpu driver reports no dmabuf modifiers for any format yip imports: recording needs dmabuf"
    );
  }
  Ok(pods)
}

fn serialize(object: Object) -> Result<Vec<u8>> {
  Ok(
    PodSerializer::serialize(std::io::Cursor::new(Vec::new()), &Value::Object(object))
      .map_err(|e| anyhow!("serializing a PipeWire param: {e:?}"))?
      .0
      .into_inner(),
  )
}

/// handles a format the producer announced
///
/// an unfixated modifier list waits for the producer's pick. a fixated one is
/// taken and answered with dmabuf-only buffers
fn on_format(stream: &pw::stream::Stream, shared: &RefCell<Shared>, param: &Pod) -> Result<()> {
  let object = param
    .as_object()
    .map_err(|e| anyhow!("format param isn't an object: {e}"))?;
  let modifier = object
    .find_prop(Id(FormatProperties::VideoModifier.as_raw()))
    .context(
      "the producer offered a format with no dmabuf modifier: recording reads dmabufs only",
    )?;
  if modifier.flags().contains(PodPropFlags::DONT_FIXATE) {
    tracing::debug!("producer offered a modifier list, waiting for it to fixate");
    return Ok(());
  }
  let mut info = VideoInfoRaw::new();
  info
    .parse(param)
    .map_err(|e| anyhow!("parsing the negotiated video format: {e}"))?;
  let fourcc = SPA_FORMATS
    .iter()
    .find(|(_, f)| *f == info.format())
    .map(|(fourcc, _)| *fourcc)
    .with_context(|| {
      format!(
        "the producer picked {:?}, which yip didn't offer",
        info.format()
      )
    })?;
  let format = Negotiated {
    fourcc,
    modifier: info.modifier(),
    width: info.size().width,
    height: info.size().height,
  };
  if format.width == 0 || format.height == 0 {
    bail!("the producer fixated a zero-sized format");
  }
  // trace, since a resizing cast window renegotiates every animation frame
  tracing::trace!(
    fourcc = format_args!("{fourcc:#x}"),
    modifier = format_args!("{:#x}", format.modifier),
    width = format.width,
    height = format.height,
    "producer fixated a format"
  );
  shared.borrow_mut().format = Some(format);
  let buffers = serialize(Object {
    type_: SpaTypes::ObjectParamBuffers.as_raw(),
    id: ParamType::Buffers.as_raw(),
    properties: vec![Property::new(
      spa::sys::SPA_PARAM_BUFFERS_dataType,
      Value::Choice(ChoiceValue::Int(Choice(
        ChoiceFlags::empty(),
        ChoiceEnum::Flags {
          default: 1 << DataType::DmaBuf.as_raw(),
          flags: vec![1 << DataType::DmaBuf.as_raw()],
        },
      ))),
    )],
  })?;
  stream
    .update_params(&mut [Pod::from_bytes(&buffers).context("buffers pod")?])
    .context("answering the format with dmabuf buffers")
}

/// converts the newest queued frame
///
/// older ones go straight back to the producer, and the newest goes back when
/// this returns. after a resize the frames stay queued until
/// [`PipewireFrameSource::refit`] has a converter for the new size and calls
/// this again
fn on_process(stream: &pw::stream::Stream, shared: &RefCell<Shared>) -> Result<()> {
  {
    let s = shared.borrow();
    let format = s.format.expect("buffers flow only after a format");
    if let Some((_, src)) = &s.conv
      && *src != (format.width, format.height)
    {
      return Ok(());
    }
  }
  let mut newest = None;
  let mut dequeued = 0u32;
  while let Some(mut buffer) = stream.dequeue_buffer() {
    dequeued += 1;
    // a corrupted chunk carries no video, only metadata
    if buffer
      .datas_mut()
      .first()
      .is_some_and(|d| d.chunk().flags().contains(ChunkFlags::CORRUPTED))
    {
      tracing::trace!("skipping a corrupted video chunk");
      continue;
    }
    // replacing drops the older buffer, which queues it back
    newest = Some(buffer);
  }
  let Some(mut buffer) = newest else {
    return Ok(());
  };
  tracing::trace!(dequeued, "PipeWire video frame");
  let s = &mut *shared.borrow_mut();
  let Some((conv, _)) = s.conv.as_mut() else {
    tracing::debug!("dropping a frame from before the recording started");
    return Ok(());
  };
  let format = s.format.expect("buffers flow only after a format");
  let [data] = buffer.datas_mut() else {
    bail!("the producer sent a multi-plane frame: recording reads single-plane dmabufs");
  };
  if data.type_() != DataType::DmaBuf {
    bail!(
      "the producer sent a {:?} frame: recording reads dmabufs only",
      data.type_()
    );
  }
  // SAFETY: the fd belongs to the dequeued buffer, which stays dequeued until
  // `buffer` drops at the end of this function
  let fd = unsafe { BorrowedFd::borrow_raw(data.fd()) };
  wait_for_writes(fd)?;
  let chunk = data.chunk();
  let frame = DmabufHandle {
    fd: fd.try_clone_to_owned().context("dup dmabuf fd")?,
    width: format.width,
    height: format.height,
    stride: u32::try_from(chunk.stride())
      .with_context(|| format!("frame stride {} is negative", chunk.stride()))?,
    offset: chunk.offset(),
    fourcc: format.fourcc,
    modifier: format.modifier,
  };
  conv.convert(frame)?;
  s.fresh = true;
  Ok(())
}

/// waits until the producer's gpu writes to the dmabuf have landed
///
/// a producer without explicit sync may queue the buffer with its rendering
/// still in flight, and polling a dmabuf for reading waits on its write
/// fences. returns at once when none are pending
fn wait_for_writes(fd: BorrowedFd<'_>) -> Result<()> {
  let mut pfd = libc::pollfd {
    fd: fd.as_raw_fd(),
    events: libc::POLLIN,
    revents: 0,
  };
  loop {
    // SAFETY: one valid pollfd. no timeout, the kernel requires every dma
    // fence to signal in finite time
    if unsafe { libc::poll(&mut pfd, 1, -1) } >= 0 {
      return Ok(());
    }
    let err = std::io::Error::last_os_error();
    if err.kind() != std::io::ErrorKind::Interrupted {
      return Err(err).context("waiting on the frame's dmabuf fence");
    }
  }
}
