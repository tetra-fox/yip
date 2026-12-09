//! capture orchestrator that walks a [`CapturePlan`] into a [`Sink`]
//!
//! walks the plan (built by [`crate::plan`]) once, drives the backend and
//! the gpu stitch, and lands the resulting pixels in the sink. the sink is
//! the only thing that differs between the in-memory `Picture` path
//! (clipboard) and the streaming PNG path (file/stdout): each plan branch
//! hands the sink either a finished `Picture` or a `StitchCtx` + rect, and
//! the sink decides whether to buffer rgba or stream PNG strips. routing
//! decisions live in [`crate::plan`]. this module never re-derives them

use anyhow::{Context, Result, anyhow};

use crate::cli::Cli;
use crate::plan::CapturePlan;
use yip_capture::{
  Capturer, OutputCapture, OutputDelivery, OutputInfo, OutputRequest, OutputSource, Picture, Rect,
  Region,
};
use yip_render::gpu::{Prewarmed, dmabuf_modifier_query};
use yip_render::output::{Destination, OutputWriter};
use yip_render::png::Compression;
use yip_render::stitch::{Stitch, StitchCtx, create_stitch, gpu_stitch, gpu_stitch_to_png};

/// destination a request's pixels go to
///
/// each plan branch feeds the sink through one of two entry points:
/// [`Sink::take_picture`] for a finished CPU frame (the shm paths) or
/// [`Sink::stitch`] for a gpu stitch the sink can render straight to PNG
/// without the full-rgba allocation
pub(crate) trait Sink {
  /// what a finished request yields
  type Output;

  /// land an already-decoded CPU frame
  fn take_picture(self, picture: Picture) -> Result<Self::Output>;

  /// renders a gpu stitch of the logical rect `rect`
  ///
  /// `Ok(None)` when the rect produced no pixels (an empty intersection),
  /// which the caller turns into an error
  fn stitch(self, ctx: &StitchCtx<'_>, rect: Rect) -> Result<Option<Self::Output>>;
}

/// sink that collects a [`Picture`] in memory
///
/// the clipboard needs raw rgba, so `-c` and the daemon's IPC payload take
/// this path
pub(crate) struct BufferSink;

impl Sink for BufferSink {
  type Output = Picture;

  fn take_picture(self, picture: Picture) -> Result<Picture> {
    Ok(picture)
  }

  fn stitch(self, ctx: &StitchCtx<'_>, rect: Rect) -> Result<Option<Picture>> {
    gpu_stitch(ctx, rect)
  }
}

/// sink that encodes PNG straight into `dest`
///
/// yields the encoded image, not yet committed. on the stitch branch this
/// skips the full-rgba allocation: tiles stream into a strip buffer while
/// mtpng's workers compress the previous strip
///
/// `dest` is opened when encoding starts: after the capture on the
/// picture branch, and after the rect passes its intersection and memory
/// checks on the stitch branch. the caller commits once [`produce`] returns,
/// so a cancelled picker, a failed capture or encode, or a gpu fault leaves
/// an existing file untouched
pub(crate) struct PngSink<'a> {
  pub dest: &'a Destination,
  pub compression: Compression,
}

/// a PNG written through [`PngSink`], waiting for its commit
pub(crate) struct Encoded {
  pub width: u32,
  pub height: u32,
  pub file: OutputWriter,
}

impl Sink for PngSink<'_> {
  type Output = Encoded;

  fn take_picture(self, picture: Picture) -> Result<Encoded> {
    let file = yip_render::png::write_png(&picture, self.compression, self.dest.open()?)?;
    Ok(Encoded {
      width: picture.width,
      height: picture.height,
      file,
    })
  }

  fn stitch(self, ctx: &StitchCtx<'_>, rect: Rect) -> Result<Option<Encoded>> {
    let written = gpu_stitch_to_png(ctx, rect, self.compression, || self.dest.open())?;
    Ok(written.map(|((width, height), file)| Encoded {
      width,
      height,
      file,
    }))
  }
}

