//! the platform-neutral half of a recording: the countdown and the CFR loop
//!
//! the platform fronts (`record.rs` on linux, `record_windows.rs` on windows)
//! build the capture source, the stop signal and the encoder params, then
//! hand them here. the invariants live here so no platform forks them:
//! wall-clock pacing, repeat-frame catch-up and the finalize policy
//!
//! the loop is two threads joined by a bounded frame pool. a capture producer
//! runs the source on the calling thread, converting each present into a
//! pooled buffer and handing it off. an encoder-pacer thread owns the ffmpeg
//! encoder, paces itself to the wall clock, and encodes the newest handed-off
//! frame each tick, repeating the last when none arrived. capture runs at the
//! source's present rate, and the producer waits on the encoder only when
//! every pooled buffer is out: the one the encoder holds and the rest queued
//!
//! [`UiControl`] lives here because both threads read it, and a platform
//! without chrome still uses its flags

use std::ffi::c_int;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, TryRecvError, channel};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use ffmpeg_the_third::{Rescale, Rounding};
use yip_capture::OutputInfo;

use super::EncoderChoice;
use super::audio::{AudioCapture, AudioChunk, CHANNELS, RATE};
use super::encoder;
use super::source::FrameSource;

pub(crate) const PHASE_COUNTDOWN: u8 = 0;
pub(crate) const PHASE_RECORDING: u8 = 1;
#[cfg_attr(
  not(target_os = "linux"),
  expect(
    dead_code,
    reason = "only the chrome tears down on it, and windows has no chrome yet"
  )
)]
pub(crate) const PHASE_DONE: u8 = 2;

/// flags shared by the recording loop and the chrome
///
/// the recording front writes `phase` and the chrome writes the request
/// flags. the loop sets `countdown_end` and `recording_start`
pub(crate) struct UiControl {
  pub phase: AtomicU8,
  /// countdown-phase esc or abort: cancel, no file
  pub cancel: AtomicBool,
  /// recording-phase esc or stop button: finalize and save
  pub stop: AtomicBool,
  /// recording-phase abort button: finalize, then delete the file
  pub abort: AtomicBool,
  /// when the countdown ends, set as it starts
  pub countdown_end: OnceLock<Instant>,
  /// the instant video frame 0 stands for, set as the encoder starts
  pub recording_start: OnceLock<Instant>,
}

impl UiControl {
  pub(crate) const fn new() -> Self {
    Self {
      phase: AtomicU8::new(PHASE_COUNTDOWN),
      cancel: AtomicBool::new(false),
      stop: AtomicBool::new(false),
      abort: AtomicBool::new(false),
      countdown_end: OnceLock::new(),
      recording_start: OnceLock::new(),
    }
  }
}

/// set by the stop signals, polled by the countdown and the recording loop
///
/// a signal during the recording finalizes and saves, like Esc. during the
/// countdown it cancels with no file written
pub(crate) static STOP: AtomicBool = AtomicBool::new(false);

/// the signals that set [`STOP`]
#[cfg(unix)]
const STOP_SIGNALS: [c_int; 2] = [signal_hook::consts::SIGINT, signal_hook::consts::SIGTERM];
/// the signals that set [`STOP`]: Ctrl-C and Ctrl-Break
///
/// the CRT's console handler raises them and then skips the default one,
/// which would end the process before the mp4 trailer is written. a console
/// close still ends the process
#[cfg(windows)]
const STOP_SIGNALS: [c_int; 2] = [signal_hook::consts::SIGINT, signal_hook::consts::SIGBREAK];

/// points [`STOP_SIGNALS`] at [`STOP`]
pub(crate) fn install_stop_handler() -> Result<()> {
  for signal in STOP_SIGNALS {
    signal_hook::flag::register(signal, &STOP)
      .with_context(|| format!("registering the stop handler for signal {signal}"))?;
  }
  Ok(())
}

