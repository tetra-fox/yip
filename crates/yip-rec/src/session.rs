//! the platform-neutral half of a recording: the countdown, and the
//! producer/consumer loop that keeps capture at the display's refresh rate.
//! platform fronts (record.rs on linux, record_windows.rs on windows)
//! construct the capture source, the stop signal, and the encoder params,
//! then hand everything here. this file is the part that must never fork per
//! platform: it encodes the hard-won invariants (wall-clock pacing,
//! repeat-frame catch-up, finalize policy).
//!
//! the loop is two threads joined by a bounded frame pool. a capture producer
//! runs the source on this thread, converting each present into a pooled
//! buffer and handing it off; an encoder-pacer thread owns the ffmpeg encoder,
//! paces itself to the wall clock, and encodes the newest handed-off frame
//! each tick (repeating the last when none arrived). decoupling encode from
//! capture is what lets capture hit the refresh rate: neither waits on the
//! other, so a tick is capture-wait *or* encode, not their sum.
//!
//! [`UiControl`] lives here rather than in the chrome because both threads
//! consume it; a platform without chrome still shares the flags

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};

use super::EncoderChoice;
use super::audio::{AudioCapture, AudioChunk, CHANNELS, RATE};
use super::encoder;
use super::source::FrameSource;

pub(crate) const PHASE_COUNTDOWN: u8 = 0;
pub(crate) const PHASE_RECORDING: u8 = 1;
pub(crate) const PHASE_DONE: u8 = 2;

/// shared state between the recording loop (writes `phase`) and the ui
/// thread (writes the request flags)
pub(crate) struct UiControl {
  pub phase: AtomicU8,
  /// countdown-phase esc or abort: cancel, no file
  pub cancel: AtomicBool,
  /// recording-phase esc or stop button: finalize and save
  pub stop: AtomicBool,
  /// recording-phase abort button: finalize, then delete the file
  pub abort: AtomicBool,
}

impl UiControl {
  pub(crate) const fn new() -> Self {
    Self {
      phase: AtomicU8::new(PHASE_COUNTDOWN),
      cancel: AtomicBool::new(false),
      stop: AtomicBool::new(false),
      abort: AtomicBool::new(false),
    }
  }
}

/// tick the countdown, watching every way out (signal, esc, abort).
/// errors mean cancelled: the encoder isn't open yet, no file exists
pub(crate) fn countdown(secs: u32, control: &UiControl, hard_stop: &AtomicBool) -> Result<()> {
  let end = Instant::now() + Duration::from_secs(u64::from(secs));
  let mut next_print = secs;
  loop {
    let now = Instant::now();
    if now >= end {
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
      bail!("cancelled during countdown; nothing written");
    }
  }
}

/// how the encoder-pacer thread opens the encoder (which it owns, so ffmpeg's
/// non-Send context never crosses a thread boundary) and when to stop
pub(crate) struct RecordParams {
  pub choice: EncoderChoice,
  pub output: PathBuf,
  pub width: u32,
  pub height: u32,
  pub fps: u32,
  /// stop after this many encoded frames (a `--duration` limit), or run
  /// until a stop signal
  pub max_frames: Option<i64>,
}

/// how many pooled frame buffers cycle between the producer and the encoder.
/// enough to smooth a little jitter without a large uncompressed backlog (each
/// is width*height*4, ~33 MB at 4k)
const POOL_FRAMES: usize = 4;

/// run a recording to completion. the capture producer runs `source` on this
/// thread; an encoder-pacer thread owns the encoder and finalizes the file.
/// returns the encoder thread's result (the file is written, or the failure
/// that stopped it)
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
  // thread. when that thread exits (stop or max_frames) its sender drops, so
  // the producer's `pool_rx.recv()` errors and the producer stops too
  for _ in 0..POOL_FRAMES {
    let _ = pool_tx.send(vec![0u8; frame_bytes]);
  }
  let captured = AtomicU64::new(0);
  let encoder_done = AtomicBool::new(false);
  let audio_wanted = audio.is_some();

  thread::scope(|s| -> Result<()> {
    let enc = s.spawn(|| {
      encode_loop(
        &params,
        frame_rx,
        pool_tx,
        audio_rx,
        audio_wanted,
        control,
        hard_stop,
        &captured,
        &encoder_done,
      )
    });
    capture_produce(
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
    // producer stopped; drop the frame sender so a blocked encoder recv
    // wakes. the audio backend stops before its queue is forwarded, so
    // the encoder's final drain gets the audio up to the stop
    drop(frame_tx);
    if let Some(mut cap) = audio {
      cap.stop();
      for chunk in cap.rx.try_iter() {
        // fails only once the encoder thread is gone, its result says why
        let _ = audio_tx.send(chunk);
      }
    }
    drop(audio_tx);
    enc.join().map_err(|_| anyhow!("encoder thread panicked"))?
  })
}

