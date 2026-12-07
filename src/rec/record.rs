//! the linux recording front: resolve the target, build the wayland
//! frame source (dmabuf stream + gpu converter), install unix signal
//! handling, spawn the chrome, then hand everything to the
//! platform-neutral loop in [`super::session`]. a windows front is a
//! sibling of this file; the loop and the finalize policy stay shared

use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result, bail};

use crate::capture::wayland::WaylandCapturer;
use crate::capture::wayland::stream::{OutputFeed, OutputStream};
use crate::capture::{Capturer, OutputCapture, OutputInfo};
use crate::gpu;

use super::frames::{Crop, FrameConverter};
use super::source::{FrameSource, PipewireFrameSource, WaylandFrameSource};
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
    let desk = crate::compositor::detect().context(
      "--fullscreen resolves the monitor under the cursor via the compositor's \
             ipc, which this compositor doesn't offer; pick the monitor with -d",
    )?;
    let (x, y) = desk.cursor_pos()?;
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

/// the video half of a recording: opened and sized before the countdown,
/// started when it ends
// one value per recording, moved a few times before it settles, so the
// size gap costs nothing worth a box
#[allow(clippy::large_enum_variant)]
enum Video<'cap> {
  Wayland(OutputStream<'cap>),
  Pipewire(PipewireFrameSource),
}

impl<'cap> Video<'cap> {
  /// the full frame the source delivers, before any crop
  const fn size(&self) -> (u32, u32) {
    match self {
      Self::Wayland(stream) => (stream.width, stream.height),
      Self::Pipewire(source) => (source.width, source.height),
    }
  }

  /// let frames flow into `conv`. `target` is the encoder's size
  fn start(
    self,
    conv: FrameConverter,
    warmed: &'cap gpu::Prewarmed,
    target: (u32, u32),
  ) -> Result<Box<dyn FrameSource + 'cap>> {
    match self {
      Self::Wayland(mut stream) => {
        let handles = stream.take_handles();
        let mut source = WaylandFrameSource {
          stream,
          handles,
          conv,
          warmed,
          target,
        };
        source.stream.arm(0)?;
        Ok(Box::new(source))
      }
      Self::Pipewire(mut source) => {
        source.start(conv)?;
        Ok(Box::new(source))
      }
    }
  }
}

/// what the recording picker resolved to: a monitor sub-rect, or a
/// window (space + click, same as image mode) recorded via the ext
/// toplevel stream
enum PickedArea {
  Region(OutputInfo, Crop),
  /// ext identifier, hyprland address when known (lets the panel
  /// follow the window), and the window's rect at pick time
  /// (physical, output-local), which places the control panel
  Window {
    identifier: String,
    handles: crate::capture::WindowHandles,
    output: OutputInfo,
    rect: crate::rec::ui::Rect,
  },
}

