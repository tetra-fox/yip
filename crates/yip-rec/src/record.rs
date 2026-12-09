//! the linux recording front
//!
//! - resolves the target, through the picker when it is interactive
//! - opens the frame source: a wayland dmabuf stream, or a PipeWire node for
//!   KWin and GNOME, each with a gpu converter
//! - installs SIGINT and SIGTERM handling and spawns the chrome
//! - hands off to the shared loop in [`super::session`]
//!
//! the windows front is `record_windows.rs`, and the loop and the finalize
//! policy stay shared

use anyhow::{Context, Result, bail};

use yip_capture::stream::WaylandCapturer;
use yip_capture::stream::{Feed, OutputStream};
use yip_capture::{BufferTransform, Capturer, Compositor, OutputInfo, WindowHandle};
use yip_render::gpu;
use yip_render::picker::MIN_RECORD_SIDE_PX;

use super::source::{FrameSource, PipewireFrameSource, WaylandFrameSource};
use super::{RecCli, RecTarget, audio, encoder, session, ui};
use yip_render::frames::{Crop, FrameConverter};

/// which monitor to record, and the sub-rect within it
///
/// the sub-rect is set when the target is a rect, in whichever space the
/// flag used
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

fn resolve_target(
  target: &RecTarget,
  outputs: &[OutputInfo],
  compositor: Compositor,
) -> Result<ResolvedTarget> {
  let active_output = || -> Result<OutputInfo> {
    let mut desk = crate::compositor::detect(compositor).context(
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
    // regions must fit one monitor: a seam-crossing rect has no single
    // physical coordinate system and the encoder wants one fixed resolution
    RecTarget::Region(r) => {
      let output = outputs
        .iter()
        .find(|o| o.logical_rect().contains_rect(&r.rect()))
        .cloned()
        .with_context(|| region_error(r))?;
      Ok(ResolvedTarget {
        output,
        area: Area::Logical(r.clone()),
      })
    }
    RecTarget::RegionPhysical(r) => {
      let scale = OutputInfo::global_scale(outputs)
        .context("no monitor reports a physical mode, which -R needs")?;
      let output = outputs
        .iter()
        .find(|o| o.physical_bounds(scale).contains_rect(&r.rect()))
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

/// projects the resolved area into the output's on-screen pixels
///
/// sides round down to even (H.265 4:2:0), so the recording never includes
/// pixels outside the request, and a side under `MIN_RECORD_SIDE_PX` is an
/// error. the logical case scales by on-screen/logical. the physical case is
/// already in pixel units and only re-bases onto this output (they differ
/// only when this monitor's scale isn't the desktop's max scale)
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
      let scale =
        OutputInfo::global_scale(outputs).expect("resolve_target already required a physical mode");
      let b = o.physical_bounds(scale);
      // space units -> this output's on-screen pixels
      let k = f64::from(screen_w) / b.width().max(1.0);
      (
        (f64::from(r.x) - b.min_x) * k,
        (f64::from(r.y) - b.min_y) * k,
        f64::from(r.w) * k,
        f64::from(r.h) * k,
      )
    }
  };
  let x = fx.round() as u32;
  let y = fy.round() as u32;
  let w = (fw.floor() as u32).min(screen_w.saturating_sub(x)) & !1;
  let h = (fh.floor() as u32).min(screen_h.saturating_sub(y)) & !1;
  sized_crop(Crop { x, y, w, h }).map(Some)
}

/// refuses a crop with a side under `MIN_RECORD_SIDE_PX`
fn sized_crop(c: Crop) -> Result<Crop> {
  let Crop { w, h, .. } = c;
  if w < MIN_RECORD_SIDE_PX || h < MIN_RECORD_SIDE_PX {
    bail!(
      "region is {w}x{h} physical pixels, under the encoder's \
       {MIN_RECORD_SIDE_PX}x{MIN_RECORD_SIDE_PX} minimum"
    );
  }
  Ok(c)
}

/// the crop that shaves an odd edge pixel off a whole `w`x`h` frame
///
/// H.265 4:2:0 needs even sides, and neither window nor output sizes are
/// constrained to them. `None` when both sides are already even
fn even_crop(w: u32, h: u32) -> Option<Crop> {
  let (ew, eh) = (w & !1, h & !1);
  ((ew, eh) != (w, h)).then_some(Crop {
    x: 0,
    y: 0,
    w: ew,
    h: eh,
  })
}

/// whether `crop` records all of a `w`x`h` output
///
/// an odd output's whole frame is its [`even_crop`], so that counts too
fn is_whole_output(crop: Crop, w: u32, h: u32) -> bool {
  let whole = even_crop(w, h).map_or((w, h), |c| (c.w, c.h));
  (crop.w, crop.h) == whole
}

/// the video half of a recording
///
/// opened and sized before the countdown, started when it ends
// one value per recording, moved a few times before it settles, so the
// size gap costs nothing worth a box
#[allow(clippy::large_enum_variant)]
enum Video<'cap> {
  Wayland(OutputStream<'cap>),
  Pipewire(PipewireFrameSource<'cap>),
}

impl<'cap> Video<'cap> {
  /// opens `feed`, a PipeWire one through a stream on its node
  fn open(feed: Feed<'cap>, warmed: &'cap gpu::Prewarmed, fps: u32) -> Result<Self> {
    Ok(match feed {
      Feed::Ext(stream) => {
        tracing::debug!("video through an ext-image-copy-capture stream");
        Self::Wayland(stream)
      }
      Feed::Pipewire(node) => {
        tracing::debug!(node = node.id, "video through a PipeWire node");
        Self::Pipewire(PipewireFrameSource::connect(node, warmed, fps)?)
      }
    })
  }

  /// the source's full on-screen frame size, before any crop
  fn size(&self) -> (u32, u32) {
    match self {
      Self::Wayland(stream) => stream.screen_size(),
      Self::Pipewire(source) => (source.width, source.height),
    }
  }

  /// builds the converter that turns frames upright and crops to `crop`
  ///
  /// `crop` is an on-screen rect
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

  /// starts frames flowing into `conv`, sized to the encoder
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

/// what the recording picker resolved to
///
/// a monitor sub-rect, or a window (space + click, same as image mode)
/// recorded by its own feed
enum PickedArea {
  Region(OutputInfo, Crop),
  /// a window, recorded through its own feed
  ///
  /// the handle opens the feed and lets the panel follow it. the rect at
  /// pick time (physical, output-local) places the control panel
  Window {
    handle: WindowHandle,
    output: OutputInfo,
    rect: crate::ui::Rect,
  },
}

/// runs the recording picker and maps the selection
///
/// the picker shows `stills` when given, and the live desktop otherwise.
/// `Ok(None)` means cancelled
fn pick_recording_area(
  capturer: &WaylandCapturer,
  outputs: &[OutputInfo],
  stills: Option<Vec<yip_capture::OutputCapture>>,
  toplevels: Vec<yip_capture::ToplevelInfo>,
  warmed: &gpu::Prewarmed,
  space: yip_capture::CoordinateSpace,
) -> Result<Option<PickedArea>> {
  let picked = match stills {
    Some(stills) => yip_render::picker::pick(
      stills,
      warmed,
      space,
      yip_render::picker::InitialMode::Region,
      toplevels,
      yip_render::picker::Scene::FrozenRecording,
    )?,
    None => yip_render::picker::pick_for_recording(outputs, toplevels, warmed, space)?,
  };
  let Some(picked) = picked else {
    return Ok(None);
  };
  let sel = picked.rect;
  let (cx, cy) = sel.center();
  // a drag stays on one monitor, and a window records on the one holding
  // its center
  let output = outputs
    .iter()
    .find(|o| o.contains_logical(cx, cy))
    .cloned()
    .context("picked selection is outside every monitor")?;
  let rx = f64::from(output.physical_width) / f64::from(output.logical_width);
  let ry = f64::from(output.physical_height) / f64::from(output.logical_height);
  if let Some(handle) = picked.handle
    && capturer.has_window_feed(&handle)
  {
    // window click: recorded by the window's feed, not a monitor crop. the
    // rect only places the panel, and stays signed since windows can hang
    // off screen edges
    let rect = crate::ui::Rect {
      x: ((sel.min_x - f64::from(output.logical_x)) * rx).round() as i32,
      y: ((sel.min_y - f64::from(output.logical_y)) * ry).round() as i32,
      w: (sel.width() * rx).round() as u32,
      h: (sel.height() * ry).round() as u32,
    };
    return Ok(Some(PickedArea::Window {
      handle,
      output,
      rect,
    }));
  }
  let crop = picked_region_crop(sel, &output)?;
  Ok(Some(PickedArea::Region(output, crop)))
}

/// maps a picked rect onto the part of `o` it covers, in on-screen pixels
///
/// a window click can hang off the monitor, and only the part on `o` is
/// recorded. sides round to the nearest pixel and then down to even
fn picked_region_crop(sel: yip_capture::Rect, o: &OutputInfo) -> Result<Crop> {
  // the caller found `o` by the rect's center, so the overlap has area
  let on = sel
    .intersect(&o.logical_rect())
    .context("picked selection is outside its monitor")?;
  let rx = f64::from(o.physical_width) / f64::from(o.logical_width);
  let ry = f64::from(o.physical_height) / f64::from(o.logical_height);
  let x = ((on.min_x - f64::from(o.logical_x)) * rx).round() as u32;
  let y = ((on.min_y - f64::from(o.logical_y)) * ry).round() as u32;
  let w = ((on.width() * rx).round() as u32).min(o.physical_width.saturating_sub(x)) & !1;
  let h = ((on.height() * ry).round() as u32).min(o.physical_height.saturating_sub(y)) & !1;
  sized_crop(Crop { x, y, w, h })
}

#[tracing::instrument(level = "info", name = "rec", skip_all)]
pub(crate) fn record(rec: &RecCli) -> Result<()> {
  let target = rec.target();
  // TODO(linux): default fps to the wayland output's refresh rate like the
  // windows path does (DuplicationStream::refresh_hz). 60 until then
  let fps = rec.fps.unwrap_or(60);
  tracing::debug!(fps, from_flag = rec.fps.is_some(), "frame rate");
  // fail fast on encoder availability before any capture setup or
  // countdown. the real open happens after the countdown, so a
  // cancelled countdown leaves no file behind
  let codec = encoder::pick(rec.encoder, fps)?;

  let prewarm = gpu::start_prewarm(true);
  let mut capturer = WaylandCapturer::new()?;
  let compositor = capturer.compositor();
  let outputs = capturer.ready_outputs()?;
  let warmed = prewarm.wait()?;
  // the picker target resolves interactively, since its overlay needs the
  // gpu. everything else resolves from the output list
  enum Setup {
    Output(OutputInfo, Area, Option<Crop>),
    Window(WindowHandle, OutputInfo, crate::ui::Rect),
  }
  let setup = if let RecTarget::Picker(space) = &target {
    let toplevels = capturer.enumerate_toplevels();
    tracing::debug!(
      ?space,
      toplevels = toplevels.len(),
      "opening the recording picker"
    );
    // mutter backs the picker's surfaces with black where they aren't
    // opaque, so on GNOME the picker shows a still instead of the live
    // desktop
    let stills = if compositor == Compositor::Gnome {
      Some(capturer.capture_outputs(yip_capture::OutputRequest {
        outputs: &outputs,
        delivery: yip_capture::OutputDelivery::Cpu,
        include_cursor: false,
      })?)
    } else {
      None
    };
    match pick_recording_area(&capturer, &outputs, stills, toplevels, &warmed, *space)? {
      None => bail!("selection cancelled, nothing written"),
      Some(PickedArea::Region(output, crop)) => {
        tracing::debug!(output = ?output.name, ?crop, "picked a region");
        Setup::Output(output, Area::Whole, Some(crop))
      }
      Some(PickedArea::Window {
        handle,
        output,
        rect,
      }) => {
        tracing::debug!(?handle, output = ?output.name, ?rect, "picked a window");
        Setup::Window(handle, output, rect)
      }
    }
  } else {
    let resolved = resolve_target(&target, &outputs, compositor)?;
    tracing::debug!(output = ?resolved.output.name, "resolved the target output");
    Setup::Output(resolved.output, resolved.area, None)
  };
  let query = gpu::dmabuf_modifier_query(&warmed);
  // chrome geometry works in the physical space of the output the
  // chrome sits on, which for windows is not the capture buffer
  let (video, crop, ui_mode, output) = match setup {
    Setup::Output(output, area, picked_crop) => {
      let feed = capturer.open_output_feed(&output, &query, !rec.no_cursor)?;
      let video = Video::open(feed, &warmed, fps)?;
      let (screen_w, screen_h) = video.size();
      let crop = match picked_crop {
        Some(c) => Some(c),
        None => area_crop(&area, &output, &outputs, screen_w, screen_h)?,
      };
      // a ring + panel around a sub-monitor region, or a transient
      // countdown overlay when the whole monitor records (no
      // outside space, persistent chrome would land in the frames)
      let ui_mode = match crop {
        Some(c) if !is_whole_output(c, screen_w, screen_h) => ui::UiMode::Region { crop: c },
        _ => ui::UiMode::Fullscreen,
      };
      let crop = crop.or_else(|| even_crop(screen_w, screen_h));
      (video, crop, ui_mode, output)
    }
    Setup::Window(handle, output, rect) => {
      let feed = capturer.open_window_feed(&handle, &query, !rec.no_cursor)?;
      let video = Video::open(feed, &warmed, fps)?;
      let (w, h) = video.size();
      let crop = even_crop(w, h);
      // chrome around the window's rect at pick time, following it where
      // the compositor reports window geometry
      (video, crop, ui::UiMode::Window { rect, handle }, output)
    }
  };
  let (width, height) = crop.map_or_else(|| video.size(), |c| (c.w, c.h));
  let (source_w, source_h) = video.size();
  tracing::debug!(
    source_w,
    source_h,
    ?crop,
    width,
    height,
    "recording geometry"
  );

  session::announce(&output, width, height, fps, codec);
  session::install_stop_handler()?;

  let primary = outputs
    .iter()
    .position(|o| o.id == output.id)
    .expect("the recorded output was picked from this list");
  let mut chrome = ui::spawn(ui::UiSpec {
    compositor,
    outputs,
    primary,
    mode: ui_mode,
    countdown: rec.countdown,
  });

  session::countdown(rec.countdown, &chrome.control, &session::STOP)?;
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
    &session::STOP,
    audio_capture,
  );

  // chrome teardown after the recording finalizes (run_recording owns the
  // encoder thread and writes the trailer before returning)
  chrome.shutdown();
  result
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn odd_output_cropped_to_even_is_whole() {
    let whole = Crop {
      x: 0,
      y: 0,
      w: 1278,
      h: 718,
    };
    assert!(is_whole_output(whole, 1279, 719));
    assert!(!is_whole_output(Crop { w: 640, ..whole }, 1279, 719));
  }

  #[test]
  fn window_off_the_left_edge_records_only_its_visible_part() {
    let o = OutputInfo {
      id: 0,
      name: None,
      logical_x: 0,
      logical_y: 0,
      logical_width: 1920,
      logical_height: 1080,
      physical_width: 1920,
      physical_height: 1080,
    };
    let sel = yip_capture::Rect::from_xywh(-100.0, 200.0, 800.0, 600.0);
    let crop = picked_region_crop(sel, &o).unwrap();
    assert_eq!((crop.x, crop.y, crop.w, crop.h), (0, 200, 700, 600));
  }

  #[test]
  fn region_past_i32_range_fits_no_monitor() {
    let outputs = [OutputInfo {
      id: 0,
      name: None,
      logical_x: 0,
      logical_y: 0,
      logical_width: 1920,
      logical_height: 1080,
      physical_width: 1920,
      physical_height: 1080,
    }];
    let r = yip_capture::Region {
      x: 2_147_483_000,
      y: 0,
      w: 1000,
      h: 1,
    };
    for target in [RecTarget::Region(r.clone()), RecTarget::RegionPhysical(r)] {
      assert!(resolve_target(&target, &outputs, Compositor::Other).is_err());
    }
  }
}