/// runs a request to completion through `sink`
///
/// matches the [`CapturePlan`] once and routes each branch's pixels through
/// `sink`. `Ok(None)` means the picker was cancelled. `warmed` is required
/// for every plan except SingleOutput (which [`CapturePlan::needs_wgpu`]
/// reports false for). SingleOutput still prefers a warmed device when one
/// is present
pub(crate) fn produce<S: Sink>(
  cli: &Cli,
  capturer: &mut dyn Capturer,
  warmed: Option<&Prewarmed>,
  outputs: &[OutputInfo],
  plan: CapturePlan,
  sink: S,
) -> Result<Option<S::Output>> {
  let produced = produce_plan(cli, capturer, warmed, outputs, plan, sink);
  // a gpu fault is the cause of whatever the plan returned after it, and
  // pixels rendered past one can't be trusted
  if let Some(warmed) = warmed
    && let Err(fault) = warmed.check()
  {
    if let Err(e) = &produced {
      tracing::debug!("after the gpu fault: {e:#}");
    }
    return Err(fault);
  }
  produced
}

fn produce_plan<S: Sink>(
  cli: &Cli,
  capturer: &mut dyn Capturer,
  warmed: Option<&Prewarmed>,
  outputs: &[OutputInfo],
  plan: CapturePlan,
  sink: S,
) -> Result<Option<S::Output>> {
  tracing::debug!(?plan, "capture plan");
  match plan {
    CapturePlan::SingleOutput { idx, crop } => {
      // a warmed device (daemon) captures zerocopy and reads back
      // only the selected pixels. the one-shot never has one here
      // (needs_wgpu is false, so it skips the prewarm) and decodes
      // the shm frame instead
      if let Some(warmed) = warmed {
        return produce_single_gpu(cli, capturer, warmed, outputs, idx, crop, sink);
      }
      let mut picture = produce_single_display(idx, cli.include_cursor, capturer, outputs)?;
      if let Some(crop) = crop {
        picture = crop_picture(picture, &crop);
      }
      sink.take_picture(picture).map(Some)
    }
    CapturePlan::Picker { initial_mode } => {
      let warmed = warmed.context("internal: wgpu prewarm required for picker")?;
      match run_picker(cli, capturer, warmed, outputs, initial_mode)? {
        None => Ok(None),
        Some(PickerCapture::Toplevel(cap)) => produce_toplevel(cap, warmed, sink),
        Some(PickerCapture::Stitch { stitch, rect }) => sink
          .stitch(&stitch.stitch_ctx(), rect)?
          .ok_or_else(|| anyhow!("stitch returned no pixels"))
          .map(Some),
      }
    }
    CapturePlan::RegionStitch {
      region,
      capture_set,
      scale,
    } => {
      let warmed = warmed.context("internal: wgpu prewarm required for stitch")?;
      let captures = capture_for_stitch(cli, capturer, warmed, &capture_set)?;
      // missing mode info -> fall back to the captures' own global_scale
      let scale = scale.unwrap_or_else(|| {
        let scale = OutputCapture::global_scale(&captures);
        tracing::debug!(scale, "region scale taken from the captures");
        scale
      });
      let stitch = create_stitch(captures, warmed)?;
      let rect = region_rect(&stitch, &region, scale)?;
      sink
        .stitch(&stitch.stitch_ctx(), rect)?
        .ok_or_else(|| anyhow!("stitch returned no pixels"))
        .map(Some)
    }
    CapturePlan::FullDesktop => {
      let warmed = warmed.context("internal: wgpu prewarm required for stitch")?;
      // FullDesktop captures every output, and plan::plan rejected an
      // empty output set, so the captures (and placements) are non-empty
      let captures = capture_for_stitch(cli, capturer, warmed, outputs)?;
      let stitch = create_stitch(captures, warmed)?;
      let rect = OutputCapture::bounding_rect(stitch.placements())
        .expect("FullDesktop implies non-empty placements");
      sink
        .stitch(&stitch.stitch_ctx(), rect)?
        .ok_or_else(|| anyhow!("stitch returned no pixels"))
        .map(Some)
    }
  }
}

