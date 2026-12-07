//! the pipewire audio backend: a capture stream on the default sink's
//! monitor, running its own main loop on its own thread. samples arrive
//! in the process callback as interleaved f32; the stream's built-in
//! adapter converts whatever the graph runs to what [`super::RATE`]
//! asks for.
//!
//! pipewire is spoken natively rather than through pipewire-pulse: a
//! wayland desktop that can screenshare runs pipewire by definition,
//! and the native stream keeps per-application capture possible later

use std::sync::mpsc::Sender;

use anyhow::{Context as _, Result, anyhow};
use pipewire as pw;
use pw::{properties::properties, spa};
use spa::pod::Pod;

use super::{AudioBackend, CHANNELS, RATE};

struct PipewireBackend {
    stop: pw::channel::Sender<()>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl AudioBackend for PipewireBackend {
    fn stop(&mut self) {
        // send fails when the loop already quit; nothing to signal then
        let _ = self.stop.send(());
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// connect to the pipewire graph and start capturing into `tx`
pub(super) fn start(tx: Sender<Vec<f32>>) -> Result<Box<dyn AudioBackend>> {
    {
        let (stop_tx, stop_rx) = pw::channel::channel::<()>();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<(), String>>();
        let thread = std::thread::Builder::new()
            .name("rec-audio".into())
            .spawn(move || {
                if let Err(e) = capture_thread(&tx, stop_rx, &ready_tx) {
                    // the ready channel is dead once the loop runs; late
                    // errors can only be logged
                    let _ = ready_tx.send(Err(format!("{e:#}")));
                    tracing::warn!("audio capture ended: {e:#}");
                }
            })
            .context("spawning audio thread")?;
        match ready_rx.recv() {
            Ok(Ok(())) => Ok(Box::new(PipewireBackend {
                stop: stop_tx,
                thread: Some(thread),
            })),
            Ok(Err(e)) => Err(anyhow!("{e}")),
            Err(_) => Err(anyhow!("audio thread died before connecting")),
        }
    }
}

fn capture_thread(
    tx: &Sender<Vec<f32>>,
    stop_rx: pw::channel::Receiver<()>,
    ready_tx: &Sender<Result<(), String>>,
) -> Result<()> {
    pw::init();
    let mainloop = pw::main_loop::MainLoop::new(None).context("pipewire main loop")?;
    let context = pw::context::Context::new(&mainloop).context("pipewire context")?;
    let core = context
        .connect(None)
        .context("connecting to pipewire (is the pipewire daemon running?)")?;

    let props = properties! {
        *pw::keys::MEDIA_TYPE => "Audio",
        *pw::keys::MEDIA_CATEGORY => "Capture",
        *pw::keys::MEDIA_ROLE => "Screen",
        // the default sink's monitor: what the user hears, not the mic
        *pw::keys::STREAM_CAPTURE_SINK => "true",
    };
    let stream = pw::stream::Stream::new(&core, "yip-audio", props)?;

    let sender = tx.clone();
    let _listener = stream
        .add_local_listener_with_user_data(())
        .process(move |stream, ()| {
            if let Some(mut buffer) = stream.dequeue_buffer() {
                let datas = buffer.datas_mut();
                if datas.is_empty() {
                    return;
                }
                let data = &mut datas[0];
                let n_bytes = data.chunk().size() as usize;
                if let Some(bytes) = data.data() {
                    let n = (n_bytes / 4).min(bytes.len() / 4);
                    let samples: Vec<f32> = bytes[..n * 4]
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .map(|c| f32::from_le_bytes(*c))
                        .collect();
                    // send fails when the recording loop is gone; the
                    // stop signal is already on its way then
                    let _ = sender.send(samples);
                }
            }
        })
        .register()?;

    // ask for exactly what the encoder eats; the stream adapter
    // converts and resamples from whatever the graph runs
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

    // connected; unblock spawn(). errors past this point only log
    let _ = ready_tx.send(Ok(()));
    mainloop.run();
    Ok(())
}