/// prints the line a recording opens with, naming the output and stream
pub(crate) fn announce(output: &OutputInfo, width: u32, height: u32, fps: u32, codec: &str) {
  eprintln!(
    "recording {} ({width}x{height} @ {fps}fps, {codec}), Ctrl-C to stop",
    output.name.as_deref().unwrap_or("?"),
  );
}

/// runs the countdown, watching the signal, Esc and abort
///
/// an error means cancelled: the encoder isn't open yet and no file exists
pub(crate) fn countdown(secs: u32, control: &UiControl, hard_stop: &AtomicBool) -> Result<()> {
  let end = *control
    .countdown_end
    .get_or_init(|| Instant::now() + Duration::from_secs(u64::from(secs)));
  tracing::debug!(secs, "countdown started");
  let mut next_print = secs;
  loop {
    let now = Instant::now();
    if now >= end {
      tracing::debug!("countdown finished");
      return Ok(());
    }
    let left = (end - now).as_secs_f64().ceil() as u32;
    if left <= next_print && left > 0 {
      eprintln!("{left}...");
      next_print = left.saturating_sub(1);
    }
    thread::sleep(Duration::from_millis(100));
    if hard_stop.load(Ordering::Acquire)
      || control.cancel.load(Ordering::Acquire)
      || control.abort.load(Ordering::Acquire)
    {
      bail!("cancelled during countdown, nothing written");
    }
  }
}

/// what the encoder-pacer thread opens the encoder with, and when it stops
///
/// the thread owns the encoder, so ffmpeg's non-Send context never crosses a
/// thread boundary
pub(crate) struct RecordParams {
  pub choice: EncoderChoice,
  pub output: PathBuf,
  pub width: u32,
  pub height: u32,
  pub fps: u32,
  /// the frame limit from `--duration`
  ///
  /// `None` runs until a stop signal
  pub max_frames: Option<i64>,
}

/// pooled frame buffers cycling between producer and encoder
///
/// enough to smooth a little jitter without a large uncompressed backlog
/// (each is width*height*4 bytes, about 33 MB at 4k)
const POOL_FRAMES: usize = 4;

/// runs a recording to completion
///
/// the capture producer runs `source` on this thread. an encoder-pacer thread
/// owns the encoder and finalizes the file. an error from either side still
/// finalizes what was muxed, then returns the failure that stopped the
/// recording
pub(crate) fn run_recording(
  source: &mut dyn FrameSource,
  params: RecordParams,
  control: &UiControl,
  hard_stop: &AtomicBool,
  audio: Option<AudioCapture>,
) -> Result<()> {
  let frame_bytes = params.width as usize * params.height as usize * 4;
  let (frame_tx, frame_rx) = channel::<Vec<u8>>();
  let (pool_tx, pool_rx) = channel::<Vec<u8>>();
  let (audio_tx, audio_rx) = channel::<AudioChunk>();
  // prime the pool, then move the only remaining pool sender into the encoder
  // thread. when that thread exits its sender drops, so a producer blocked on
  // `pool_rx.recv()` wakes
  for _ in 0..POOL_FRAMES {
    pool_tx
      .send(vec![0u8; frame_bytes])
      .expect("pool_rx lives until the end of run_recording");
  }
  let captured = AtomicU64::new(0);
  let encoder_done = AtomicBool::new(false);
  let audio_wanted = audio.is_some();
  let session = tracing::info_span!(
    "session",
    width = params.width,
    height = params.height,
    fps = params.fps
  );
  let _session = session.enter();

  let (produced, finished) = thread::scope(|s| {
    let enc = s.spawn(|| {
      let _session = session.enter();
      encode_loop(
        &params,
        frame_rx,
        pool_tx,
        audio_rx,
        audio_wanted,
        control,
        hard_stop,
        &encoder_done,
      )
    });
    let produced = capture_produce(
      source,
      &frame_tx,
      &pool_rx,
      audio.as_ref(),
      &audio_tx,
      control,
      hard_stop,
      &captured,
      &encoder_done,
    );
    // producer stopped. dropping the frame sender wakes a blocked encoder
    // recv. the audio backend stops before its queue is forwarded, so the
    // encoder's final drain gets the audio up to the stop
    drop(frame_tx);
    if let Some(mut cap) = audio {
      cap.stop();
      for chunk in cap.rx.try_iter() {
        // fails only once the encoder thread is gone, its result says why
        let _ = audio_tx.send(chunk);
      }
    }
    drop(audio_tx);
    (produced, enc.join())
  });
  // a panic on the encoder thread is a bug, raised here as it is under the
  // release profile's panic = "abort"
  let finished = finished.unwrap_or_else(|payload| std::panic::resume_unwind(payload))?;
  report(
    &params,
    finished,
    produced,
    captured.load(Ordering::Relaxed),
  )
}