/// captures `capture_set` for a stitch, preferring dmabufs
///
/// the gpu-import request lets the backend hand back zero-copy dmabufs the
/// stitch samples directly, falling back to shm internally
fn capture_for_stitch(
  cli: &Cli,
  capturer: &mut dyn Capturer,
  warmed: &Prewarmed,
  capture_set: &[OutputInfo],
) -> Result<Vec<OutputCapture>> {
  let modifier_query = dmabuf_modifier_query(warmed);
  capturer.capture_outputs(OutputRequest {
    outputs: capture_set,
    delivery: OutputDelivery::GpuPreferred(&modifier_query),
    include_cursor: cli.include_cursor,
  })
}

/// converts a physical region into the logical rect to stitch
///
/// translates a physical-max-scale region into the logical rect
/// `gpu_stitch` consumes, bailing if the rect misses every placement.
/// `scale` is the physical/logical ratio from the unfiltered output set
fn region_rect(stitch: &Stitch, r: &Region, scale: f64) -> Result<Rect> {
  let rect = Rect::from_xywh(
    r.x as f64 / scale,
    r.y as f64 / scale,
    r.w as f64 / scale,
    r.h as f64 / scale,
  );
  let intersects = stitch
    .placements()
    .iter()
    .any(|p| p.logical_rect().intersects(&rect));
  if !intersects {
    return Err(crate::plan::off_desktop(r));
  }
  tracing::debug!(?rect, scale, "region rect in logical coords");
  Ok(rect)
}

/// captures one output and reads back the selection on the gpu
///
/// single-output capture through a warmed device: dmabuf-preferred capture
/// of just that output, then a gpu readback of only the selected pixels.
/// beats the shm path's full-output compositor readback + cpu decode. when
/// dmabuf negotiation fails the capture arrives as shm bytes, and a gpu
/// roundtrip would only add work on top of the same decode, so that case
/// takes the cpu crop
fn produce_single_gpu<S: Sink>(
  cli: &Cli,
  capturer: &mut dyn Capturer,
  warmed: &Prewarmed,
  outputs: &[OutputInfo],
  idx: usize,
  crop: Option<Region>,
  sink: S,
) -> Result<Option<S::Output>> {
  let info = outputs.get(idx).with_context(|| {
    format!(
      "display index {idx} requested but only {} displays available",
      outputs.len(),
    )
  })?;
  let capture = capture_for_stitch(cli, capturer, warmed, std::slice::from_ref(info))?
    .into_iter()
    .next()
    .expect("one capture per requested output");
  if matches!(capture.source, OutputSource::Shm(_)) {
    tracing::debug!(output = ?info.name, "single output arrived as shm, cropping on the cpu");
    let mut picture = capture.into_shm_picture();
    if let Some(crop) = crop {
      picture = crop_picture(picture, &crop);
    }
    return sink.take_picture(picture).map(Some);
  }
  let mon = capture.logical_rect();
  let (sx, sy) = capture.physical_per_logical();
  // crop is in the output's capture-buffer pixels. the stitch takes
  // logical coords, so divide by the per-axis scale and offset by the
  // monitor's origin. intended_output multiplies back by the same
  // scale, so the readback dims land on the crop's exact pixel counts
  let rect = match &crop {
    None => mon,
    Some(c) => Rect {
      min_x: mon.min_x + c.x as f64 / sx,
      min_y: mon.min_y + c.y as f64 / sy,
      max_x: mon.min_x + (c.x as f64 + c.w as f64) / sx,
      max_y: mon.min_y + (c.y as f64 + c.h as f64) / sy,
    },
  };
  let stitch = create_stitch(vec![capture], warmed)?;
  sink
    .stitch(&stitch.stitch_ctx(), rect)?
    .ok_or_else(|| anyhow!("stitch returned no pixels"))
    .map(Some)
}

/// captures one display through shm, without wgpu
///
/// the single-display fast path: shm decode of just `idx`. the planner only
/// emits `SingleOutput` when the bytes can come straight off shm, so this
/// requests `OutputDelivery::Cpu` and unwraps the one frame
fn produce_single_display(
  idx: usize,
  include_cursor: bool,
  capturer: &mut dyn Capturer,
  outputs: &[OutputInfo],
) -> Result<Picture> {
  let info = outputs.get(idx).with_context(|| {
    format!(
      "display index {idx} requested but only {} displays available",
      outputs.len(),
    )
  })?;
  let capture = capturer
    .capture_outputs(OutputRequest {
      outputs: std::slice::from_ref(info),
      delivery: OutputDelivery::Cpu,
      include_cursor,
    })?
    .into_iter()
    .next()
    .expect("Cpu delivery returns one capture per requested output");
  Ok(capture.into_shm_picture())
}

