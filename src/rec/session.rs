//! the platform-neutral half of a recording: the countdown, the CFR
//! pacing loop, and the finalize policy. platform fronts (record.rs on
//! linux, a windows sibling later) construct the capture source, the
//! chrome, and the stop signal, then hand everything here. this file
//! is the part that must never fork per platform: the loop encodes
//! hard-won invariants (wall-clock pacing, repeat-frame catch-up,
//! convert-inside-the-pump) that took shipped bugs to learn
//!
//! [`UiControl`] lives here rather than in the chrome because the loop
//! consumes it; a platform without chrome still shares the flags

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use super::audio::AudioCapture;
use super::encoder::Encoder;
use super::source::FrameSource;

pub const PHASE_COUNTDOWN: u8 = 0;
pub const PHASE_RECORDING: u8 = 1;
pub const PHASE_DONE: u8 = 2;

/// shared state between the recording loop (writes `phase`) and the ui
/// thread (writes the request flags)
pub struct UiControl {
    pub phase: AtomicU8,
    /// countdown-phase esc or abort: cancel, no file
    pub cancel: AtomicBool,
    /// recording-phase esc or stop button: finalize and save
    pub stop: AtomicBool,
    /// recording-phase abort button: finalize, then delete the file
    pub abort: AtomicBool,
}

impl UiControl {
    pub const fn new() -> Self {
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
pub fn countdown(secs: u32, control: &UiControl, hard_stop: &AtomicBool) -> Result<()> {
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
        std::thread::sleep(Duration::from_millis(100));
        if hard_stop.load(Ordering::Acquire)
            || control.cancel.load(Ordering::Acquire)
            || control.abort.load(Ordering::Acquire)
        {
            bail!("cancelled during countdown; nothing written");
        }
    }
}

pub struct LoopStats {
    pub aborted: bool,
    pub captured: u64,
}

/// the CFR recording loop. pacing comes from the wall clock, not the
/// loop count: a consumer running slower than the frame rate (debug
/// builds, load spikes) repeats the newest frame for every missed tick
/// so the output stays realtime instead of becoming a timelapse.
/// repeats cost the encoder almost nothing
pub fn run_loop(
    source: &mut dyn FrameSource,
    enc: &mut Encoder,
    control: &UiControl,
    hard_stop: &AtomicBool,
    audio: Option<&AudioCapture>,
    fps: u32,
    max_frames: Option<i64>,
) -> (LoopStats, Result<()>) {
    let frame_dur = Duration::from_secs_f64(1.0 / f64::from(fps));
    let start = Instant::now();
    let mut has_frame = false;
    let mut ticks: u64 = 0;
    let mut captured: u64 = 0;
    let mut aborted = false;

    let result = (|| -> Result<()> {
        loop {
            if hard_stop.load(Ordering::Acquire) || control.stop.load(Ordering::Acquire) {
                return Ok(());
            }
            if control.abort.load(Ordering::Acquire) {
                // finalize even on abort so the file has a valid trailer
                // for the moment before the unlink; a failed unlink then
                // leaves a playable partial instead of a corrupt one
                aborted = true;
                return Ok(());
            }
            if let Some(max) = max_frames
                && enc.frames_pushed() >= max
            {
                return Ok(());
            }
            let deadline = start + frame_dur.mul_f64((ticks + 1) as f64);
            // pump the capture until the tick, converting every frame as
            // it lands: the capture cadence follows the compositor's
            // rate, not the encode-tick rate
            let converted = source.pump(deadline)?;
            captured += u64::from(converted);
            has_frame |= converted > 0;
            ticks += 1;
            // nothing captured yet (the compositor hasn't produced the
            // first frame): skip the tick rather than encode garbage
            if !has_frame {
                continue;
            }
            enc.push_rgba(source.rgba())?;
            let due = (start.elapsed().as_secs_f64() * f64::from(fps)).floor() as i64 + 1;
            let due = match max_frames {
                Some(max) => due.min(max),
                None => due,
            };
            while enc.frames_pushed() < due {
                enc.push_rgba(source.rgba())?;
            }
            ticks = ticks.max(enc.frames_pushed() as u64);
            // interleave whatever audio arrived during this tick
            if let Some(cap) = audio {
                while let Ok(chunk) = cap.rx.try_recv() {
                    enc.push_audio(&chunk)?;
                }
            }
        }
    })();

    (LoopStats { aborted, captured }, result)
}

/// flush the trailing audio, finalize the file, and report. the
/// finalize-even-on-error policy lives here: whatever got muxed stays
/// playable, and an abort unlinks only after the trailer is written
pub fn finalize(
    mut enc: Encoder,
    audio: Option<AudioCapture>,
    stats: &LoopStats,
    loop_result: Result<()>,
    output: &Path,
    fps: u32,
) -> Result<()> {
    if let Some(cap) = audio {
        let chunks: Vec<_> = cap.rx.try_iter().collect();
        cap.stop();
        for chunk in chunks {
            // an error here shouldn't stop finalization; the video is
            // still worth the trailer
            if let Err(e) = enc.push_audio(&chunk) {
                tracing::warn!("flushing trailing audio: {e:#}");
                break;
            }
        }
    }
    let frames = enc.frames_pushed();
    // the opened encoder is the authority on what actually ran
    let codec = enc.codec;
    let finalize = enc.finish();
    match (loop_result, finalize) {
        (Ok(()), Ok(())) if stats.aborted => {
            // stdout can't be unlinked; the trailer is written and the
            // consumer decides what to do with the bytes
            if output != Path::new(crate::cli::STDOUT_SENTINEL) {
                std::fs::remove_file(output)
                    .with_context(|| format!("deleting {} after abort", output.display()))?;
            }
            eprintln!("aborted; {} deleted", output.display());
            Ok(())
        }
        (Ok(()), Ok(())) => {
            let secs = frames as f64 / f64::from(fps);
            // captured vs encoded tells the effective capture rate: a
            // static screen legitimately captures few, and a big gap on
            // busy content means the machine can't keep up
            eprintln!(
                "wrote {} ({frames} frames / {} captured, {secs:.1}s, {codec})",
                output.display(),
                stats.captured,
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