/// whether a stop was requested, and how
///
/// `Some(true)` aborts (finalize, then delete), `Some(false)` stops and keeps
/// the file. the flags are only ever set, so a later read never loses an
/// earlier request
fn requested_end(control: &UiControl, hard_stop: &AtomicBool) -> Option<bool> {
  if hard_stop.load(Ordering::Acquire) || control.stop.load(Ordering::Acquire) {
    Some(false)
  } else if control.abort.load(Ordering::Acquire) {
    Some(true)
  } else {
    None
  }
}

/// converts each present into a pooled buffer for the encoder
///
/// runs unpaced (the source's `next_frame` blocks for the next present) so
/// the per-frame convert and copy stay off the encoder's pacing path. exits on
/// a stop flag or once the encoder is done, and errors when the source or
/// desktop audio capture fails
#[allow(clippy::too_many_arguments)]
fn capture_produce(
  source: &mut dyn FrameSource,
  frame_tx: &Sender<Vec<u8>>,
  pool_rx: &Receiver<Vec<u8>>,
  audio: Option<&AudioCapture>,
  audio_tx: &Sender<AudioChunk>,
  control: &UiControl,
  hard_stop: &AtomicBool,
  captured: &AtomicU64,
  encoder_done: &AtomicBool,
) -> Result<()> {
  loop {
    // encoder_done is how a --duration limit or an encoder error stops the
    // producer on a static screen, where next_frame keeps timing out and
    // the pool and frame channel below are never touched
    if requested_end(control, hard_stop).is_some() || encoder_done.load(Ordering::Acquire) {
      tracing::debug!("capture producer stopped");
      return Ok(());
    }
    if let Some(cap) = audio {
      loop {
        match cap.rx.try_recv() {
          Ok(chunk) => {
            tracing::trace!(samples = chunk.samples.len(), "audio chunk forwarded");
            // fails only once the encoder thread is gone, its result says why
            _ = audio_tx.send(chunk);
          }
          Err(TryRecvError::Empty) => break,
          Err(TryRecvError::Disconnected) => bail!("desktop audio capture stopped mid-recording"),
        }
      }
    }
    // wait up to 100 ms for the next present, so a stop is noticed promptly
    // on a static screen
    let deadline = Instant::now() + Duration::from_millis(100);
    if !source.next_frame(deadline).context("capture stopped")? {
      continue;
    }
    // a free buffer to hand off. recv errors once the encoder exits and
    // drops the pool sender, which wakes a producer blocked here
    let Ok(mut buf) = pool_rx.recv() else {
      tracing::debug!("capture producer stopped, encoder gone");
      return Ok(());
    };
    let rgba = source.rgba();
    buf.clear();
    buf.extend_from_slice(rgba);
    if frame_tx.send(buf).is_err() {
      tracing::debug!("capture producer stopped, encoder gone");
      return Ok(());
    }
    // Relaxed: only read once, at finalize, after the threads join
    let index = captured.fetch_add(1, Ordering::Relaxed);
    tracing::trace!(index, "frame captured");
  }
}