/// crops `picture` to `crop`, clamped to its bounds
///
/// `crop` is in picture-pixel coords. returns a new Picture whose rgba is
/// the contiguous sub-rect. the clamp means an off-by-one round from the
/// planner's f64->i32 conversion can't index past the buffer
fn crop_picture(picture: Picture, crop: &Region) -> Picture {
  let src_w = picture.width as i32;
  let src_h = picture.height as i32;
  let x0 = crop.x.clamp(0, src_w);
  let y0 = crop.y.clamp(0, src_h);
  let x1 = (crop.x + crop.w as i32).clamp(0, src_w);
  let y1 = (crop.y + crop.h as i32).clamp(0, src_h);
  let out_w = (x1 - x0) as usize;
  let out_h = (y1 - y0) as usize;
  if (out_w, out_h) != (crop.w as usize, crop.h as usize) {
    tracing::debug!(?crop, out_w, out_h, "crop clamped to the picture");
  }
  let src_stride = picture.width as usize * 4;
  let dst_stride = out_w * 4;
  let mut rgba = vec![0u8; out_h * dst_stride];
  for row in 0..out_h {
    let src_row = (y0 as usize + row) * src_stride + x0 as usize * 4;
    let dst_row = row * dst_stride;
    rgba[dst_row..dst_row + dst_stride]
      .copy_from_slice(&picture.rgba[src_row..src_row + dst_stride]);
  }
  Picture {
    rgba,
    width: out_w as u32,
    height: out_h as u32,
  }
}

/// what `run_picker` produces
///
/// `Toplevel` carries the window's own buffer (dmabuf where the compositor
/// and driver allowed it, shm otherwise). `Stitch` carries the assembled
/// desktop capture plus the rect, for the sink to render
enum PickerCapture {
  Toplevel(OutputCapture),
  Stitch { stitch: Stitch, rect: Rect },
}

/// lands a toplevel capture in the sink
///
/// shm frames go straight to the sink, dmabuf frames import + read back
/// through a single-placement stitch. the capture sits at the origin with
/// logical == physical, so the full rect reads back exactly the buffer
/// pixels
fn produce_toplevel<S: Sink>(
  capture: OutputCapture,
  warmed: &Prewarmed,
  sink: S,
) -> Result<Option<S::Output>> {
  if matches!(capture.source, OutputSource::Shm(_)) {
    return sink.take_picture(capture.into_shm_picture()).map(Some);
  }
  let (w, h) = capture.physical_size;
  let stitch = create_stitch(vec![capture], warmed)?;
  sink
    .stitch(
      &stitch.stitch_ctx(),
      Rect::from_xywh(0.0, 0.0, f64::from(w), f64::from(h)),
    )?
    .ok_or_else(|| anyhow!("stitch returned no pixels"))
    .map(Some)
}

