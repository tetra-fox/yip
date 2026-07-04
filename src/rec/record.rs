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
use crate::capture::{Capturer, OutputCapture, OutputInfo, OutputSource};
use crate::gpu;

use super::frames::{Crop, FrameConverter};
use super::{RecCli, RecTarget, audio, encoder, ui};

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

/// which monitor to record, plus the sub-rect within it when the
/// target is a rect (in whichever space the flag used)
struct ResolvedTarget {
    output: OutputInfo,
    area: Area,
}

enum Area {
    Whole,
    /// global logical coords, guaranteed inside `output`
    Logical(crate::cli::Region),
    /// global physical max-scale coords, guaranteed inside `output`
    Physical(crate::cli::Region),
}

fn resolve_target(target: &RecTarget, outputs: &[OutputInfo]) -> Result<ResolvedTarget> {
    let monitor_under_cursor = || -> Result<OutputInfo> {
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
    };
    match target {
        RecTarget::Display(sel) => Ok(ResolvedTarget {
            output: outputs[sel.resolve(outputs)?].clone(),
            area: Area::Whole,
        }),
        RecTarget::CursorMonitor => Ok(ResolvedTarget {
            output: monitor_under_cursor()?,
            area: Area::Whole,
        }),
        // v1 records single-monitor regions only: a seam-crossing rect
        // has no single physical coordinate system and the encoder wants
        // one fixed resolution
        RecTarget::Region(r) => {
            let output = outputs
                .iter()
                .find(|o| {
                    r.x >= o.logical_x
                        && r.y >= o.logical_y
                        && r.x + r.w as i32 <= o.logical_x + o.logical_width
                        && r.y + r.h as i32 <= o.logical_y + o.logical_height
                })
                .cloned()
                .with_context(|| region_error(r))?;
            Ok(ResolvedTarget {
                output,
                area: Area::Logical(r.clone()),
            })
        }
        RecTarget::RegionPhysical(r) => {
            let scale = OutputCapture::info_global_scale(outputs)
                .context("no monitor reports a physical mode; -R needs one")?;
            let output = outputs
                .iter()
                .find(|o| {
                    let (px, py, pw, ph) = o.physical_bounds(scale);
                    f64::from(r.x) >= px
                        && f64::from(r.y) >= py
                        && f64::from(r.x + r.w as i32) <= px + pw
                        && f64::from(r.y + r.h as i32) <= py + ph
                })
                .cloned()
                .with_context(|| region_error(r))?;
            Ok(ResolvedTarget {
                output,
                area: Area::Physical(r.clone()),
            })
        }
        RecTarget::Picker(_) => {
            unreachable!("record() resolves the picker target before calling resolve_target")
        }
    }
}

fn region_error(r: &crate::cli::Region) -> String {
    format!(
        "region \"{},{} {}x{}\" must fit inside a single monitor \
         (run `yip displays` to see the layout)",
        r.x, r.y, r.w, r.h,
    )
}

/// project the resolved area into the output's buffer pixels, forcing
/// even dimensions (H.265 4:2:0) and the 16px encoder minimum. dims
/// round down so the recording never includes pixels outside what was
/// asked for. the logical case scales by buffer/logical; the physical
/// case is already in pixel units and only needs re-basing onto this
/// output (they differ only when this monitor's scale isn't the
/// desktop's max scale)
fn area_crop(
    area: &Area,
    o: &OutputInfo,
    outputs: &[OutputInfo],
    buf_w: u32,
    buf_h: u32,
) -> Result<Option<Crop>> {
    let (fx, fy, fw, fh) = match area {
        Area::Whole => return Ok(None),
        Area::Logical(r) => {
            let rx = f64::from(buf_w) / f64::from(o.logical_width);
            let ry = f64::from(buf_h) / f64::from(o.logical_height);
            (
                f64::from(r.x - o.logical_x) * rx,
                f64::from(r.y - o.logical_y) * ry,
                f64::from(r.w) * rx,
                f64::from(r.h) * ry,
            )
        }
        Area::Physical(r) => {
            let scale = OutputCapture::info_global_scale(outputs)
                .expect("resolve_target already required a physical mode");
            let (px, py, pw, _) = o.physical_bounds(scale);
            // space units -> this output's buffer pixels
            let k = f64::from(buf_w) / pw.max(1.0);
            (
                (f64::from(r.x) - px) * k,
                (f64::from(r.y) - py) * k,
                f64::from(r.w) * k,
                f64::from(r.h) * k,
            )
        }
    };
    let x = fx.round() as u32;
    let y = fy.round() as u32;
    let w = (fw.floor() as u32).min(buf_w.saturating_sub(x)) & !1;
    let h = (fh.floor() as u32).min(buf_h.saturating_sub(y)) & !1;
    if w < 16 || h < 16 {
        bail!("region is {w}x{h} physical pixels; the encoder needs at least 16x16");
    }
    Ok(Some(Crop { x, y, w, h }))
}