/// owns the encoder and CFR-paces it to the wall clock
///
/// each tick encodes the newest handed-off frame, repeating the last when none
/// arrived. when encode falls behind, the wall-clock `due` count repeats
/// frames for the missed ticks, so the output stays realtime. finalizes the
/// file before returning, and errors only when the encoder fails to open
#[allow(clippy::too_many_arguments)]
fn encode_loop(
  params: &RecordParams,
  frame_rx: Receiver<Vec<u8>>,
  pool_tx: Sender<Vec<u8>>,
  audio_rx: Receiver<AudioChunk>,
  audio_wanted: bool,
  control: &UiControl,
  hard_stop: &AtomicBool,
  encoder_done: &AtomicBool,
) -> Result<Finished> {
  let opened = encoder::open(
    params.choice,
    &params.output,
    params.width,
    params.height,
    params.fps,
    audio_wanted,
  );
  let mut enc = match opened {
    Ok(enc) => enc,
    Err(e) => {
      encoder_done.store(true, Ordering::Release);
      return Err(e);
    }
  };

  tracing::info!(
    codec = enc.codec,
    max_frames = params.max_frames,
    "encoder started"
  );

  let frame_dur = Duration::from_secs_f64(1.0 / f64::from(params.fps));
  // the instant video frame 0 stands for, and the origin audio lines up to
  let start = *control.recording_start.get_or_init(Instant::now);
  let mut audio_align = AudioAlign::new(start);
  let mut current: Option<Vec<u8>> = None;
  // whether `current` arrived since the last encode, so the next one is new
  let mut fresh = false;
  // encodes of a frame already encoded: a static source or a slow capture
  let mut repeated: u64 = 0;
  // encodes beyond one per tick, made up for ticks the encoder missed
  let mut caught_up: u64 = 0;
  // the lag warning prints once per recording
  let mut warned_behind = false;

  // Ok(aborted) on every requested or natural end. an abort finalizes too,
  // so the file has a valid trailer for the moment before the unlink, and a
  // failed unlink leaves a playable partial instead of a corrupt one
  let loop_result = (|| -> Result<bool> {
    loop {
      if let Some(aborted) = requested_end(control, hard_stop) {
        tracing::debug!(aborted, "stop requested");
        return Ok(aborted);
      }
      if let Some(max) = params.max_frames
        && enc.frames_pushed() >= max
      {
        tracing::debug!(max, "frame limit reached");
        return Ok(false);
      }
      // nothing to encode or pace against before the first frame, so block
      // for it, waking each tick to poll the flags above. the producer
      // dropping its sender ends the recording, its result says why
      if current.is_none() {
        match frame_rx.recv_timeout(frame_dur) {
          Ok(buf) => {
            tracing::debug!("first frame received");
            current = Some(buf);
            fresh = true;
          }
          Err(RecvTimeoutError::Timeout) => continue,
          Err(RecvTimeoutError::Disconnected) => {
            tracing::debug!("capture producer ended before the first frame");
            return Ok(requested_end(control, hard_stop).unwrap_or(false));
          }
        }
      }
      // take the newest handed-off frame, recycling the previous one and
      // any older ones still queued
      loop {
        match frame_rx.try_recv() {
          Ok(buf) => {
            if let Some(old) = current.replace(buf) {
              if fresh {
                tracing::trace!("newer frame replaced an unencoded one");
              }
              pool_tx
                .send(old)
                .expect("pool_rx lives until the end of run_recording");
            }
            fresh = true;
          }
          Err(TryRecvError::Empty) => break,
          Err(TryRecvError::Disconnected) => {
            tracing::debug!("capture producer ended");
            return Ok(requested_end(control, hard_stop).unwrap_or(false));
          }
        }
      }
      // interleave whatever audio arrived this tick
      while let Ok(chunk) = audio_rx.try_recv() {
        audio_align.push(&mut enc, &chunk)?;
      }
      // encode up to the frame count the wall clock says should exist by
      // now, repeating `current` for missed ticks. repeats compress to
      // near-zero bitrate
      if let Some(buf) = current.as_deref() {
        let due = (start.elapsed().as_secs_f64() * f64::from(params.fps)).floor() as i64 + 1;
        let due = params.max_frames.map_or(due, |max| due.min(max));
        let behind = due - enc.frames_pushed();
        if behind > 1 {
          tracing::trace!(behind, "encoder catching up on missed ticks");
          caught_up += (behind - 1) as u64;
        }
        if behind > i64::from(params.fps) && !warned_behind {
          warned_behind = true;
          tracing::warn!("the encoder is over a second behind, the recording will repeat frames");
        }
        // a stop ends the catch-up too. the ticks still owed can run to
        // thousands after a stall, each one an encode
        while enc.frames_pushed() < due && requested_end(control, hard_stop).is_none() {
          tracing::trace!(
            index = enc.frames_pushed(),
            repeat = !fresh,
            "frame encoded"
          );
          if fresh {
            fresh = false;
            enc.push_rgba(buf)?;
          } else {
            repeated += 1;
            enc.push_repeat()?;
          }
        }
      }
      // sleep to the next frame boundary. when behind, loop straight back to
      // catch up
      let next = start + frame_dur.mul_f64(enc.frames_pushed() as f64);
      let now = Instant::now();
      if next > now {
        thread::sleep((next - now).min(frame_dur));
      }
    }
  })();
  encoder_done.store(true, Ordering::Release);

  // the producer blocks on the pool when it runs ahead, so the pool goes
  // before waiting on it below
  drop(pool_tx);
  // every chunk the producer forwards, up to the stop. ends when it drops
  // its sender
  for chunk in audio_rx {
    if let Err(e) = audio_align.push(&mut enc, &chunk) {
      tracing::warn!("flushing trailing audio: {e:#}");
      break;
    }
  }

  let frames = enc.frames_pushed();
  let codec = enc.codec;
  tracing::info!(
    frames,
    repeated,
    caught_up,
    secs = frames as f64 / f64::from(params.fps),
    "encoder stopped"
  );
  let (stopped, aborted) = match loop_result {
    Ok(aborted) => (Ok(()), aborted),
    Err(e) => (Err(e), false),
  };
  Ok(Finished {
    stopped,
    finalized: tracing::debug_span!("finalize").in_scope(|| enc.finish()),
    aborted,
    frames,
    codec,
  })
}