/// runs the interactive picker and captures its selection
///
/// the picker branch. enumerates toplevels first so the picker can match
/// window-mode rects to wayland identifiers, then drives the picker.
/// returns `None` on user cancel. on a window-mode selection with a known
/// identifier, asks the capturer for the toplevel's own buffer. on any
/// failure, returns the `Stitch` variant so the caller falls back to
/// stitching the rect from the desktop capture
fn run_picker(
  cli: &Cli,
  capturer: &mut dyn Capturer,
  warmed: &Prewarmed,
  outputs: &[OutputInfo],
  initial_mode: yip_render::picker::InitialMode,
) -> Result<Option<PickerCapture>> {
  let captures = capture_for_stitch(cli, capturer, warmed, outputs)?;
  let toplevels = capturer.enumerate_toplevels();
  let Some(picked) = yip_render::picker::pick(
    captures,
    warmed,
    cli.picker_space,
    initial_mode,
    toplevels,
    yip_render::picker::Scene::Screenshot,
  )?
  else {
    return Ok(None);
  };
  tracing::debug!(
      rect = ?picked.rect,
      handle = ?picked.handle,
      "picker returned",
  );
  if let Some(handle) = &picked.handle {
    let modifier_query = dmabuf_modifier_query(warmed);
    match capturer.capture_toplevel(
      handle,
      OutputDelivery::GpuPreferred(&modifier_query),
      cli.include_cursor,
    ) {
      Ok(cap) => {
        tracing::debug!(
          width = cap.physical_size.0,
          height = cap.physical_size.1,
          dmabuf = !matches!(cap.source, OutputSource::Shm(_)),
          "toplevel capture succeeded",
        );
        return Ok(Some(PickerCapture::Toplevel(cap)));
      }
      Err(e) => {
        tracing::warn!(
          ?handle,
          "toplevel capture failed, cropping from the desktop capture: {e:#}",
        );
      }
    }
  }
  Ok(Some(PickerCapture::Stitch {
    stitch: picked.stitch,
    rect: picked.rect,
  }))
}

#[cfg(test)]
mod tests {
  use super::*;
  use anyhow::bail;

  fn region(x: i32, y: i32, w: u32, h: u32) -> Region {
    Region { x, y, w, h }
  }

  /// backend whose every capture fails
  ///
  /// stands in for a compositor that refuses the frame
  struct FailingCapturer;

  impl Capturer for FailingCapturer {
    fn ready_outputs(&mut self) -> Result<Vec<OutputInfo>> {
      Ok(Vec::new())
    }

    fn capture_outputs(&mut self, _: OutputRequest<'_>) -> Result<Vec<OutputCapture>> {
      bail!("compositor refused the frame")
    }

    fn enumerate_toplevels(&mut self) -> Vec<yip_capture::ToplevelInfo> {
      Vec::new()
    }

    fn capture_toplevel(
      &mut self,
      _: &yip_capture::WindowHandle,
      _: OutputDelivery<'_>,
      _: bool,
    ) -> Result<OutputCapture> {
      bail!("compositor refused the frame")
    }
  }

  #[test]
  fn failed_capture_leaves_existing_file() {
    let dir = std::env::temp_dir().join(format!("yip-pipeline-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("shot.png");
    std::fs::write(&path, b"earlier screenshot").unwrap();
    let output = OutputInfo {
      id: 0,
      name: Some(String::from("DP-1")),
      logical_x: 0,
      logical_y: 0,
      logical_width: 1920,
      logical_height: 1080,
      physical_width: 1920,
      physical_height: 1080,
    };
    let dest = Destination::File(path.clone());
    let result = produce(
      &Cli::for_test(),
      &mut FailingCapturer,
      None,
      &[output],
      CapturePlan::SingleOutput { idx: 0, crop: None },
      PngSink {
        dest: &dest,
        compression: Compression::Fast,
      },
    );
    let contents = std::fs::read(&path).unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
    assert!(result.is_err());
    assert_eq!(contents, b"earlier screenshot");
  }

  #[test]
  fn crop_picture_extracts_subrect() {
    // build a 4x4 RGBA where pixel (x,y) is (x,y,0,255) so we can assert
    // the right cells after cropping
    let w = 4u32;
    let h = 4u32;
    let mut rgba = vec![0u8; (w * h * 4) as usize];
    for y in 0..h {
      for x in 0..w {
        let i = ((y * w + x) * 4) as usize;
        rgba[i] = x as u8;
        rgba[i + 1] = y as u8;
        rgba[i + 3] = 255;
      }
    }
    let pic = Picture {
      rgba,
      width: w,
      height: h,
    };
    let out = crop_picture(pic, &region(1, 1, 2, 2));
    assert_eq!((out.width, out.height), (2, 2));
    // (1,1), (2,1), (1,2), (2,2)
    assert_eq!(out.rgba[0..4], [1, 1, 0, 255]);
    assert_eq!(out.rgba[4..8], [2, 1, 0, 255]);
    assert_eq!(out.rgba[8..12], [1, 2, 0, 255]);
    assert_eq!(out.rgba[12..16], [2, 2, 0, 255]);
  }
}