/// the capture producer: convert each present into a pooled buffer and hand it
/// to the encoder. runs unpaced (the source's `next_frame` blocks for the next
/// present) so the per-frame convert + copy never lands on the encoder's
/// pacing path. exits on a stop flag or once the encoder is done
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
) {
  loop {
    // encoder_done is how a --duration limit or an encoder error stops the
    // producer on a static screen, where next_frame keeps timing out and
    // the pool and frame channel below are never touched
    if hard_stop.load(Ordering::Acquire)
      || control.stop.load(Ordering::Acquire)
      || control.abort.load(Ordering::Acquire)
      || encoder_done.load(Ordering::Acquire)
    {
      return;
    }
    // forward whatever audio arrived; the encoder muxes it
    if let Some(cap) = audio {
      while let Ok(chunk) = cap.rx.try_recv() {
        let _ = audio_tx.send(chunk);
      }
    }
    // wait up to 100 ms for the next present, so a stop is noticed promptly
    // on a static screen
    let deadline = Instant::now() + Duration::from_millis(100);
    match source.next_frame(deadline) {
      Ok(true) => {}
      Ok(false) => continue,
      Err(e) => {
        tracing::error!("capture stopped: {e:#}");
        return;
      }
    }
    // a free buffer to hand off. recv errors once the encoder exits and
    // drops the pool sender, which wakes a producer blocked here
    let Ok(mut buf) = pool_rx.recv() else {
      return;
    };
    let rgba = source.rgba();
    buf.clear();
    buf.extend_from_slice(rgba);
    if frame_tx.send(buf).is_err() {
      return;
    }
    // Relaxed: only read once, at finalize, after the threads join
    captured.fetch_add(1, Ordering::Relaxed);
  }
}