/// how the encoder-pacer ended, for [`report`]
struct Finished {
  /// the encode error that stopped the loop, if one did
  stopped: Result<()>,
  /// writing the trailer
  finalized: Result<()>,
  aborted: bool,
  frames: i64,
  codec: &'static str,
}

/// prints the outcome and merges the producer's and encoder's failures
///
/// deletes the file after an abort
fn report(
  params: &RecordParams,
  finished: Finished,
  produced: Result<()>,
  captured: u64,
) -> Result<()> {
  let Finished {
    stopped,
    finalized,
    aborted,
    frames,
    codec,
  } = finished;
  // each side ends the other, so both failing is rare. the encoder's error
  // leads since its finalize policy is what the message describes
  let stopped = match (stopped, produced) {
    (stopped, Ok(())) => stopped,
    (Ok(()), Err(e)) => Err(e),
    (Err(enc), Err(cap)) => Err(enc.context(format!("capture also failed: {cap:#}"))),
  };
  let output = &params.output;
  match (stopped, finalized) {
    (Ok(()), finalized) if aborted => {
      // stdout can't be unlinked. the consumer decides what to do with the
      // bytes
      if output.as_os_str() == yip_render::output::STDOUT_SENTINEL {
        finalized?;
        eprintln!("aborted, stdout stream finalized");
      } else {
        // deleted whether or not the trailer went in, an abort keeps nothing
        std::fs::remove_file(output)
          .with_context(|| format!("deleting {} after abort", output.display()))?;
        eprintln!("aborted, {} deleted", output.display());
      }
      Ok(())
    }
    (Ok(()), Ok(())) => {
      let secs = frames as f64 / f64::from(params.fps);
      // captured vs encoded tells the effective capture rate: a static
      // screen legitimately captures few, and a big gap on busy content
      // means the machine can't keep up
      eprintln!(
        "wrote {} ({frames} frames / {captured} captured, {secs:.1}s, {codec})",
        output.display(),
      );
      Ok(())
    }
    (Err(e), Ok(())) => Err(e.context("recording stopped early, partial file finalized")),
    (Ok(()), Err(e)) => Err(e),
    (Err(loop_err), Err(fin_err)) => {
      Err(loop_err.context(format!("also failed to finalize: {fin_err:#}")))
    }
  }
}

