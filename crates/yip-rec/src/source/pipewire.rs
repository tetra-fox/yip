//! a [`FrameSource`] reading dmabuf frames from a PipeWire video node
//!
//! the route KWin's screencast takes. the stream runs its own PipeWire loop on
//! its own thread, so it answers the server whatever the recording thread is
//! doing. a client that stops dispatching mid-negotiation stalls new links
//! across the whole graph, other apps' streams and `--audio` included
//!
//! the stream's `process` callback converts the newest frame while it's still
//! dequeued, so the producer can't reuse the buffer before the gpu has read
//! it. the result replaces any unread frame in a one-frame slot that
//! [`FrameSource::next_frame`] reads, so a reader running behind costs no
//! memory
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
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, anyhow, bail};
use drm_fourcc::DrmFourcc;
use pipewire as pw;
use pw::properties::properties;
use pw::spa;
use pw::stream::{StreamFlags, StreamRc, StreamState};
use spa::buffer::{ChunkFlags, DataType};
use spa::param::ParamType;
use spa::param::format::{FormatProperties, MediaSubtype, MediaType};
use spa::param::video::{VideoFormat, VideoInfoRaw};
use spa::pod::serialize::PodSerializer;
use spa::pod::{ChoiceValue, Object, Pod, PodPropFlags, Property, PropertyFlags, Value};
use spa::utils::{Choice, ChoiceEnum, ChoiceFlags, Fraction, Id, SpaTypes};

use super::FrameSource;
use yip_capture::ModifierQuery;
use yip_capture::stream::Screencast;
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

/// a converter and the source size it was built for
type Fitted = (FrameConverter, (u32, u32));

/// what the stream thread reports to the recording thread
enum Event {
  /// the producer fixated a format, again on every renegotiation
  Format(Negotiated),
  /// the [`Handoff`] slot went from empty to holding a frame
  Frame,
  /// why the stream can't deliver frames any more
  Failed(String),
}

/// what the recording thread asks of the stream thread
enum Command {
  /// takes the first converter and lets frames flow
  Start(Fitted),
  /// swaps in a converter rebuilt for a renegotiated size
  Refit(Fitted),
  /// ends the stream and its thread
  Stop,
}

/// the newest converted frame and the buffer for the next one
///
/// every buffer is at the encoder's size. three exist at most: the
/// converter's, the reader's and one here
#[derive(Default)]
struct Handoff {
  /// the newest converted frame nobody has read yet
  newest: Option<Vec<u8>>,
  /// the buffer the reader handed back
  spare: Option<Vec<u8>>,
}

impl Handoff {
  /// moves the frame in `converted` here and refills it with a free buffer
  ///
  /// an unread frame is overwritten. returns true when the slot was empty,
  /// which is when the reader needs an [`Event::Frame`]
  fn publish(&mut self, converted: &mut Vec<u8>) -> bool {
    let notify = self.newest.is_none();
    let free = self
      .newest
      .take()
      .or_else(|| self.spare.take())
      .unwrap_or_else(|| vec![0u8; converted.len()]);
    self.newest = Some(std::mem::replace(converted, free));
    notify
  }

  /// swaps the newest frame into `rgba` and keeps the old buffer as spare
  fn take(&mut self, rgba: &mut Vec<u8>) {
    let frame = self
      .newest
      .take()
      .expect("each frame event follows a publish into an empty slot");
    self.spare = Some(std::mem::replace(rgba, frame));
  }
}

/// state the stream callbacks and the command handler share
///
/// all of them run on the stream thread, which is what `Rc<RefCell>` is for
/// here. none of them calls another with a borrow held
struct Shared {
  /// the newest fixated format
  ///
  /// its size moves when the producer renegotiates
  format: Option<Negotiated>,
  /// the converter frames go through, with the source size it was built for
  ///
  /// set by [`Command::Start`]. frames from before that are handed straight
  /// back
  conv: Option<Fitted>,
  handoff: Arc<Mutex<Handoff>>,
  events: Sender<Event>,
}

