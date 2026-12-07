//! the linux recording front: resolve the target, build the wayland
//! frame source (dmabuf stream + gpu converter), install unix signal
//! handling, spawn the chrome, then hand everything to the
//! platform-neutral loop in [`super::session`]. a windows front is a
//! sibling of this file; the loop and the finalize policy stay shared

use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result, bail};

use yip_capture::stream::Screencast;
use yip_capture::stream::WaylandCapturer;
use yip_capture::stream::{Feed, OutputStream};
use yip_capture::{BufferTransform, Capturer, OutputCapture, OutputInfo, WindowHandle};
use yip_render::gpu;
use yip_render::picker::MIN_RECORD_SIDE_PX;

use super::source::{FrameSource, PipewireFrameSource, WaylandFrameSource};
use super::{RecCli, RecTarget, audio, encoder, session, ui};
use yip_render::frames::{Crop, FrameConverter};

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
  Logical(yip_capture::Region),
  /// global physical max-scale coords, guaranteed inside `output`
  Physical(yip_capture::Region),
}

fn resolve_target(target: &RecTarget, outputs: &[OutputInfo]) -> Result<ResolvedTarget> {
  let active_output = || -> Result<OutputInfo> {
    let desk = crate::compositor::detect().context(
      "--fullscreen needs the compositor to report the active monitor, and \
       this compositor doesn't. pick the monitor with -d",
    )?;
    desk.active_output(outputs).cloned()
  };
  match target {
    RecTarget::Display(sel) => Ok(ResolvedTarget {
      output: outputs[sel.resolve(outputs)?].clone(),
      area: Area::Whole,
    }),
    RecTarget::CursorMonitor => Ok(ResolvedTarget {
      output: active_output()?,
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

fn region_error(r: &yip_capture::Region) -> String {
  format!(
    "region \"{},{} {}x{}\" must fit inside a single monitor \
         (run `yip displays` to see the layout)",
    r.x, r.y, r.w, r.h,
  )
}

/// project the resolved area into the output's on-screen pixels, forcing
/// even dimensions (H.265 4:2:0) and the encoder minimum side. dims
/// round down so the recording never includes pixels outside what was
/// asked for. the logical case scales by on-screen/logical; the physical
/// case is already in pixel units and only needs re-basing onto this
/// output (they differ only when this monitor's scale isn't the
/// desktop's max scale)
fn area_crop(
  area: &Area,
  o: &OutputInfo,
  outputs: &[OutputInfo],
  screen_w: u32,
  screen_h: u32,
) -> Result<Option<Crop>> {
  let (fx, fy, fw, fh) = match area {
    Area::Whole => return Ok(None),
    Area::Logical(r) => {
      let rx = f64::from(screen_w) / f64::from(o.logical_width);
      let ry = f64::from(screen_h) / f64::from(o.logical_height);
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
      // space units -> this output's on-screen pixels
      let k = f64::from(screen_w) / pw.max(1.0);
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
  let w = (fw.floor() as u32).min(screen_w.saturating_sub(x)) & !1;
  let h = (fh.floor() as u32).min(screen_h.saturating_sub(y)) & !1;
  if w < MIN_RECORD_SIDE_PX || h < MIN_RECORD_SIDE_PX {
    bail!(
      "region is {w}x{h} physical pixels; the encoder needs at least \
       {MIN_RECORD_SIDE_PX}x{MIN_RECORD_SIDE_PX}"
    );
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
  Pipewire(PipewireFrameSource<'cap>),
}

impl<'cap> Video<'cap> {
  /// read `feed`, a PipeWire one through a stream on its node. KWin's cast
  /// comes back alongside, to stay open until the recording finalizes
  fn open(
    feed: Feed<'cap>,
    warmed: &'cap gpu::Prewarmed,
    fps: u32,
  ) -> Result<(Self, Option<Screencast>)> {
    Ok(match feed {
      Feed::Ext(stream) => (Self::Wayland(stream), None),
      Feed::Pipewire(cast) => (
        Self::Pipewire(PipewireFrameSource::connect(cast.node, warmed, fps)?),
        Some(cast),
      ),
    })
  }

  /// the full frame the source delivers as it shows on screen, before any
  /// crop
  fn size(&self) -> (u32, u32) {
    match self {
      Self::Wayland(stream) => stream.screen_size(),
      Self::Pipewire(source) => (source.width, source.height),
    }
  }

  /// the converter that turns this source's frames upright and crops them to
  /// `crop`, an on-screen rect
  fn converter(&self, warmed: &gpu::Prewarmed, crop: Option<Crop>) -> FrameConverter {
    match self {
      Self::Wayland(stream) => FrameConverter::new(
        warmed,
        (stream.width, stream.height),
        stream.transform(),
        crop,
      ),
      Self::Pipewire(source) => FrameConverter::new(
        warmed,
        (source.width, source.height),
        BufferTransform::Normal,
        crop,
      ),
    }
  }

  /// let frames flow into `conv`, whose output size is the encoder's
  fn start(
    self,
    conv: FrameConverter,
    warmed: &'cap gpu::Prewarmed,
  ) -> Result<Box<dyn FrameSource + 'cap>> {
    match self {
      Self::Wayland(mut stream) => {
        let handles = stream.take_handles();
        let first = stream.first_frame();
        let mut source = WaylandFrameSource {
          stream,
          handles,
          conv,
          warmed,
          first_frame: Some(first),
        };
        // the frame captured at open goes out first. arming the other buffer
        // now lets damage during startup land before the first wait
        source.stream.arm(1 - first)?;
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
/// window (space + click, same as image mode) recorded by its own feed
enum PickedArea {
  Region(OutputInfo, Crop),
  /// the window's handle, which opens its feed and lets the panel follow
  /// it, and its rect at pick time (physical, output-local), which places
  /// the control panel
  Window {
    handle: WindowHandle,
    output: OutputInfo,
    rect: crate::ui::Rect,
  },
}

/// run the transparent recording picker and map the selection. `Ok(None)`
/// = cancelled
fn pick_recording_area(
  outputs: &[OutputInfo],
  toplevels: Vec<yip_capture::ToplevelInfo>,
  warmed: &gpu::Prewarmed,
  space: yip_capture::CoordinateSpace,
) -> Result<Option<PickedArea>> {
  let Some(picked) = yip_render::picker::pick_for_recording(outputs, toplevels, warmed, space)?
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
    .find(|o| o.contains_logical(cx, cy))
    .cloned()
    .context("picked selection is outside every monitor")?;
  let rx = f64::from(output.physical_width) / f64::from(output.logical_width);
  let ry = f64::from(output.physical_height) / f64::from(output.logical_height);
  // a hyprland window with no ext identifier has no feed of its own, so it
  // records as the region it covers
  if let Some(
    handle @ (WindowHandle::Hyprland {
      identifier: Some(_),
      ..
    }
    | WindowHandle::Kwin { .. }),
  ) = picked.handle
  {
    // window click: recorded by the window's feed, not a monitor crop. the
    // rect only places the panel, and stays signed since windows can hang
    // off screen edges
    let rect = crate::ui::Rect {
      x: ((min_x - f64::from(output.logical_x)) * rx).round() as i32,
      y: ((min_y - f64::from(output.logical_y)) * ry).round() as i32,
      w: ((max_x - min_x) * rx).round() as u32,
      h: ((max_y - min_y) * ry).round() as u32,
    };
    return Ok(Some(PickedArea::Window {
      handle,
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

pub(crate) fn record(rec: &RecCli) -> Result<()> {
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
    Window(WindowHandle, OutputInfo, crate::ui::Rect),
  }
  let setup = if let RecTarget::Picker(space) = &target {
    let toplevels = capturer.enumerate_toplevels();
    match pick_recording_area(&outputs, toplevels, &warmed, *space)? {
      None => bail!("selection cancelled; nothing written"),
      Some(PickedArea::Region(output, crop)) => Setup::Output(output, Area::Whole, Some(crop)),
      Some(PickedArea::Window {
        handle,
        output,
        rect,
      }) => Setup::Window(handle, output, rect),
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
  let (video, crop, ui_mode, output, _screencast) = match setup {
    Setup::Output(output, area, picked_crop) => {
      let feed = capturer.open_output_feed(&output, &query, !rec.no_cursor)?;
      let (video, screencast) = Video::open(feed, &warmed, fps)?;
      let (screen_w, screen_h) = video.size();
      let crop = match picked_crop {
        Some(c) => Some(c),
        None => area_crop(&area, &output, &outputs, screen_w, screen_h)?,
      };
      // a ring + panel around a sub-monitor region, or a transient
      // countdown overlay when the whole monitor records (no
      // outside space, persistent chrome would land in the frames)
      let ui_mode = match crop {
        Some(c) if (c.w, c.h) != (screen_w, screen_h) => ui::UiMode::Region { crop: c },
        _ => ui::UiMode::Fullscreen,
      };
      (video, crop, ui_mode, output, screencast)
    }
    Setup::Window(handle, output, rect) => {
      let feed = capturer.open_window_feed(&handle, &query, !rec.no_cursor)?;
      let (video, screencast) = Video::open(feed, &warmed, fps)?;
      // window sizes aren't even-constrained; shave the odd edge
      // pixel at the converter crop
      let (w, h) = video.size();
      let (ew, eh) = (w & !1, h & !1);
      let crop = ((ew, eh) != (w, h)).then_some(Crop {
        x: 0,
        y: 0,
        w: ew,
        h: eh,
      });
      // chrome around the window's rect at pick time, following it where
      // the compositor reports window geometry
      (
        video,
        crop,
        ui::UiMode::Window { rect, handle },
        output,
        screencast,
      )
    }
  };
  let (width, height) = crop.map_or_else(|| video.size(), |c| (c.w, c.h));
  if !width.is_multiple_of(2) || !height.is_multiple_of(2) {
    bail!("capture size {width}x{height} is odd; H.265 4:2:0 needs even dimensions");
  }

  eprintln!(
    "recording {} ({width}x{height} @ {fps}fps, {codec}); Ctrl-C to stop",
    output.name.as_deref().unwrap_or("?"),
  );
  install_stop_handler();

  let primary = outputs
    .iter()
    .position(|o| o.id == output.id)
    .expect("the recorded output was picked from this list");
  let mut chrome = ui::spawn(ui::UiSpec {
    outputs,
    primary,
    mode: ui_mode,
    countdown: rec.countdown,
  });

  session::countdown(rec.countdown, &chrome.control, &STOP)?;
  chrome.begin_recording();

  let conv = video.converter(&warmed, crop);
  // capture starts after the countdown so no countdown-time audio
  // leaks in. the session lines the samples up with the video clock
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
  let mut source = video.start(conv, &warmed)?;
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