/// lines the audio track up with the video clock
///
/// the first samples land against the epoch: samples captured before it are
/// dropped and a late start is padded with silence. from then on the encoder
/// counts samples, so audio and video share an origin however fast chunks
/// arrive
struct AudioAlign {
  epoch: Instant,
  aligned: bool,
}

impl AudioAlign {
  const fn new(epoch: Instant) -> Self {
    Self {
      epoch,
      aligned: false,
    }
  }

  fn push(&mut self, enc: &mut encoder::Encoder, chunk: &AudioChunk) -> Result<()> {
    if self.aligned {
      return enc.push_audio(&chunk.samples);
    }
    let channels = CHANNELS as usize;
    let frames = chunk.samples.len() / channels;
    match audio_lead(self.epoch, chunk.received, frames, RATE) {
      // the whole chunk predates the epoch. the next one may straddle it
      Lead::Drop(n) if n >= frames => {
        tracing::trace!(frames, "audio chunk predates video, dropped");
        Ok(())
      }
      Lead::Drop(n) => {
        tracing::debug!(dropped = n, "audio aligned to video");
        self.aligned = true;
        enc.push_audio(&chunk.samples[n * channels..])
      }
      Lead::Pad(n) => {
        tracing::debug!(padded = n, "audio aligned to video");
        self.aligned = true;
        enc.push_audio(&vec![0.0; n * channels])?;
        enc.push_audio(&chunk.samples)
      }
    }
  }
}

/// how a chunk's start sits against the epoch, in frames
#[derive(Debug, PartialEq, Eq)]
enum Lead {
  /// the chunk starts this many frames before the epoch
  Drop(usize),
  /// the chunk starts this many frames after the epoch
  Pad(usize),
}