/// run the transparent recording picker and map the selection. `Ok(None)`
/// = cancelled
fn pick_recording_area(
  outputs: &[OutputInfo],
  toplevels: Vec<crate::capture::ToplevelInfo>,
  warmed: &gpu::Prewarmed,
  space: crate::cli::CoordinateSpace,
) -> Result<Option<PickedArea>> {
  let Some(picked) = crate::picker::pick_for_recording(outputs, toplevels, warmed, space)? else {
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
  if let Some(identifier) = picked.handles.wayland_identifier {
    // window click: recorded via the toplevel stream, not a monitor
    // crop. the rect only places the panel, and stays signed since
    // windows can hang off screen edges
    let rect = crate::rec::ui::Rect {
      x: ((min_x - f64::from(output.logical_x)) * rx).round() as i32,
      y: ((min_y - f64::from(output.logical_y)) * ry).round() as i32,
      w: ((max_x - min_x) * rx).round() as u32,
      h: ((max_y - min_y) * ry).round() as u32,
    };
    return Ok(Some(PickedArea::Window {
      identifier: identifier.clone(),
      handles: crate::capture::WindowHandles {
        hyprland_address: picked.handles.hyprland_address,
        wayland_identifier: Some(identifier),
        windows_hwnd: picked.handles.windows_hwnd,
      },
      output,
      rect,
    }));
  }
  let x = ((min_x - f64::from(output.logical_x)) * rx)
    .round()
    .max(0.0) as u32;
  let y = ((min_y - f64::from(output.logical_y)) * ry)
    .round()
    .max(0.0) as u32;
  // the picker already snapped drag rects to even physical dims; the
  // round + mask only guards float noise
  let w = (((max_x - min_x) * rx).round() as u32).min(output.physical_width.saturating_sub(x)) & !1;
  let h =
    (((max_y - min_y) * ry).round() as u32).min(output.physical_height.saturating_sub(y)) & !1;
  Ok(Some(PickedArea::Region(output, Crop { x, y, w, h })))
}

pub fn record(rec: &RecCli) -> Result<()> {
  let target = rec.target();
  // TODO(linux): default fps to the wayland output's refresh rate like the
  // windows path does (DuplicationStream::refresh_hz); 60 until that's wired
  let fps = rec.fps.unwrap_or(60);
  // fail fast on encoder availability before any capture setup or
  // countdown. the real open happens after the countdown, so a
  // cancelled countdown leaves no file behind
  let codec = encoder::pick(rec.encoder, fps)?;

  // the interactive recording target resolves through the picker overlay
  let prewarm = gpu::start_prewarm(true);
  let mut capturer = WaylandCapturer::new()?;
  let outputs = capturer.ready_outputs();
  let warmed = prewarm.wait()?;
  // the picker target resolves interactively (it needs the gpu for its
  // overlay); everything else resolves from the output list
  enum Setup {
    Output(OutputInfo, Area, Option<Crop>),
    Window(
      String,
      crate::capture::WindowHandles,
      OutputInfo,
      crate::rec::ui::Rect,
    ),
  }
  let setup = if let RecTarget::Picker(space) = &target {
    let toplevels = capturer.enumerate_toplevels();
    match pick_recording_area(&outputs, toplevels, &warmed, *space)? {
      None => bail!("selection cancelled; nothing written"),
      Some(PickedArea::Region(output, crop)) => Setup::Output(output, Area::Whole, Some(crop)),
      Some(PickedArea::Window {
        identifier,
        handles,
        output,
        rect,
      }) => Setup::Window(identifier, handles, output, rect),
    }
  } else {
    let resolved = resolve_target(&target, &outputs)?;
    Setup::Output(resolved.output, resolved.area, None)
  };
  let query = gpu::dmabuf_modifier_query(&warmed);
  // chrome geometry works in the physical space of the output the
  // chrome sits on, which for windows is not the capture buffer
  // KWin's cast stays open until the recording finalizes, and closes after
  // the source reading it drops
  let (video, crop, ui_mode, output_name, _screencast) = match setup {
    Setup::Output(output, area, picked_crop) => {
      let (video, screencast) = match capturer.open_output_feed(&output, &query, !rec.no_cursor)? {
        OutputFeed::Ext(stream) => (Video::Wayland(stream), None),
        OutputFeed::Pipewire(cast) => (
          Video::Pipewire(PipewireFrameSource::connect(cast.node, &query, fps)?),
          Some(cast),
        ),
      };
      let (buf_w, buf_h) = video.size();
      let crop = match picked_crop {
        Some(c) => Some(c),
        None => area_crop(&area, &output, &outputs, buf_w, buf_h)?,
      };
      // a ring + panel around a sub-monitor region, or a transient
      // countdown overlay when the whole monitor records (no
      // outside space, persistent chrome would land in the frames)
      let ui_mode = match crop {
        Some(c) if (c.w, c.h) != (buf_w, buf_h) => ui::UiMode::Region { crop: c },
        _ => ui::UiMode::Fullscreen,
      };
      (
        video,
        crop,
        ui_mode,
        output.name.unwrap_or_default(),
        screencast,
      )
    }
    Setup::Window(identifier, handles, output, rect) => {
      let stream = capturer.open_toplevel_stream(&identifier, &query, !rec.no_cursor)?;
      // window sizes aren't even-constrained; shave the odd edge
      // pixel at the converter crop
      let (ew, eh) = (stream.width & !1, stream.height & !1);
      let crop = ((ew, eh) != (stream.width, stream.height)).then_some(Crop {
        x: 0,
        y: 0,
        w: ew,
        h: eh,
      });
      // panel near the window's rect at pick time; no ring, the
      // window can move out from under one
      (
        Video::Wayland(stream),
        crop,
        ui::UiMode::Window { rect, handles },
        output.name.unwrap_or_default(),
        None,
      )
    }
  };
  let (width, height) = crop.map_or_else(|| video.size(), |c| (c.w, c.h));
  if !width.is_multiple_of(2) || !height.is_multiple_of(2) {
    bail!("capture buffer {width}x{height} has odd dimensions; H.265 4:2:0 needs even");
  }

  eprintln!("recording {output_name} ({width}x{height} @ {fps}fps, {codec}); Ctrl-C to stop");
  install_stop_handler();

  let ui_outputs: Vec<ui::UiOutput> = outputs
    .iter()
    .map(|o| ui::UiOutput {
      name: o.name.clone().unwrap_or_default(),
      physical: (o.physical_width, o.physical_height),
      logical_x: o.logical_x,
      logical_y: o.logical_y,
      logical_w: o.logical_width as u32,
      logical_h: o.logical_height as u32,
    })
    .collect();
  let primary = outputs
    .iter()
    .position(|o| o.name.as_deref() == Some(output_name.as_str()))
    .unwrap_or(0);
  let chrome = ui::spawn(ui::UiSpec {
    outputs: ui_outputs,
    primary,
    mode: ui_mode,
    countdown: rec.countdown,
  });

  session::countdown(rec.countdown, &chrome.control, &STOP)?;
  chrome
    .control
    .phase
    .store(session::PHASE_RECORDING, Ordering::Release);

  let conv = FrameConverter::new(&warmed, video.size(), crop);
  // capture starts after the countdown so no countdown-time audio
  // leaks in; from here both clocks (video ticks, audio samples)
  // count from the same start
  let audio_capture = if rec.audio {
    Some(audio::AudioCapture::desktop()?)
  } else {
    None
  };

  let params = session::RecordParams {
    choice: rec.encoder,
    output: rec.output.clone(),
    width,
    height,
    fps,
    max_frames: rec.duration.map(|secs| i64::from(secs) * i64::from(fps)),
  };
  let mut source = video.start(conv, &warmed, (width, height))?;
  let result = session::run_recording(
    source.as_mut(),
    params,
    &chrome.control,
    &STOP,
    audio_capture,
  );

  // chrome teardown after the recording finalizes (run_recording owns the
  // encoder thread and writes the trailer before returning)
  chrome.shutdown();
  result
}