impl Shared {
  fn report(&self, event: Event) {
    // fails only when the recording side is gone, and it stopped listening on
    // purpose then
    let _ = self.events.send(event);
  }
}

pub(crate) struct PipewireFrameSource<'w> {
  events: Receiver<Event>,
  handoff: Arc<Mutex<Handoff>>,
  commands: pw::channel::Sender<Command>,
  /// the stream thread, taken by drop to join
  thread: Option<JoinHandle<()>>,
  /// rebuilds the converter when the size changes
  warmed: &'w Prewarmed,
  /// the source size the stream thread's converter was built for
  src: (u32, u32),
  /// the encoder's frame size, which every rebuilt converter letterboxes into
  ///
  /// set by [`PipewireFrameSource::start`]
  canvas: Option<(u32, u32)>,
  /// the newest frame
  ///
  /// it stays the last frame across a converter rebuild, so a resize shows
  /// no black frames
  rgba: Vec<u8>,
  /// the size at connect, which the first converter is built for
  pub width: u32,
  pub height: u32,
  /// KWin's cast feeding the node
  ///
  /// a field drops after `Drop::drop`, so KWin closes the cast only once the
  /// stream thread has stopped and unlinked
  _cast: Screencast,
}

impl<'w> PipewireFrameSource<'w> {
  /// connects to the node `cast` streams into and negotiates a dmabuf format
  ///
  /// the format is one the `warmed` device imports, at most `fps` frames a
  /// second. returns once the producer has fixated one, with the stream
  /// paused. the source keeps `cast` open until it drops
  #[tracing::instrument(
    level = "debug",
    name = "pipewire_connect",
    skip_all,
    fields(node = cast.node, fps = fps)
  )]
  pub(crate) fn connect(cast: Screencast, warmed: &'w Prewarmed, fps: u32) -> Result<Self> {
    let node = cast.node;
    let formats = format_pods(&yip_render::gpu::dmabuf_modifier_query(warmed), fps)?;
    // unbounded, since frames go through the handoff and at most one frame
    // event waits at a time
    let (events_tx, events) = std::sync::mpsc::channel::<Event>();
    let (commands, commands_rx) = pw::channel::channel::<Command>();
    let handoff = Arc::new(Mutex::new(Handoff::default()));
    let thread = std::thread::Builder::new()
      .name("rec-video".into())
      .spawn({
        let handoff = Arc::clone(&handoff);
        move || {
          if let Err(e) = stream_thread(node, &formats, handoff, events_tx.clone(), commands_rx) {
            // fails only when the recording side is gone, and it stopped
            // listening on purpose then
            let _ = events_tx.send(Event::Failed(format!("{e:#}")));
          }
        }
      })
      .context("spawning the PipeWire video thread")?;
    let format = match events.recv_timeout(NEGOTIATION_TIMEOUT) {
      Ok(Event::Format(format)) => format,
      Ok(Event::Frame) => unreachable!("frames flow only after start"),
      Ok(Event::Failed(e)) => {
        crate::pw_thread::stop(&commands, Command::Stop, thread);
        bail!("negotiating with PipeWire node {node}: {e}");
      }
      Err(RecvTimeoutError::Timeout) => {
        crate::pw_thread::stop(&commands, Command::Stop, thread);
        bail!(
          "PipeWire node {node} settled on no dmabuf format within {}s",
          NEGOTIATION_TIMEOUT.as_secs()
        );
      }
      Err(RecvTimeoutError::Disconnected) => {
        crate::pw_thread::stop(&commands, Command::Stop, thread);
        bail!("the PipeWire video thread died while negotiating with node {node}");
      }
    };
    tracing::debug!(
      fourcc = format_args!("{:#x}", format.fourcc),
      modifier = format_args!("{:#x}", format.modifier),
      width = format.width,
      height = format.height,
      "PipeWire video format",
    );
    Ok(Self {
      events,
      handoff,
      commands,
      thread: Some(thread),
      warmed,
      src: (format.width, format.height),
      canvas: None,
      rgba: Vec::new(),
      width: format.width,
      height: format.height,
      _cast: cast,
    })
  }

  /// hands over the converter and lets frames flow
  ///
  /// the converter is built for the size at connect
  pub(crate) fn start(&mut self, conv: FrameConverter) -> Result<()> {
    self.rgba = vec![0u8; conv.rgba.len()];
    self.canvas = Some(conv.size());
    self.send(Command::Start((conv, self.src)))
  }

  fn send(&self, command: Command) -> Result<()> {
    self
      .commands
      .send(command)
      .map_err(|_| anyhow!("signalling the PipeWire video thread"))
  }

  /// rebuilds the converter when the producer renegotiated a new size
  ///
  /// the new size letterboxes into the encoder's, and the stream thread
  /// converts the frame it held back for it as soon as it arrives
  fn refit(&mut self, format: Negotiated) -> Result<()> {
    let size = (format.width, format.height);
    if size == self.src {
      return Ok(());
    }
    let canvas = self.canvas.expect("frames flow only after start");
    // debug, since a resizing cast window renegotiates every animation frame
    tracing::debug!(
      width = size.0,
      height = size.1,
      "source resized, letterboxing into the original canvas",
    );
    let conv = FrameConverter::new_fit(self.warmed, size, BufferTransform::Normal, canvas);
    self.send(Command::Refit((conv, size)))?;
    self.src = size;
    Ok(())
  }
}

