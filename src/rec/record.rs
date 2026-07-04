//! the linux recording front: resolve the target, build the wayland
//! frame source (dmabuf stream + gpu converter), install unix signal
//! handling, spawn the chrome, then hand everything to the
//! platform-neutral loop in [`super::session`]. a windows front is a
//! sibling of this file; the loop and the finalize policy stay shared

use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result, bail};

use crate::capture::wayland::WaylandCapturer;
use crate::capture::{Capturer, OutputCapture, OutputInfo, OutputSource};
use crate::gpu;

use super::frames::{Crop, FrameConverter};
use super::source::WaylandFrameSource;
use super::{RecCli, RecTarget, audio, encoder, session, ui};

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

    session::countdown(rec.countdown, &chrome.control, &STOP)?;
    chrome
        .control
        .phase
        .store(session::PHASE_RECORDING, Ordering::Release);

    let handles = stream.take_handles();
    let conv = FrameConverter::new(&warmed, handles, (stream.width, stream.height), crop);
    let mut enc = encoder::open(rec.encoder, &rec.output, width, height, rec.fps, rec.audio)?;
    // capture starts after the countdown so no countdown-time audio
    // leaks in; from here both clocks (video ticks, audio samples)
    // count from the same start
    let audio_capture = if rec.audio {
        Some(audio::AudioCapture::desktop()?)
    } else {
        None
    };

    let max_frames = rec
        .duration
        .map(|secs| i64::from(secs) * i64::from(rec.fps));
    let mut source = WaylandFrameSource { stream, conv };
    source.stream.arm(0)?;
    let (stats, result) = session::run_loop(
        &mut source,
        &mut enc,
        &chrome.control,
        &STOP,
        audio_capture.as_ref(),
        rec.fps,
        max_frames,
    );

    // teardown order: chrome and capture session first, then finalize
    // the file even when the loop errored, so whatever got muxed stays
    // playable
    chrome.shutdown();
    drop(source);
    session::finalize(enc, audio_capture, &stats, result, &rec.output, rec.fps)
}