/// the encoder-pacer: own the encoder, CFR-pace to the wall clock, and encode
/// the newest handed-off frame each tick (repeating the last when none
/// arrived). the wall-clock `due` count keeps the output realtime instead of a
/// timelapse when encode falls behind. finalizes the file before returning
#[allow(clippy::too_many_arguments)]
fn encode_loop(
  params: &RecordParams,
  frame_rx: Receiver<Vec<u8>>,
  pool_tx: Sender<Vec<u8>>,
  audio_rx: Receiver<AudioChunk>,
  audio_wanted: bool,
  control: &UiControl,
  hard_stop: &AtomicBool,
  captured: &AtomicU64,
  encoder_done: &AtomicBool,
) -> Result<()> {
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

  let frame_dur = Duration::from_secs_f64(1.0 / f64::from(params.fps));
  // the instant video frame 0 stands for, and the origin audio lines up to
  let start = Instant::now();
  let mut audio_align = AudioAlign::new(start);
  let mut current: Option<Vec<u8>> = None;
  let mut aborted = false;

  let loop_result = (|| -> Result<()> {
    loop {
      if hard_stop.load(Ordering::Acquire) || control.stop.load(Ordering::Acquire) {
        return Ok(());
      }
      if control.abort.load(Ordering::Acquire) {
        // finalize even on abort so the file has a valid trailer for the
        // moment before the unlink; a failed unlink then leaves a
        // playable partial instead of a corrupt one
        aborted = true;
        return Ok(());
      }
      if let Some(max) = params.max_frames
        && enc.frames_pushed() >= max
      {
        return Ok(());
      }
      // take the newest handed-off frame, recycling the previous one and
      // any older ones still queued
      while let Ok(buf) = frame_rx.try_recv() {
        if let Some(old) = current.replace(buf) {
          let _ = pool_tx.send(old);
        }
      }
      // interleave whatever audio arrived this tick
      while let Ok(chunk) = audio_rx.try_recv() {
        audio_align.push(&mut enc, &chunk)?;
      }
      // encode up to the frame count the wall clock says should exist by
      // now, repeating `current` for missed ticks. repeats compress to
      // near-zero bitrate. nothing to encode until the first frame lands
      if let Some(buf) = current.as_deref() {
        let due = (start.elapsed().as_secs_f64() * f64::from(params.fps)).floor() as i64 + 1;
        let due = params.max_frames.map_or(due, |max| due.min(max));
        while enc.frames_pushed() < due {
          enc.push_rgba(buf)?;
        }
      }
      // sleep to the next frame boundary; if we're behind, loop straight
      // back to catch up
      let next = start + frame_dur.mul_f64(enc.frames_pushed().max(1) as f64);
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
  let finalize = enc.finish();
  let output = &params.output;
  match (loop_result, finalize) {
    (Ok(()), Ok(())) if aborted => {
      // stdout can't be unlinked; the trailer is written and the consumer
      // decides what to do with the bytes
      if output.as_os_str() != yip_render::output::STDOUT_SENTINEL {
        std::fs::remove_file(output)
          .with_context(|| format!("deleting {} after abort", output.display()))?;
      }
      eprintln!("aborted; {} deleted", output.display());
      Ok(())
    }
    (Ok(()), Ok(())) => {
      let secs = frames as f64 / f64::from(params.fps);
      // captured vs encoded tells the effective capture rate: a static
      // screen legitimately captures few, and a big gap on busy content
      // means the machine can't keep up
      eprintln!(
        "wrote {} ({frames} frames / {} captured, {secs:.1}s, {codec})",
        output.display(),
        captured.load(Ordering::Relaxed),
      );
      Ok(())
    }
    (Err(e), Ok(())) => Err(e.context("recording stopped early; partial file finalized")),
    (Ok(()), Err(e)) => Err(e),
    (Err(loop_err), Err(fin_err)) => {
      Err(loop_err.context(format!("also failed to finalize: {fin_err:#}")))
    }
  }
}

/// lines the audio track up with the video clock: the first samples land
/// against the epoch, captured-before-it dropped and a late start padded
/// with silence. from then on the encoder counts samples, so audio and
/// video share an origin without depending on how fast chunks get here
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
      // the whole chunk predates the epoch; the next one may straddle it
      Lead::Drop(n) if n >= frames => Ok(()),
      Lead::Drop(n) => {
        self.aligned = true;
        enc.push_audio(&chunk.samples[n * channels..])
      }
      Lead::Pad(n) => {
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

/// where the first frame of a chunk of `frames` frames, received at
/// `received`, falls against `epoch`, rounded to the nearest frame. the
/// chunk's first frame was captured `frames / rate` before it was received
fn audio_lead(epoch: Instant, received: Instant, frames: usize, rate: u32) -> Lead {
  const NANOS: i128 = 1_000_000_000;
  let received_ns = if received >= epoch {
    (received - epoch).as_nanos().cast_signed()
  } else {
    -(epoch - received).as_nanos().cast_signed()
  };
  // nanos * rate stays far inside i128 for any recording length
  let rate = i128::from(rate);
  let start_scaled = received_ns * rate - frames as i128 * NANOS;
  let half = NANOS / 2;
  let lead = if start_scaled >= 0 {
    (start_scaled + half) / NANOS
  } else {
    -((-start_scaled + half) / NANOS)
  };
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

  const W: u32 = 320;
  const H: u32 = 240;

  /// what a [`FakeSource`] does once its frames run out
  enum After {
    /// time out every call, like a static screen
    Idle,
    /// fail, like a closed window or an unplugged output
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

  /// run a software-encoded recording of `source` with no stop flag ever
  /// set, so only the loop itself can end it. a hang fails the test
  /// instead of wedging the suite
  fn record_unattended(
    name: &str,
    mut source: FakeSource,
    max_frames: Option<i64>,
  ) -> (Result<()>, Vec<u8>) {
    let output = std::env::temp_dir().join(format!("yip-rec-session-{name}.mp4"));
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
      let result = run_recording(&mut source, params, &control, &hard_stop, None);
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

  /// whether `bytes` holds a top-level mp4 box named `name`
  fn has_box(bytes: &[u8], name: &[u8; 4]) -> bool {
    bytes.windows(4).any(|w| w == name)
  }

  #[test]
  fn duration_limit_ends_a_recording_of_a_static_screen() {
    let (result, bytes) = record_unattended("static", FakeSource::new(1, After::Idle), Some(3));
    result.expect("recording");
    assert!(has_box(&bytes, b"moov"), "no trailer written");
  }

  const NANOS_PER_FRAME: f64 = 1e9 / RATE as f64;

  /// a fixed epoch, and the instant `nanos` from it (either side), built
  /// forward from an origin 10 s back so nothing subtracts from an Instant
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