impl FrameSource for PipewireFrameSource<'_> {
  fn next_frame(&mut self, deadline: Instant) -> Result<bool> {
    let mut fresh = false;
    loop {
      // after one frame only what's already queued gets read, so a format
      // change queued behind it applies now. an expired deadline still gets
      // one non-blocking pass
      let event = if fresh {
        match self.events.try_recv() {
          Ok(event) => event,
          // a disconnect shows up on the next call, after this frame
          Err(_) => return Ok(true),
        }
      } else {
        match self
          .events
          .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        {
          Ok(event) => event,
          Err(RecvTimeoutError::Timeout) => return Ok(false),
          Err(RecvTimeoutError::Disconnected) => bail!("the PipeWire video thread stopped"),
        }
      };
      match event {
        Event::Frame => {
          self
            .handoff
            .lock()
            .expect("handoff mutex")
            .take(&mut self.rgba);
          fresh = true;
        }
        Event::Format(format) => self.refit(format)?,
        Event::Failed(e) => bail!("{e}"),
      }
    }
  }

  fn rgba(&self) -> &[u8] {
    &self.rgba
  }
}

impl Drop for PipewireFrameSource<'_> {
  fn drop(&mut self) {
    if let Some(thread) = self.thread.take() {
      crate::pw_thread::stop(&self.commands, Command::Stop, thread);
    }
  }
}

