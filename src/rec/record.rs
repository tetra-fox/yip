//! the recording loop: continuous dmabuf stream, per-tick gpu
//! conversion, cfr encoder. linux-only because the stream is; a
//! windows port swaps this file's capture half behind the same
//! [`record`] call.
//!
//! pacing: the encoder ticks at 1/fps from a fixed start instant.
//! between ticks the loop pumps the capture stream, remembering the
//! newest completed buffer; at the tick it converts that buffer if a
//! new frame arrived and re-encodes the previous conversion if not.
//! repeated frames cost the encoder almost nothing, and the output
//! stays strictly cfr no matter how idle or busy the screen is

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use crate::capture::wayland::WaylandCapturer;
use crate::capture::{Capturer, OutputInfo};
use crate::gpu;

use super::frames::FrameConverter;
use super::{RecCli, RecTarget, encoder};

/// set from the signal handler; a plain atomic store is
/// async-signal-safe. ctrl-c during recording finalizes and saves,
/// matching the eventual Esc semantics; during the countdown it
/// cancels with no file written
static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn stop_handler(_: libc::c_int) {
    STOP.store(true, Ordering::Release);
}

fn install_stop_handler() {
    // SAFETY: signal(2) with a handler that only does an atomic store
    let handler = stop_handler as *const () as libc::sighandler_t;
    unsafe {
        libc::signal(libc::SIGINT, handler);
        libc::signal(libc::SIGTERM, handler);
    }
}

/// which monitor to record. picker and region targets land in the next
/// milestone; they need the recording picker UI
fn resolve_output(target: &RecTarget, outputs: &[OutputInfo]) -> Result<OutputInfo> {
    match target {
        RecTarget::Display(sel) => {
            let idx = sel.resolve(outputs)?;
            Ok(outputs[idx].clone())
        }
        RecTarget::CursorMonitor => {
            let (x, y) = crate::picker::toplevels::cursor_pos()?;
            outputs
                .iter()
                .find(|o| {
                    x >= f64::from(o.logical_x)
                        && x < f64::from(o.logical_x + o.logical_width)
                        && y >= f64::from(o.logical_y)
                        && y < f64::from(o.logical_y + o.logical_height)
                })
                .cloned()
                .with_context(|| format!("no monitor contains the cursor at {x},{y}"))
        }
        RecTarget::Picker | RecTarget::Region(_) => {
            bail!("the recording picker and region mode land next; use -d or --fullscreen for now")
        }
    }
}

pub fn record(rec: &RecCli) -> Result<()> {
    let target = rec.target();
    // fail fast on encoder availability before any capture setup or
    // countdown. the real open happens after the countdown, so a
    // cancelled countdown leaves no file behind
    let codec = encoder::pick(rec.encoder, rec.fps)?;

    let prewarm = gpu::start_prewarm();
    let mut capturer = WaylandCapturer::new()?;
    let outputs = capturer.ready_outputs();
    let output = resolve_output(&target, &outputs)?;
    let warmed = prewarm.wait()?;
    let query = gpu::dmabuf_modifier_query(&warmed);
    let mut stream = capturer.open_output_stream(&output, &query, !rec.no_cursor)?;
    let (width, height) = (stream.width, stream.height);
    if !width.is_multiple_of(2) || !height.is_multiple_of(2) {
        bail!("monitor buffer {width}x{height} has odd dimensions; H.265 4:2:0 needs even");
    }

    eprintln!(
        "recording {} ({width}x{height} @ {}fps, {codec}); Ctrl-C to stop",
        output.name.as_deref().unwrap_or("output"),
        rec.fps,
    );
    install_stop_handler();
    for i in (1..=rec.countdown).rev() {
        eprintln!("{i}...");
        std::thread::sleep(Duration::from_secs(1));
        if STOP.load(Ordering::Acquire) {
            bail!("cancelled during countdown; nothing written");
        }
    }

    let handles = stream.take_handles();
    let mut conv = FrameConverter::new(&warmed, handles, width, height);
    let mut enc = encoder::open(rec.encoder, &rec.output, width, height, rec.fps)?;

    let frame_dur = Duration::from_secs_f64(1.0 / f64::from(rec.fps));
    let max_frames = rec
        .duration
        .map(|secs| i64::from(secs) * i64::from(rec.fps));
    stream.arm(0)?;
    let start = Instant::now();
    let mut has_frame = false;
    let mut ticks: u64 = 0;
    let mut captured: u64 = 0;

    let result = (|| -> Result<()> {
        loop {
            if STOP.load(Ordering::Acquire) {
                return Ok(());
            }
            if let Some(max) = max_frames
                && enc.frames_pushed() >= max
            {
                return Ok(());
            }
            let deadline = start + frame_dur.mul_f64((ticks + 1) as f64);
            // pump the capture stream until the tick, converting every
            // completed frame as it lands. arming the other buffer
            // before converting lets the compositor's next copy overlap
            // the conversion, and converting inside the pump keeps the
            // capture cadence at the compositor's rate instead of the
            // encode-tick rate
            while let Some(i) = stream.wait_ready(deadline)? {
                stream.arm(1 - i)?;
                conv.convert(i, stream.y_invert())?;
                has_frame = true;
                captured += 1;
            }
            ticks += 1;
            // nothing captured yet (compositor hasn't produced the first
            // frame): skip the tick rather than encode garbage
            if !has_frame {
                continue;
            }
            enc.push_rgba(&conv.rgba)?;
            // pacing comes from the wall clock, not the loop count: a
            // consumer running slower than the frame rate (debug builds,
            // load spikes) repeats the newest frame for every missed tick
            // so the output stays realtime instead of becoming a
            // timelapse. repeats cost the encoder almost nothing
            let due = (start.elapsed().as_secs_f64() * f64::from(rec.fps)).floor() as i64 + 1;
            let due = match max_frames {
                Some(max) => due.min(max),
                None => due,
            };
            while enc.frames_pushed() < due {
                enc.push_rgba(&conv.rgba)?;
            }
            ticks = ticks.max(enc.frames_pushed() as u64);
        }
    })();

    // teardown order: capture session first, then finalize the file even
    // when the loop errored, so whatever got muxed stays playable
    drop(stream);
    let frames = enc.frames_pushed();
    // the opened encoder is the authority on what actually ran; auto's
    // probe pick and the real open agree today, but say what happened
    let final_codec = enc.codec;
    let finalize = enc.finish();
    match (result, finalize) {
        (Ok(()), Ok(())) => {
            let secs = frames as f64 / f64::from(rec.fps);
            // captured vs encoded tells the effective capture rate: a
            // static screen legitimately captures few, and a big gap on
            // busy content means the machine can't keep up
            eprintln!(
                "wrote {} ({frames} frames / {captured} captured, {secs:.1}s, {final_codec})",
                rec.output.display(),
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