/// run the transparent recording picker and map the selection to a
/// monitor plus a physical crop. `Ok(None)` = cancelled
fn pick_recording_area(
    outputs: &[OutputInfo],
    warmed: &gpu::Prewarmed,
    space: crate::cli::CoordinateSpace,
) -> Result<Option<(OutputInfo, Crop)>> {
    let captures = outputs
        .iter()
        .map(|o| OutputCapture {
            physical_size: (o.physical_width, o.physical_height),
            logical_origin: (o.logical_x, o.logical_y),
            logical_size: (o.logical_width as u32, o.logical_height as u32),
            name: o.name.clone(),
            // no pixels: the recording picker draws transparent glass
            source: OutputSource::Shm(Vec::new()),
            y_invert: false,
        })
        .collect();
    let Some(picked) = crate::picker::pick(
        captures,
        warmed,
        space,
        crate::picker::InitialMode::Region,
        Vec::new(),
        crate::picker::PresentationMode::Recording,
    )?
    else {
        return Ok(None);
    };
    let (a, b) = (picked.corner_a, picked.corner_b);
    let (min_x, max_x) = if a.0 <= b.0 { (a.0, b.0) } else { (b.0, a.0) };
    let (min_y, max_y) = if a.1 <= b.1 { (a.1, b.1) } else { (b.1, a.1) };
    let (cx, cy) = (f64::midpoint(min_x, max_x), f64::midpoint(min_y, max_y));
    // the picker clamps the drag to one monitor, so the midpoint finds it
    let output = outputs
        .iter()
        .find(|o| {
            cx >= f64::from(o.logical_x)
                && cx < f64::from(o.logical_x + o.logical_width)
                && cy >= f64::from(o.logical_y)
                && cy < f64::from(o.logical_y + o.logical_height)
        })
        .cloned()
        .context("picked selection is outside every monitor")?;
    let rx = f64::from(output.physical_width) / f64::from(output.logical_width);
    let ry = f64::from(output.physical_height) / f64::from(output.logical_height);
    let x = ((min_x - f64::from(output.logical_x)) * rx).round() as u32;
    let y = ((min_y - f64::from(output.logical_y)) * ry).round() as u32;
    // the picker already snapped the drag to even physical dims; the
    // round + mask only guards float noise
    let w = (((max_x - min_x) * rx).round() as u32).min(output.physical_width - x) & !1;
    let h = (((max_y - min_y) * ry).round() as u32).min(output.physical_height - y) & !1;
    Ok(Some((output, Crop { x, y, w, h })))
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
    let warmed = prewarm.wait()?;
    // the picker target resolves interactively (it needs the gpu for its
    // overlay); everything else resolves from the output list
    let (output, area, picked_crop) = if let RecTarget::Picker(space) = &target {
        let Some((output, crop)) = pick_recording_area(&outputs, &warmed, *space)? else {
            bail!("selection cancelled; nothing written");
        };
        (output, Area::Whole, Some(crop))
    } else {
        let resolved = resolve_target(&target, &outputs)?;
        (resolved.output, resolved.area, None)
    };
    let query = gpu::dmabuf_modifier_query(&warmed);
    let mut stream = capturer.open_output_stream(&output, &query, !rec.no_cursor)?;
    let crop = match picked_crop {
        Some(c) => Some(c),
        None => area_crop(&area, &output, &outputs, stream.width, stream.height)?,
    };
    let (width, height) = crop.map_or((stream.width, stream.height), |c| (c.w, c.h));
    if !width.is_multiple_of(2) || !height.is_multiple_of(2) {
        bail!("monitor buffer {width}x{height} has odd dimensions; H.265 4:2:0 needs even");
    }

    eprintln!(
        "recording {} ({width}x{height} @ {}fps, {codec}); Ctrl-C to stop",
        output.name.as_deref().unwrap_or("output"),
        rec.fps,
    );
    install_stop_handler();

    // chrome: a ring + control panel around a sub-monitor region, or a
    // transient countdown overlay when the whole monitor records (no
    // outside space, and persistent chrome would land in the frames).
    // the ui works in the same physical space as the crop, no conversion
    let ui_mode = match crop {
        Some(c) if (c.w, c.h) != (stream.width, stream.height) => ui::UiMode::Region { crop: c },
        _ => ui::UiMode::Fullscreen,
    };
    let chrome = ui::spawn(ui::UiSpec {
        output_name: output.name.clone().unwrap_or_default(),
        output_physical: (stream.width, stream.height),
        mode: ui_mode,
        countdown: rec.countdown,
    });

    let countdown_end = Instant::now() + Duration::from_secs(u64::from(rec.countdown));
    let mut next_print = rec.countdown;
    loop {
        let now = Instant::now();
        if now >= countdown_end {
            break;
        }
        let left = (countdown_end - now).as_secs_f64().ceil() as u32;
        if left <= next_print && left > 0 {
            eprintln!("{left}...");
            next_print = left.saturating_sub(1);
        }
        std::thread::sleep(Duration::from_millis(100));
        if STOP.load(Ordering::Acquire)
            || chrome.control.cancel.load(Ordering::Acquire)
            || chrome.control.abort.load(Ordering::Acquire)
        {
            bail!("cancelled during countdown; nothing written");
        }
    }
    chrome
        .control
        .phase
        .store(ui::PHASE_RECORDING, Ordering::Release);

    let handles = stream.take_handles();
    let mut conv = FrameConverter::new(&warmed, handles, (stream.width, stream.height), crop);
    let mut enc = encoder::open(rec.encoder, &rec.output, width, height, rec.fps, rec.audio)?;
    // capture starts after the countdown so no countdown-time audio
    // leaks in; from here both clocks (video ticks, audio samples)
    // count from the same start
    let audio_capture = if rec.audio {
        Some(audio::AudioCapture::desktop()?)
    } else {
        None
    };

    let frame_dur = Duration::from_secs_f64(1.0 / f64::from(rec.fps));
    let max_frames = rec
        .duration
        .map(|secs| i64::from(secs) * i64::from(rec.fps));
    stream.arm(0)?;
    let start = Instant::now();
    let mut has_frame = false;
    let mut ticks: u64 = 0;
    let mut captured: u64 = 0;

    let mut aborted = false;
    let result = (|| -> Result<()> {
        loop {
            if STOP.load(Ordering::Acquire) || chrome.control.stop.load(Ordering::Acquire) {
                return Ok(());
            }
            if chrome.control.abort.load(Ordering::Acquire) {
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
            // interleave whatever audio arrived during this tick
            if let Some(cap) = &audio_capture {
                while let Ok(chunk) = cap.rx.try_recv() {
                    enc.push_audio(&chunk)?;
                }
            }
        }
    })();

    // teardown order: chrome and capture sessions first, then finalize
    // the file even when the loop errored, so whatever got muxed stays
    // playable. stopping audio before the final drain bounds the tail:
    // the receiver keeps what was queued, and the loop below flushes it
    chrome.shutdown();
    if let Some(cap) = audio_capture {
        let rx = cap.rx.try_iter().collect::<Vec<_>>();
        cap.stop();
        for chunk in rx {
            // an error here shouldn't stop finalization; the video is
            // still worth the trailer
            if let Err(e) = enc.push_audio(&chunk) {
                tracing::warn!("flushing trailing audio: {e:#}");
                break;
            }
        }
    }
    drop(stream);
    let frames = enc.frames_pushed();
    // the opened encoder is the authority on what actually ran; auto's
    // probe pick and the real open agree today, but say what happened
    let final_codec = enc.codec;
    let finalize = enc.finish();
    match (result, finalize) {
        (Ok(()), Ok(())) if aborted => {
            // stdout can't be unlinked; the trailer is written and the
            // consumer decides what to do with the bytes
            if rec.output != std::path::Path::new(crate::cli::STDOUT_SENTINEL) {
                std::fs::remove_file(&rec.output)
                    .with_context(|| format!("deleting {} after abort", rec.output.display()))?;
            }
            eprintln!("aborted; {} deleted", rec.output.display());
            Ok(())
        }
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