/// runs the stream on `node` until [`Command::Stop`] or a failure
fn stream_thread(
  node: u32,
  formats: &[Vec<u8>],
  handoff: Arc<Mutex<Handoff>>,
  events: Sender<Event>,
  commands: pw::channel::Receiver<Command>,
) -> Result<()> {
  pw::init();
  let mainloop = pw::main_loop::MainLoopRc::new(None).context("creating the PipeWire main loop")?;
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
  let shared = Rc::new(RefCell::new(Shared {
    format: None,
    conv: None,
    handoff,
    events,
  }));
  let listener = stream
    .add_local_listener_with_user_data(())
    .state_changed({
      let shared = Rc::clone(&shared);
      let mainloop = mainloop.clone();
      move |_, (), old, new| {
        tracing::debug!(?old, ?new, "PipeWire video stream state");
        match new {
          StreamState::Error(e) => fail(&shared, &mainloop, format!("PipeWire stream error: {e}")),
          StreamState::Unconnected => {
            fail(
              &shared,
              &mainloop,
              "the PipeWire stream disconnected".into(),
            );
          }
          _ => {}
        }
      }
    })
    .param_changed({
      let shared = Rc::clone(&shared);
      let mainloop = mainloop.clone();
      move |stream, (), id, param| {
        let Some(param) = param else { return };
        if id != ParamType::Format.as_raw() {
          return;
        }
        if let Err(e) = on_format(stream, &shared, param) {
          fail(&shared, &mainloop, format!("{e:#}"));
        }
      }
    })
    .process({
      let shared = Rc::clone(&shared);
      let mainloop = mainloop.clone();
      move |stream, ()| {
        if let Err(e) = on_process(stream, &shared) {
          fail(&shared, &mainloop, format!("{e:#}"));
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

  let commands = commands.attach(mainloop.loop_(), {
    let shared = Rc::clone(&shared);
    let mainloop = mainloop.clone();
    let stream = stream.clone();
    move |command| {
      let done = match command {
        Command::Start(fitted) => {
          shared.borrow_mut().conv = Some(fitted);
          stream
            .set_active(true)
            .context("activating the PipeWire stream")
            .inspect(|()| tracing::debug!("PipeWire video stream activated"))
        }
        Command::Refit(fitted) => {
          shared.borrow_mut().conv = Some(fitted);
          on_process(&stream, &shared)
        }
        Command::Stop => {
          mainloop.quit();
          Ok(())
        }
      };
      if let Err(e) = done {
        fail(&shared, &mainloop, format!("{e:#}"));
      }
    }
  });

  mainloop.run();
  // the listener points at the stream without owning it, so it unregisters
  // before the last stream handle goes
  drop(commands);
  drop(listener);
  drop(stream);
  Ok(())
}

/// reports why the stream can't deliver frames and ends its thread
fn fail(shared: &RefCell<Shared>, mainloop: &pw::main_loop::MainLoopRc, error: String) {
  shared.borrow().report(Event::Failed(error));
  mainloop.quit();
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
/// taken, answered with dmabuf-only buffers and reported. the first one also
/// pauses the stream until start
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
  let first = shared.borrow_mut().format.replace(format).is_none();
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
    .context("answering the format with dmabuf buffers")?;
  if first {
    stream
      .set_active(false)
      .context("pausing the PipeWire stream")?;
  }
  shared.borrow().report(Event::Format(format));
  Ok(())
}

/// converts the newest queued frame
///
/// older ones go straight back to the producer, and the newest goes back when
/// this returns. after a resize the frames stay queued until
/// [`Command::Refit`] brings a converter for the new size and calls this again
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
  // every converter renders at the encoder's size, so any spare fits
  let notify = s
    .handoff
    .lock()
    .expect("handoff mutex")
    .publish(&mut conv.rgba);
  if notify {
    s.report(Event::Frame);
  }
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

#[cfg(test)]
mod tests {
  use super::Handoff;

  #[test]
  fn handoff_holds_three_buffers_whatever_the_reader_does() {
    let mut handoff = Handoff::default();
    let mut converted = vec![0u8; 4];
    let mut reader = vec![0u8; 4];
    let mut notices = 0;
    // a reader that stalls for a while, then reads every few frames
    for i in 0..1000u32 {
      converted.fill(u8::try_from(i % 256).expect("below 256"));
      if handoff.publish(&mut converted) {
        notices += 1;
      }
      let held = usize::from(handoff.newest.is_some()) + usize::from(handoff.spare.is_some());
      assert!(held <= 1, "slot and spare hold {held} buffers at frame {i}");
      if i > 500 && i % 7 == 0 {
        handoff.take(&mut reader);
        // the reader gets the newest frame, not the oldest unread one
        assert_eq!(reader[0], u8::try_from(i % 256).expect("below 256"));
      }
    }
    // one notice per read plus the first, never one per frame
    assert_eq!(notices, 1 + (501..1000).filter(|i| i % 7 == 0).count());
  }
}
