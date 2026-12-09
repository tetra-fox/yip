//! the PipeWire audio backend
//!
//! a capture stream on the default sink's monitor, running its own main loop
//! on its own thread. samples arrive in the process callback as interleaved
//! f32, and the stream's built-in adapter converts whatever the graph runs to
//! what [`super::RATE`] asks for
//!
//! the backend talks to PipeWire directly: a wayland desktop that can
//! screenshare already runs it

use std::sync::mpsc::{RecvTimeoutError, Sender};
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow};
use pipewire as pw;
use pw::stream::StreamState;
use pw::{properties::properties, spa};
use spa::pod::Pod;

use super::{AudioBackend, AudioChunk, CHANNELS, RATE};

/// how long the stream gets to link up and start streaming
///
/// the session manager links it to the default sink's monitor within
/// milliseconds when the graph works
const START_TIMEOUT: Duration = Duration::from_secs(5);

/// whether the stream reached [`StreamState::Streaming`], or why it never did
type Ready = Result<(), String>;

struct PipewireBackend {
  stop: pw::channel::Sender<()>,
  thread: Option<std::thread::JoinHandle<()>>,
}

impl AudioBackend for PipewireBackend {
  fn stop(&mut self) {
    if let Some(thread) = self.thread.take() {
      yip_capture::pipewire::stop_thread(&self.stop, (), thread);
    }
  }
}

/// connects to the PipeWire graph and starts capturing into `tx`
///
/// returns once the stream is streaming. the capture thread ends, dropping
/// `tx`, when the stream fails later
pub(super) fn start(tx: Sender<AudioChunk>) -> Result<Box<dyn AudioBackend>> {
  let (stop_tx, stop_rx) = pw::channel::channel::<()>();
  let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Ready>();
  let thread = std::thread::Builder::new()
    .name("rec-audio".into())
    .spawn(move || {
      if let Err(e) = capture_thread(&tx, stop_rx, ready_tx.clone()) {
        // fails only when start() already gave up waiting
        let _ = ready_tx.send(Err(format!("{e:#}")));
      }
    })
    .context("spawning audio thread")?;
  let mut backend = PipewireBackend {
    stop: stop_tx,
    thread: Some(thread),
  };
  let ready = match ready_rx.recv_timeout(START_TIMEOUT) {
    Ok(ready) => ready.map_err(|e| anyhow!("{e}")),
    Err(RecvTimeoutError::Timeout) => Err(anyhow!(
      "the desktop audio stream didn't start within {}s (is the session manager running?)",
      START_TIMEOUT.as_secs()
    )),
    Err(RecvTimeoutError::Disconnected) => Err(anyhow!("audio thread died before connecting")),
  };
  if let Err(e) = ready {
    backend.stop();
    return Err(e);
  }
  tracing::debug!(rate = RATE, channels = CHANNELS, "desktop audio streaming");
  Ok(Box::new(backend))
}

fn capture_thread(
  tx: &Sender<AudioChunk>,
  stop_rx: pw::channel::Receiver<()>,
  ready_tx: Sender<Ready>,
) -> Result<()> {
  pw::init();
  let mainloop = pw::main_loop::MainLoopRc::new(None).context("creating the PipeWire main loop")?;
  let context =
    pw::context::ContextRc::new(&mainloop, None).context("creating the PipeWire context")?;
  let core = context
    .connect_rc(None)
    .context("connecting to PipeWire (is the PipeWire daemon running?)")?;

  let props = properties! {
      *pw::keys::MEDIA_TYPE => "Audio",
      *pw::keys::MEDIA_CATEGORY => "Capture",
      *pw::keys::MEDIA_ROLE => "Screen",
      // the default sink's monitor: what the user hears, not the mic
      *pw::keys::STREAM_CAPTURE_SINK => "true",
  };
  let stream = pw::stream::StreamRc::new(core, "yip-audio", props)?;

  let sender = tx.clone();
  let _listener = stream
    .add_local_listener_with_user_data(Some(ready_tx))
    .state_changed({
      let mainloop = mainloop.clone();
      move |_, ready, old, new| {
        tracing::debug!(?old, ?new, "PipeWire audio stream state");
        let failure = match new {
          StreamState::Streaming => {
            if let Some(ready) = ready.take() {
              // fails only when start() gave up waiting and already queued a stop
              let _ = ready.send(Ok(()));
            }
            return;
          }
          StreamState::Error(e) => format!("PipeWire audio stream error: {e}"),
          StreamState::Unconnected => "the PipeWire audio stream disconnected".into(),
          StreamState::Connecting | StreamState::Paused => return,
        };
        if let Some(ready) = ready.take() {
          // fails only when start() gave up waiting and already queued a stop
          let _ = ready.send(Err(failure));
        } else {
          tracing::error!("desktop audio stopped: {failure}");
        }
        mainloop.quit();
      }
    })
    .process(move |stream, _| {
      if let Some(mut buffer) = stream.dequeue_buffer() {
        let received = std::time::Instant::now();
        let datas = buffer.datas_mut();
        if datas.is_empty() {
          tracing::trace!("audio buffer with no data, skipped");
          return;
        }
        let data = &mut datas[0];
        let offset = data.chunk().offset() as usize;
        let n_bytes = data.chunk().size() as usize;
        if let Some(bytes) = data.data() {
          tracing::trace!(bytes = n_bytes, "audio buffer received");
          let valid = bytes.get(offset..).unwrap_or_default();
          // whole stereo frames only. a lone trailing sample would swap the
          // channels for the rest of the recording
          let frame_bytes = 4 * CHANNELS as usize;
          let n = n_bytes.min(valid.len()) / frame_bytes * frame_bytes;
          let samples: Vec<f32> = valid[..n]
            .as_chunks::<4>()
            .0
            .iter()
            .map(|c| f32::from_le_bytes(*c))
            .collect();
          // send fails when the recording loop is gone. the stop signal is
          // already on its way then
          let _ = sender.send(AudioChunk { received, samples });
        }
      }
    })
    .register()?;

  // ask for exactly what the encoder takes. the stream adapter converts
  // and resamples from whatever the graph runs
  let mut audio_info = spa::param::audio::AudioInfoRaw::new();
  audio_info.set_format(spa::param::audio::AudioFormat::F32LE);
  audio_info.set_rate(RATE);
  audio_info.set_channels(CHANNELS);
  let obj = spa::pod::Object {
    type_: spa::utils::SpaTypes::ObjectParamFormat.as_raw(),
    id: spa::param::ParamType::EnumFormat.as_raw(),
    properties: audio_info.into(),
  };
  let values: Vec<u8> = spa::pod::serialize::PodSerializer::serialize(
    std::io::Cursor::new(Vec::new()),
    &spa::pod::Value::Object(obj),
  )
  .map_err(|e| anyhow!("serializing format pod: {e:?}"))?
  .0
  .into_inner();
  let mut params = [Pod::from_bytes(&values).context("format pod")?];

  stream
    .connect(
      spa::utils::Direction::Input,
      None,
      pw::stream::StreamFlags::AUTOCONNECT
        | pw::stream::StreamFlags::MAP_BUFFERS
        | pw::stream::StreamFlags::RT_PROCESS,
      &mut params,
    )
    .context("connecting audio capture stream")?;

  let _receiver = stop_rx.attach(mainloop.loop_(), {
    let mainloop = mainloop.clone();
    move |()| mainloop.quit()
  });

  mainloop.run();
  Ok(())
}
