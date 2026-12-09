//! reading video frames from a PipeWire node
//!
//! the route KWin's screencast and mutter's ScreenCast take. the stream runs
//! its own PipeWire loop on its own thread, so it answers the server whatever
//! the caller is doing. a client that stops dispatching mid-negotiation
//! stalls new links across the whole graph, other apps' streams and audio
//! included
//!
//! each frame goes through the caller's [`FrameSink`] on the stream thread
//! while the buffer is still dequeued, so the producer can't reuse the buffer
//! before the sink has read it
//!
//! the caller offers dmabufs or memory, never both. dmabuf offers carry
//! the driver's modifiers and nothing else, so a producer that can't share a
//! dmabuf fails negotiation instead of falling back to memory
//!
//! dmabuf streams ask for explicit sync when a render node can wait on
//! timeline syncobjs: the frame the sink reads waits on its acquire point,
//! and every buffer handed back has its release point signaled, read or
//! skipped. a producer that answers with
//! plain dmabufs gets the implicit fence wait in [`wait_for_writes`]. mutter
//! on NVIDIA hands out dmabufs only with explicit sync, since that driver
//! attaches no implicit fences
//!
//! PipeWire negotiates a format only for an active stream, so the stream
//! connects active and pauses as soon as the producer has fixated one. that
//! settles the frame size before the caller builds its sink, and nothing
//! flows until [`PipewireStream::start`] reactivates it
//!
//! a producer may renegotiate the size mid-stream (a cast window resizing).
//! frames wait in the queue until [`PipewireStream::replace_sink`] brings a
//! sink built for the new size

use std::cell::RefCell;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, RawFd};
use std::rc::Rc;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::thread::JoinHandle;
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow, bail};
use drm::control::Device as _;
use drm_fourcc::DrmFourcc;
use pipewire as pw;
use pw::properties::properties;
use pw::spa;
use pw::stream::{StreamFlags, StreamRc, StreamState};
use spa::buffer::meta::MetaSyncTimeline;
use spa::buffer::{ChunkFlags, DataType};
use spa::param::ParamType;
use spa::param::format::{FormatProperties, MediaSubtype, MediaType};
use spa::param::video::{VideoFormat, VideoInfoRaw};
use spa::pod::serialize::PodSerializer;
use spa::pod::{ChoiceValue, Object, Pod, PodPropFlags, Property, PropertyFlags, Value};
use spa::utils::{Choice, ChoiceEnum, ChoiceFlags, Fraction, Id, SpaTypes};
use wayland_client::protocol::wl_shm;

use super::mutter::MutterCast;
use super::pw_thread;
use super::screencast::Screencast;
use super::shm::shm_format;
use super::wait::COMPOSITOR_TIMEOUT;
use crate::ModifierQuery;
use crate::dmabuf::{DmabufHandle, FOURCC_PREFERENCE};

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
/// past this the stream gives up on a stalled negotiation
const NEGOTIATION_TIMEOUT: Duration = COMPOSITOR_TIMEOUT;

/// how long a frame waits for the producer to reach its acquire point
const ACQUIRE_TIMEOUT: Duration = Duration::from_secs(1);

/// a PipeWire node a compositor casts into, and the cast feeding it
///
/// dropping it closes the cast
pub struct PipewireNode {
  pub id: u32,
  _cast: Cast,
}

#[expect(dead_code, reason = "held for its drop, which closes the cast")]
enum Cast {
  Kwin(Screencast),
  Mutter(MutterCast),
}

impl From<Screencast> for PipewireNode {
  fn from(cast: Screencast) -> Self {
    Self {
      id: cast.node,
      _cast: Cast::Kwin(cast),
    }
  }
}

impl From<MutterCast> for PipewireNode {
  fn from(cast: MutterCast) -> Self {
    Self {
      id: cast.node,
      _cast: Cast::Mutter(cast),
    }
  }
}

/// what buffers the stream asks the producer for
pub enum Offer<'a> {
  /// dmabufs with the modifiers the driver reports
  Dmabuf(ModifierQuery<'a>),
  /// memory the stream maps and the CPU reads
  Memory,
}