/// places a chunk's first frame against `epoch`, to the nearest frame
///
/// the chunk of `frames` frames was received at `received`, so its first
/// frame was captured `frames / rate` earlier
fn audio_lead(epoch: Instant, received: Instant, frames: usize, rate: u32) -> Lead {
  let nanos = |d: Duration| i64::try_from(d.as_nanos()).expect("a recording spans < 292 years");
  let received_ns = if received >= epoch {
    nanos(received - epoch)
  } else {
    -nanos(epoch - received)
  };
  let rate = i32::try_from(rate).expect("a sample rate fits in i32");
  let received_frame =
    received_ns.rescale_with((1, 1_000_000_000), (1, rate), Rounding::NearInfinity);
  let lead = received_frame - i64::try_from(frames).expect("a chunk fits in i64 frames");
  let n = usize::try_from(lead.unsigned_abs()).expect("a frame count fits in usize");
  if lead >= 0 {
    Lead::Pad(n)
  } else {
    Lead::Drop(n)
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  use std::sync::mpsc::RecvTimeoutError;

  use anyhow::anyhow;

  const W: u32 = 320;
  const H: u32 = 240;

  /// what a [`FakeSource`] does once its frames run out
  enum After {
    /// times out every call, like a static screen
    Idle,
    /// an error, like a closed window or an unplugged output
    Fail,
  }

  struct FakeSource {
    frames: usize,
    after: After,
    rgba: Vec<u8>,
  }

  impl FakeSource {
    fn new(frames: usize, after: After) -> Self {
      Self {
        frames,
        after,
        rgba: vec![128; (W * H * 4) as usize],
      }
    }
  }

  impl FrameSource for FakeSource {
    fn next_frame(&mut self, deadline: Instant) -> Result<bool> {
      if self.frames > 0 {
        self.frames -= 1;
        return Ok(true);
      }
      match self.after {
        After::Idle => {
          thread::sleep(deadline.saturating_duration_since(Instant::now()));
          Ok(false)
        }
        After::Fail => bail!("source went away"),
      }
    }

    fn rgba(&self) -> &[u8] {
      &self.rgba
    }
  }

  /// runs a software-encoded recording of `source` with no stop flag
  ///
  /// only the loop itself can end it. a hang fails the test instead of
  /// wedging the suite
  fn record_unattended(
    name: &str,
    mut source: FakeSource,
    max_frames: Option<i64>,
    audio: Option<Receiver<AudioChunk>>,
  ) -> (Result<()>, Vec<u8>) {
    let output = temp_mp4(name);
    let params = RecordParams {
      choice: EncoderChoice::Software,
      output: output.clone(),
      width: W,
      height: H,
      fps: 30,
      max_frames,
    };
    let (done_tx, done_rx) = channel();
    thread::spawn(move || {
      let control = UiControl::new();
      let hard_stop = AtomicBool::new(false);
      let audio = audio.map(AudioCapture::from_channel);
      let result = run_recording(&mut source, params, &control, &hard_stop, audio);
      // the receiver is gone only when the test already timed out
      let _ = done_tx.send(result);
    });
    let result = match done_rx.recv_timeout(Duration::from_secs(10)) {
      Ok(result) => result,
      Err(RecvTimeoutError::Timeout) => panic!("the recording never finished"),
      Err(RecvTimeoutError::Disconnected) => panic!("the recording thread panicked"),
    };
    let bytes = std::fs::read(&output).expect("read output");
    std::fs::remove_file(&output).expect("remove output");
    (result, bytes)
  }

  /// a temp path no other test run shares
  fn temp_mp4(name: &str) -> PathBuf {
    std::env::temp_dir().join(format!("yip-rec-session-{name}-{}.mp4", std::process::id()))
  }

  #[test]
  fn an_abort_deletes_the_file_even_when_finalize_failed() {
    let output = temp_mp4("abort");
    std::fs::write(&output, b"partial").expect("write output");
    let params = RecordParams {
      choice: EncoderChoice::Software,
      output: output.clone(),
      width: W,
      height: H,
      fps: 30,
      max_frames: None,
    };
    let finished = Finished {
      stopped: Ok(()),
      finalized: Err(anyhow!("no trailer")),
      aborted: true,
      frames: 1,
      codec: "libx265",
    };
    report(&params, finished, Ok(()), 1).expect("an abort that deleted its file succeeds");
    assert!(!output.exists(), "the aborted file is still there");
  }

  /// whether a file mp4 holds the moov box
  ///
  /// a seekable output gets one only when the trailer is written
  fn has_trailer(bytes: &[u8]) -> bool {
    bytes.windows(4).any(|w| w == b"moov")
  }

  #[test]
  fn capture_failure_ends_the_recording_with_its_error() {
    // before the first frame and mid-recording take different paths
    for (name, frames) in [("fail-early", 0), ("fail-late", 2)] {
      let (result, bytes) =
        record_unattended(name, FakeSource::new(frames, After::Fail), None, None);
      let err = result.expect_err("a failed capture is an error");
      assert!(format!("{err:#}").contains("source went away"), "{err:#}");
      assert!(has_trailer(&bytes), "no trailer written");
    }
  }

  #[test]
  fn audio_failure_ends_the_recording_with_an_error() {
    let (audio_tx, audio_rx) = channel();
    drop(audio_tx);
    let (result, bytes) = record_unattended(
      "audio-fail",
      FakeSource::new(1, After::Idle),
      None,
      Some(audio_rx),
    );
    let err = result.expect_err("a failed audio capture is an error");
    assert!(format!("{err:#}").contains("audio"), "{err:#}");
    assert!(has_trailer(&bytes), "no trailer written");
  }

  #[test]
  fn duration_limit_ends_a_recording_of_a_static_screen() {
    let (result, bytes) =
      record_unattended("static", FakeSource::new(1, After::Idle), Some(3), None);
    result.expect("recording");
    assert!(has_trailer(&bytes), "no trailer written");
  }

  const NANOS_PER_FRAME: f64 = 1e9 / RATE as f64;

  /// a fixed epoch, and the instant `nanos` from it on either side
  ///
  /// built forward from an origin 10 s back so nothing subtracts from an
  /// Instant
  struct Clock(Instant);

  impl Clock {
    fn new() -> Self {
      Self(Instant::now())
    }

    fn epoch(&self) -> Instant {
      self.at_nanos(0)
    }

    fn at_nanos(&self, nanos: i64) -> Instant {
      self.0 + Duration::from_nanos(u64::try_from(10_000_000_000 + nanos).unwrap())
    }

    /// `frames` audio frames from the epoch, truncated to the nanosecond
    fn at(&self, frames: i64) -> Instant {
      self.at_nanos(frames * 1_000_000_000 / i64::from(RATE))
    }
  }

  #[test]
  fn chunk_starting_on_the_epoch_needs_nothing() {
    let c = Clock::new();
    assert_eq!(audio_lead(c.epoch(), c.at(1024), 1024, RATE), Lead::Pad(0));
  }

  #[test]
  fn chunk_straddling_the_epoch_drops_its_early_frames() {
    let c = Clock::new();
    // received 300 frames after the epoch, so it began 724 before
    assert_eq!(
      audio_lead(c.epoch(), c.at(300), 1024, RATE),
      Lead::Drop(724)
    );
  }

  #[test]
  fn chunk_wholly_before_the_epoch_drops_at_least_all_of_it() {
    let c = Clock::new();
    assert_eq!(
      audio_lead(c.epoch(), c.epoch(), 1024, RATE),
      Lead::Drop(1024)
    );
    assert_eq!(
      // received a second before the epoch
      audio_lead(c.epoch(), c.at(-i64::from(RATE)), 1024, RATE),
      Lead::Drop(RATE as usize + 1024)
    );
  }

  #[test]
  fn late_chunk_is_padded_by_the_gap() {
    let c = Clock::new();
    // began 4800 frames (100 ms) after the epoch
    assert_eq!(
      audio_lead(c.epoch(), c.at(4800 + 512), 512, RATE),
      Lead::Pad(4800)
    );
  }

  #[test]
  fn sub_frame_offsets_round_to_the_nearest_frame() {
    let c = Clock::new();
    let third = (NANOS_PER_FRAME / 3.0) as i64;
    // a chunk of 0 frames is a bare instant
    assert_eq!(
      audio_lead(c.epoch(), c.at_nanos(third), 0, RATE),
      Lead::Pad(0)
    );
    assert_eq!(
      audio_lead(c.epoch(), c.at_nanos(2 * third), 0, RATE),
      Lead::Pad(1)
    );
    assert_eq!(
      audio_lead(c.epoch(), c.at_nanos(-third), 0, RATE),
      Lead::Pad(0)
    );
    assert_eq!(
      audio_lead(c.epoch(), c.at_nanos(-2 * third), 0, RATE),
      Lead::Drop(1)
    );
  }
}