/// the format the producer fixated
#[derive(Clone, Copy, Debug)]
pub struct Negotiated {
  pub fourcc: u32,
  /// `None` for a memory format
  pub modifier: Option<u64>,
  pub width: u32,
  pub height: u32,
}

/// one frame, valid while the sink runs
pub enum Frame<'a> {
  /// the fd is the sink's own, but the producer gets the buffer back and
  /// writes it again once the sink returns. the sink finishes every gpu
  /// read of it before then
  Dmabuf(DmabufHandle),
  Memory {
    data: &'a [u8],
    width: u32,
    height: u32,
    stride: u32,
    format: wl_shm::Format,
  },
}

/// takes each frame on the stream thread
///
/// returns whether the reader should hear of it through
/// [`StreamEvent::Frame`]
pub type FrameSink = Box<dyn FnMut(Frame<'_>) -> Result<bool> + Send>;

/// what the stream thread reports
pub enum StreamEvent {
  /// the producer fixated a format, again on every renegotiation
  Format(Negotiated),
  /// the sink asked for the reader to hear of a frame
  Frame,
  /// why the stream can't deliver frames any more
  Failed(String),
}

/// what the caller asks of the stream thread
enum Command {
  /// takes the first sink, for frames of a size, and lets frames flow
  Start(FrameSink, (u32, u32)),
  /// swaps in a sink built for a renegotiated size
  Replace(FrameSink, (u32, u32)),
  /// ends the stream and its thread
  Stop,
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
  /// the sink frames go through, with the size it was built for
  ///
  /// set by [`Command::Start`]. frames from before that are handed straight
  /// back
  sink: Option<(FrameSink, (u32, u32))>,
  /// the device dmabuf frames wait and signal syncobjs on
  ///
  /// `None` for memory streams, and where no render node has timeline
  /// syncobjs. the stream then asks for no explicit sync
  sync: Option<SyncDevice>,
  events: Sender<StreamEvent>,
}

impl Shared {
  /// releases a frame that goes back to the producer unread
  ///
  /// explicit sync producers reuse a buffer only past its release point.
  /// it needs no acquire wait: the release point counts as reached only once
  /// the producer's earlier points have
  fn release_unread(&self, buffer: &mut pw::buffer::Buffer<'_>) -> Result<()> {
    let Some(timeline) = timeline(buffer)? else {
      return Ok(());
    };
    let sync = self
      .sync
      .as_ref()
      .context("the producer sent syncobjs, which yip didn't ask for")?;
    // SAFETY: the fd belongs to `buffer`, still dequeued while borrowed here
    let release = unsafe { BorrowedFd::borrow_raw(timeline.release) };
    sync.release(release, timeline.release_point)
  }

  fn report(&self, event: StreamEvent) {
    // fails only when the reader is gone, and it stopped listening on
    // purpose then
    let _ = self.events.send(event);
  }
}

/// a stream on one PipeWire node, run on its own thread
pub struct PipewireStream {
  events: Receiver<StreamEvent>,
  commands: pw::channel::Sender<Command>,
  /// the stream thread, taken by drop to join
  thread: Option<JoinHandle<()>>,
  /// the format at connect
  pub format: Negotiated,
  /// the cast feeding the node
  ///
  /// a field drops after `Drop::drop`, so the cast closes only once the
  /// stream thread has stopped and unlinked
  _node: PipewireNode,
}

impl PipewireStream {
  /// connects to `node` and negotiates a format of `offer`, at most `fps`
  /// frames a second
  ///
  /// returns once the producer has fixated one, with the stream paused
  #[tracing::instrument(level = "debug", name = "pipewire_connect", skip_all, fields(node = node.id, fps))]
  pub fn connect(node: PipewireNode, offer: Offer<'_>, fps: u32) -> Result<Self> {
    let id = node.id;
    let memory = matches!(offer, Offer::Memory);
    let formats = format_pods(&offer, fps)?;
    // unbounded, since the sinks notify only when a slot empties and at most
    // one format event waits per renegotiation
    let (events_tx, events) = std::sync::mpsc::channel::<StreamEvent>();
    let (commands, commands_rx) = pw::channel::channel::<Command>();
    let thread = std::thread::Builder::new()
      .name("pw-video".into())
      .spawn(move || {
        if let Err(e) = stream_thread(id, &formats, memory, events_tx.clone(), commands_rx) {
          // fails only when the reader is gone, and it stopped listening on
          // purpose then
          let _ = events_tx.send(StreamEvent::Failed(format!("{e:#}")));
        }
      })
      .context("spawning the PipeWire video thread")?;
    let format = match events.recv_timeout(NEGOTIATION_TIMEOUT) {
      Ok(StreamEvent::Format(format)) => format,
      Ok(StreamEvent::Frame) => unreachable!("frames flow only after start"),
      Ok(StreamEvent::Failed(e)) => {
        pw_thread::stop(&commands, Command::Stop, thread);
        bail!("negotiating with PipeWire node {id}: {e}");
      }
      Err(RecvTimeoutError::Timeout) => {
        pw_thread::stop(&commands, Command::Stop, thread);
        bail!(
          "PipeWire node {id} settled on no format within {}s",
          NEGOTIATION_TIMEOUT.as_secs()
        );
      }
      Err(RecvTimeoutError::Disconnected) => {
        pw_thread::stop(&commands, Command::Stop, thread);
        bail!("the PipeWire video thread died while negotiating with node {id}");
      }
    };
    tracing::debug!(
      fourcc = format_args!("{:#x}", format.fourcc),
      modifier = ?format.modifier,
      width = format.width,
      height = format.height,
      "PipeWire video format",
    );
    Ok(Self {
      events,
      commands,
      thread: Some(thread),
      format,
      _node: node,
    })
  }

  /// hands over the sink, built for frames of `size`, and lets frames flow
  pub fn start(&self, sink: FrameSink, size: (u32, u32)) -> Result<()> {
    self.send(Command::Start(sink, size))
  }

  /// swaps in a sink built for a renegotiated `size`
  ///
  /// frames held back for that size go through it as soon as it arrives
  pub fn replace_sink(&self, sink: FrameSink, size: (u32, u32)) -> Result<()> {
    self.send(Command::Replace(sink, size))
  }

  /// the stream thread's reports, in order
  pub const fn events(&self) -> &Receiver<StreamEvent> {
    &self.events
  }

  fn send(&self, command: Command) -> Result<()> {
    self
      .commands
      .send(command)
      .map_err(|_| anyhow!("signalling the PipeWire video thread"))
  }
}

impl Drop for PipewireStream {
  fn drop(&mut self) {
    if let Some(thread) = self.thread.take() {
      pw_thread::stop(&self.commands, Command::Stop, thread);
    }
  }
}

/// runs the stream on `node` until [`Command::Stop`] or a failure
fn stream_thread(
  node: u32,
  formats: &[Vec<u8>],
  memory: bool,
  events: Sender<StreamEvent>,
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
  let sync = if memory {
    None
  } else {
    // without one, frames fall back to the implicit fence wait
    SyncDevice::open()
      .inspect_err(|e| tracing::debug!("no explicit sync for the PipeWire stream: {e:#}"))
      .ok()
  };
  let shared = Rc::new(RefCell::new(Shared {
    format: None,
    sink: None,
    sync,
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
  let mut flags = StreamFlags::AUTOCONNECT | StreamFlags::DONT_RECONNECT;
  if memory {
    flags |= StreamFlags::MAP_BUFFERS;
  }
  stream
    .connect(spa::utils::Direction::Input, Some(node), flags, &mut params)
    .with_context(|| format!("connecting to PipeWire node {node}"))?;

  let commands = commands.attach(mainloop.loop_(), {
    let shared = Rc::clone(&shared);
    let mainloop = mainloop.clone();
    let stream = stream.clone();
    move |command| {
      let done = match command {
        Command::Start(sink, size) => {
          shared.borrow_mut().sink = Some((sink, size));
          stream
            .set_active(true)
            .context("activating the PipeWire stream")
            .inspect(|()| tracing::debug!("PipeWire video stream activated"))
        }
        Command::Replace(sink, size) => {
          shared.borrow_mut().sink = Some((sink, size));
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
  shared.borrow().report(StreamEvent::Failed(error));
  mainloop.quit();
}

/// builds one EnumFormat per fourcc the offer can take, in preference order
///
/// a dmabuf offer takes only fourccs the driver has modifiers for, each with
/// every modifier left for the producer to pick
fn format_pods(offer: &Offer<'_>, fps: u32) -> Result<Vec<Vec<u8>>> {
  let max_rate = Fraction { num: fps, denom: 1 };
  let mut pods = Vec::new();
  for (fourcc, spa_format) in FOURCC_PREFERENCE.map(|fourcc| {
    let (_, spa_format) = SPA_FORMATS
      .iter()
      .find(|(f, _)| *f == fourcc)
      .expect("SPA_FORMATS names every FOURCC_PREFERENCE entry");
    (fourcc, *spa_format)
  }) {
    let mut properties = vec![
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
    ];
    if let Offer::Dmabuf(modifier_query) = offer {
      // a pipewire producer names no device
      let modifiers: Vec<i64> = modifier_query(None, fourcc)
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
      properties.push(Property {
        key: FormatProperties::VideoModifier.as_raw(),
        flags: PropertyFlags::MANDATORY | PropertyFlags::DONT_FIXATE,
        value: Value::Choice(ChoiceValue::Long(Choice(
          ChoiceFlags::empty(),
          ChoiceEnum::Enum {
            default: first,
            alternatives: modifiers,
          },
        ))),
      });
    }
    tracing::debug!(
      fourcc = format_args!("{fourcc:#x}"),
      ?spa_format,
      "offering format"
    );
    pods.push(serialize(Object {
      type_: SpaTypes::ObjectParamFormat.as_raw(),
      id: ParamType::EnumFormat.as_raw(),
      properties,
    })?);
  }
  if pods.is_empty() {
    bail!("the gpu driver reports no dmabuf modifiers for any format yip imports");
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
/// an unfixated modifier list waits for the producer's pick. a fixated format
/// is taken, answered with buffers of its kind and reported. the first one
/// also pauses the stream until start
fn on_format(stream: &pw::stream::Stream, shared: &RefCell<Shared>, param: &Pod) -> Result<()> {
  let object = param
    .as_object()
    .map_err(|e| anyhow!("format param isn't an object: {e}"))?;
  let modifier = object.find_prop(Id(FormatProperties::VideoModifier.as_raw()));
  if modifier.is_some_and(|m| m.flags().contains(PodPropFlags::DONT_FIXATE)) {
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
    modifier: modifier.map(|_| info.modifier()),
    width: info.size().width,
    height: info.size().height,
  };
  if format.width == 0 || format.height == 0 {
    bail!("the producer fixated a zero-sized format");
  }
  // trace, since a resizing cast window renegotiates every animation frame
  tracing::trace!(?format, "producer fixated a format");
  let first = shared.borrow_mut().format.replace(format).is_none();
  let explicit_sync = format.modifier.is_some() && shared.borrow().sync.is_some();
  let params = buffer_params(format.modifier.is_some(), explicit_sync)?;
  let mut pods = params
    .iter()
    .map(|bytes| Pod::from_bytes(bytes).context("buffers pod"))
    .collect::<Result<Vec<_>>>()?;
  stream
    .update_params(&mut pods)
    .context("answering the format with its buffers")?;
  if first {
    stream
      .set_active(false)
      .context("pausing the PipeWire stream")?;
  }
  shared.borrow().report(StreamEvent::Format(format));
  Ok(())
}

/// the Buffers and Meta params that answer a fixated format
///
/// the explicit sync layout comes first, with two extra blocks for the
/// acquire and release syncobjs. the plain layout after it is what a
/// producer without explicit sync picks
fn buffer_params(dmabuf: bool, explicit_sync: bool) -> Result<Vec<Vec<u8>>> {
  let data_types = if dmabuf {
    1 << DataType::DmaBuf.as_raw()
  } else {
    (1 << DataType::MemFd.as_raw()) | (1 << DataType::MemPtr.as_raw())
  };
  let data_type = || {
    Property::new(
      spa::sys::SPA_PARAM_BUFFERS_dataType,
      Value::Choice(ChoiceValue::Int(Choice(
        ChoiceFlags::empty(),
        ChoiceEnum::Flags {
          default: data_types,
          flags: vec![data_types],
        },
      ))),
    )
  };
  let mut params = Vec::new();
  if explicit_sync {
    params.push(serialize(Object {
      type_: SpaTypes::ObjectParamBuffers.as_raw(),
      id: ParamType::Buffers.as_raw(),
      properties: vec![
        data_type(),
        Property::new(spa::sys::SPA_PARAM_BUFFERS_blocks, Value::Int(3)),
        Property {
          key: spa::sys::SPA_PARAM_BUFFERS_metaType,
          flags: PropertyFlags::MANDATORY,
          value: Value::Int(1 << spa::sys::SPA_META_SyncTimeline),
        },
      ],
    })?);
  }
  params.push(serialize(Object {
    type_: SpaTypes::ObjectParamBuffers.as_raw(),
    id: ParamType::Buffers.as_raw(),
    properties: vec![data_type()],
  })?);
  if explicit_sync {
    let size = i32::try_from(size_of::<MetaSyncTimeline>()).expect("a meta struct fits an i32");
    params.push(serialize(Object {
      type_: SpaTypes::ObjectParamMeta.as_raw(),
      id: ParamType::Meta.as_raw(),
      properties: vec![
        Property::new(
          spa::sys::SPA_PARAM_META_type,
          Value::Id(Id(spa::sys::SPA_META_SyncTimeline)),
        ),
        Property::new(spa::sys::SPA_PARAM_META_size, Value::Int(size)),
      ],
    })?);
  }
  Ok(params)
}

/// passes the newest queued frame to the sink
///
/// older ones go straight back to the producer, and the newest goes back when
/// this returns. after a resize the frames stay queued until
/// [`Command::Replace`] brings a sink for the new size and calls this again
fn on_process(stream: &pw::stream::Stream, shared: &RefCell<Shared>) -> Result<()> {
  {
    let s = shared.borrow();
    let format = s.format.expect("buffers flow only after a format");
    if let Some((_, size)) = &s.sink
      && *size != (format.width, format.height)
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
      shared.borrow().release_unread(&mut buffer)?;
      continue;
    }
    if let Some(mut older) = newest.replace(buffer) {
      shared.borrow().release_unread(&mut older)?;
    }
  }
  let Some(mut buffer) = newest else {
    return Ok(());
  };
  tracing::trace!(dequeued, "PipeWire video frame");
  let s = &mut *shared.borrow_mut();
  let Some((sink, _)) = s.sink.as_mut() else {
    tracing::debug!("dropping a frame from before the stream started");
    return s.release_unread(&mut buffer);
  };
  let timeline = timeline(&mut buffer)?;
  let sync = match timeline {
    Some(timeline) => {
      let sync = s
        .sync
        .as_ref()
        .context("the producer sent syncobjs, which yip didn't ask for")?;
      // SAFETY: the fd belongs to the dequeued buffer, which stays dequeued
      // until `buffer` drops at the end of this function
      let acquire = unsafe { BorrowedFd::borrow_raw(timeline.acquire) };
      sync.wait(acquire, timeline.acquire_point)?;
      Some((sync, timeline))
    }
    None => None,
  };
  let format = s.format.expect("buffers flow only after a format");
  let data = &mut buffer.datas_mut()[0];
  let chunk = data.chunk();
  let stride = u32::try_from(chunk.stride())
    .with_context(|| format!("frame stride {} is negative", chunk.stride()))?;
  let offset = chunk.offset();
  let frame = match (data.type_(), format.modifier) {
    (DataType::DmaBuf, Some(modifier)) => {
      // SAFETY: the fd belongs to the dequeued buffer, which stays dequeued
      // until `buffer` drops at the end of this function
      let fd = unsafe { BorrowedFd::borrow_raw(data.fd()) };
      if sync.is_none() {
        wait_for_writes(fd)?;
      }
      Frame::Dmabuf(DmabufHandle {
        fd: fd.try_clone_to_owned().context("dup dmabuf fd")?,
        width: format.width,
        height: format.height,
        stride,
        offset,
        fourcc: format.fourcc,
        modifier,
      })
    }
    (DataType::MemFd | DataType::MemPtr, None) => {
      let mapped = data
        .data()
        .context("the producer's memory frame isn't mapped")?;
      let data = mapped
        .get(offset as usize..)
        .context("the frame's offset is past its buffer")?;
      Frame::Memory {
        data,
        width: format.width,
        height: format.height,
        stride,
        format: shm_format(format.fourcc),
      }
    }
    (other, _) => bail!("the producer sent a {other:?} frame, which yip didn't ask for"),
  };
  let notify = sink(frame);
  // released whatever the sink made of the frame, since the producer won't
  // reuse the buffer before it
  if let Some((sync, timeline)) = sync {
    // SAFETY: the fd belongs to the dequeued buffer, which stays dequeued
    // until `buffer` drops at the end of this function
    let release = unsafe { BorrowedFd::borrow_raw(timeline.release) };
    sync.release(release, timeline.release_point)?;
  }
  if notify? {
    s.report(StreamEvent::Frame);
  }
  Ok(())
}

/// the syncobjs and points of a frame sent with explicit sync
///
/// the fds stay the buffer's, valid while it is dequeued
#[derive(Clone, Copy)]
struct Timeline {
  acquire: RawFd,
  release: RawFd,
  acquire_point: u64,
  release_point: u64,
}

/// reads the buffer's explicit sync, `None` for a plain single-plane frame
fn timeline(buffer: &mut pw::buffer::Buffer<'_>) -> Result<Option<Timeline>> {
  // copied out, since the datas borrow the buffer mutably
  let points = buffer
    .find_meta::<MetaSyncTimeline>()
    .map(|t| (t.acquire_point(), t.release_point()));
  match buffer.datas_mut() {
    [_] => Ok(None),
    [_, acquire, release]
      if acquire.type_().as_raw() == spa::sys::SPA_DATA_SyncObj
        && release.type_().as_raw() == spa::sys::SPA_DATA_SyncObj =>
    {
      let (acquire_point, release_point) =
        points.context("the producer sent syncobjs without timeline points")?;
      Ok(Some(Timeline {
        acquire: acquire.fd(),
        release: release.fd(),
        acquire_point,
        release_point,
      }))
    }
    _ => bail!("the producer sent a multi-plane frame: yip reads single-plane frames"),
  }
}

/// a DRM render node that can wait on and signal timeline syncobjs
///
/// syncobjs are DRM core objects, so any such node takes the producer's,
/// whichever gpu it renders on
struct SyncDevice(std::fs::File);

impl AsFd for SyncDevice {
  fn as_fd(&self) -> BorrowedFd<'_> {
    self.0.as_fd()
  }
}

impl drm::Device for SyncDevice {}
impl drm::control::Device for SyncDevice {}

impl SyncDevice {
  /// opens the first render node with timeline syncobjs
  fn open() -> Result<Self> {
    let mut nodes: Vec<_> = std::fs::read_dir("/dev/dri")
      .context("listing /dev/dri")?
      .filter_map(|entry| {
        // an entry that can't be read is a node this can't open either
        let path = entry.ok()?.path();
        path
          .file_name()?
          .to_str()?
          .starts_with("renderD")
          .then_some(path)
      })
      .collect();
    nodes.sort();
    for path in nodes {
      let file = match std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&path)
      {
        Ok(file) => file,
        Err(e) => {
          tracing::debug!(path = %path.display(), "opening a render node for syncobjs: {e}");
          continue;
        }
      };
      let device = Self(file);
      match drm::Device::get_driver_capability(&device, drm::DriverCapability::TimelineSyncObj) {
        Ok(0) => tracing::debug!(path = %path.display(), "render node has no timeline syncobjs"),
        Ok(_) => {
          tracing::debug!(path = %path.display(), "timeline syncobjs on this render node");
          return Ok(device);
        }
        Err(e) => tracing::debug!(path = %path.display(), "querying timeline syncobjs: {e}"),
      }
    }
    bail!("no render node has timeline syncobjs")
  }

  /// waits until the producer's syncobj reaches `point`
  fn wait(&self, syncobj: BorrowedFd<'_>, point: u64) -> Result<()> {
    let handle = self
      .fd_to_syncobj(syncobj, false)
      .context("importing the frame's acquire syncobj")?;
    let deadline = monotonic_nanos().saturating_add(
      i64::try_from(ACQUIRE_TIMEOUT.as_nanos()).expect("the acquire timeout fits an i64"),
    );
    // waits for submit too, in case the producer queued the frame before its
    // rendering had a fence
    let waited = self
      .syncobj_timeline_wait(&[handle], &[point], deadline, true, true, false)
      .with_context(|| {
        format!(
          "waiting {}s for the frame's acquire point",
          ACQUIRE_TIMEOUT.as_secs()
        )
      });
    self.destroy(handle);
    waited.map(drop)
  }

  /// tells the producer the frame's buffer is free again
  fn release(&self, syncobj: BorrowedFd<'_>, point: u64) -> Result<()> {
    let handle = self
      .fd_to_syncobj(syncobj, false)
      .context("importing the frame's release syncobj")?;
    let released = self.release_handle(handle, point);
    self.destroy(handle);
    released
  }

  fn release_handle(&self, handle: drm::control::syncobj::Handle, point: u64) -> Result<()> {
    // producers advance the timeline only on frames they rendered, so a
    // corrupted chunk's point may be reached already. signaling it again
    // would add a point out of order
    let mut reached = [0];
    self
      .syncobj_timeline_query(&[handle], &mut reached, false)
      .context("querying the frame's release point")?;
    if reached[0] >= point {
      return Ok(());
    }
    self
      .syncobj_timeline_signal(&[handle], &[point])
      .context("signaling the frame's release point")
  }

  fn destroy(&self, handle: drm::control::syncobj::Handle) {
    // the handle is only this device's name for the producer's syncobj, so
    // a leak costs a table slot and nothing the producer sees
    if let Err(e) = self.destroy_syncobj(handle) {
      tracing::debug!("destroying a syncobj handle: {e}");
    }
  }
}

/// CLOCK_MONOTONIC in nanoseconds, the clock syncobj waits take deadlines on
fn monotonic_nanos() -> i64 {
  let mut now = libc::timespec {
    tv_sec: 0,
    tv_nsec: 0,
  };
  // SAFETY: one valid timespec. CLOCK_MONOTONIC always exists on linux
  unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut now) };
  now.tv_sec * 1_000_000_000 + now.tv_nsec
}

/// waits until the producer's gpu writes to the dmabuf have landed
///
/// for producers that picked the layout without explicit sync. they may
/// queue the buffer with rendering still in flight, and polling a dmabuf for
/// reading waits on its write fences. returns at once when none are pending.
/// a driver that attaches no fences leaves nothing to wait on
fn wait_for_writes(fd: BorrowedFd<'_>) -> Result<()> {
  let mut pfd = libc::pollfd {
    fd: fd.as_raw_fd(),
    events: libc::POLLIN,
    revents: 0,
  };
  let timeout_ms =
    i32::try_from(ACQUIRE_TIMEOUT.as_millis()).expect("the acquire timeout fits an i32");
  loop {
    // SAFETY: one valid pollfd, timeout in ms. this runs on the pipewire
    // loop, which a fence that never signals would otherwise hold for good
    match unsafe { libc::poll(&raw mut pfd, 1, timeout_ms) } {
      0 => bail!(
        "the frame's dmabuf fence did not signal within {}s",
        ACQUIRE_TIMEOUT.as_secs()
      ),
      n if n > 0 => return Ok(()),
      _ => {}
    }
    let err = std::io::Error::last_os_error();
    if err.kind() != std::io::ErrorKind::Interrupted {
      return Err(err).context("waiting on the frame's dmabuf fence");
    }
  }
}
