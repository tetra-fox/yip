//! capture orchestrator. walks a [`CapturePlan`] (built by [`crate::plan`])
//! once, drives the backend and the gpu stitch, and lands the resulting
//! pixels in an [`OutputSink`]. the sink is the only thing that differs
//! between the in-memory `Picture` path (clipboard) and the streaming PNG
//! path (file/stdout): each plan branch hands the sink either a finished
//! `Picture` or a `StitchCtx` + rect, and the sink decides whether to
//! buffer rgba or stream PNG strips. routing decisions live in
//! [`crate::plan`]; this module never re-derives them

use anyhow::{Context, Result, anyhow, bail};

use crate::capture::{
    Capturer, OutputCapture, OutputDelivery, OutputInfo, OutputRequest, OutputSource,
};
use crate::cli::{Cli, Region};
use crate::gpu::{Prewarmed, dmabuf_modifier_query};
use crate::plan::CapturePlan;
use crate::stitch::{Stitch, StitchCtx, create_stitch, gpu_stitch, gpu_stitch_to_png};

/// where a request's pixels go, and the only thing that differs between the
/// clipboard path (buffer rgba in memory) and the file/stdout path (stream
/// PNG strips). each plan branch feeds the sink through one of two entry
/// points: [`OutputSink::take_picture`] for a finished CPU frame (the shm
/// paths) or [`OutputSink::stitch`] for a gpu stitch the sink can render
/// straight to PNG without the full-rgba allocation
pub enum OutputSink<W: std::io::Write> {
    /// collect a `Picture` in memory. clipboard needs raw rgba, and non-PNG
    /// encoders work on a single buffer, so they take this path
    Buffer,
    /// encode PNG straight into `writer`. on the stitch branch this skips
    /// the full-rgba allocation; tiles stream into a strip buffer while
    /// mtpng's workers compress the previous strip
    StreamPng {
        writer: W,
        compression: crate::cli::Compression,
    },
}

/// what a completed `produce` call yields. `Picture` carries rgba for the
/// clipboard / buffered-encoder path; `Streamed` means the PNG already went
/// to the sink's writer and only the dimensions come back
pub enum Produced {
    Picture(crate::image::Picture),
    Streamed { width: u32, height: u32 },
}

impl Produced {
    pub const fn dims(&self) -> (u32, u32) {
        match self {
            Self::Picture(p) => (p.width, p.height),
            Self::Streamed { width, height } => (*width, *height),
        }
    }
}

impl<W: std::io::Write> OutputSink<W> {
    /// land an already-decoded CPU frame. buffers it or PNG-encodes it
    /// depending on the variant
    fn take_picture(self, picture: crate::image::Picture) -> Result<Produced> {
        match self {
            Self::Buffer => Ok(Produced::Picture(picture)),
            Self::StreamPng {
                mut writer,
                compression,
            } => {
                crate::image::write_png(&picture, compression, &mut writer)?;
                Ok(Produced::Streamed {
                    width: picture.width,
                    height: picture.height,
                })
            }
        }
    }

    /// render a gpu stitch of the rect `(corner_a, corner_b)` (logical
    /// coords). `Buffer` reads the rgba back into a `Picture`; `StreamPng`
    /// streams PNG strips off the gpu. `Ok(None)` when the rect produced no
    /// pixels (an empty intersection), which the caller turns into an error
    fn stitch(
        self,
        ctx: &StitchCtx<'_>,
        corner_a: (f64, f64),
        corner_b: (f64, f64),
    ) -> Result<Option<Produced>> {
        match self {
            Self::Buffer => Ok(gpu_stitch(ctx, corner_a, corner_b)?.map(Produced::Picture)),
            Self::StreamPng {
                writer,
                compression,
            } => Ok(
                gpu_stitch_to_png(ctx, corner_a, corner_b, compression, writer)?
                    .map(|(width, height)| Produced::Streamed { width, height }),
            ),
        }
    }
}

/// run a request to completion. matches the [`CapturePlan`] once and routes
/// each branch's pixels through `sink`. `Ok(None)` means the picker was
/// cancelled. `warmed` is required for every plan except SingleOutput
/// (which [`CapturePlan::needs_wgpu`] reports false for); SingleOutput
/// still prefers a warmed device when one is present
pub fn produce<W: std::io::Write>(
    cli: &Cli,
    capturer: &mut dyn Capturer,
    warmed: Option<&Prewarmed>,
    outputs: &[OutputInfo],
    plan: CapturePlan,
    sink: OutputSink<W>,
) -> Result<Option<Produced>> {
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
                Some(PickerCapture::Stitch {
                    stitch,
                    corner_a,
                    corner_b,
                }) => sink
                    .stitch(&stitch.stitch_ctx(), corner_a, corner_b)?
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
            let scale = scale.unwrap_or_else(|| OutputCapture::global_scale(&captures));
            let stitch = create_stitch(captures, warmed)?;
            let (a, b) = region_corners(&stitch, &region, scale)?;
            sink.stitch(&stitch.stitch_ctx(), a, b)?
                .ok_or_else(|| anyhow!("stitch returned no pixels"))
                .map(Some)
        }
        CapturePlan::FullDesktop => {
            let warmed = warmed.context("internal: wgpu prewarm required for stitch")?;
            // FullDesktop captures every output, and plan::plan rejected an
            // empty output set, so the captures (and placements) are non-empty
            let captures = capture_for_stitch(cli, capturer, warmed, outputs)?;
            let stitch = create_stitch(captures, warmed)?;
            let (min_x, min_y, max_x, max_y) = OutputCapture::bounding_rect(stitch.placements())
                .expect("FullDesktop implies non-empty placements");
            sink.stitch(&stitch.stitch_ctx(), (min_x, min_y), (max_x, max_y))?
                .ok_or_else(|| anyhow!("stitch returned no pixels"))
                .map(Some)
        }
    }
}

/// dmabuf-preferred capture of `capture_set` for a stitch. the gpu-import
/// request lets the backend hand back zero-copy dmabufs the stitch samples
/// directly, falling back to shm internally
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

/// translate a physical-max-scale region into the logical-coord corners
/// `gpu_stitch` consumes, bailing if the rect misses every placement.
/// `scale` is the physical/logical ratio from the unfiltered output set
fn region_corners(stitch: &Stitch, r: &Region, scale: f64) -> Result<((f64, f64), (f64, f64))> {
    let x0 = r.x as f64 / scale;
    let y0 = r.y as f64 / scale;
    let x1 = x0 + r.w as f64 / scale;
    let y1 = y0 + r.h as f64 / scale;
    let intersects = stitch
        .placements()
        .iter()
        .any(|p| p.logical_intersects(x0, y0, x1, y1));
    if !intersects {
        bail!(
            "region {},{}+{}x{} doesn't intersect any display \
             (coords are physical pixels at the display's max scale; \
             run `yip` with no args to see what's captured)",
            r.x,
            r.y,
            r.w,
            r.h,
        );
    }
    Ok(((x0, y0), (x1, y1)))
}

/// single-output capture through a warmed device: dmabuf-preferred capture
/// of just that output, then a gpu readback of only the selected pixels.
/// beats the shm path's full-output compositor readback + cpu decode. when
/// dmabuf negotiation fails the capture arrives as shm bytes, and a gpu
/// roundtrip would only add work on top of the same decode, so that case
/// takes the cpu crop
fn produce_single_gpu<W: std::io::Write>(
    cli: &Cli,
    capturer: &mut dyn Capturer,
    warmed: &Prewarmed,
    outputs: &[OutputInfo],
    idx: usize,
    crop: Option<Region>,
    sink: OutputSink<W>,
) -> Result<Option<Produced>> {
    let info = outputs.get(idx).with_context(|| {
        format!(
            "display index {idx} requested but only {} output(s) available",
            outputs.len(),
        )
    })?;
    let capture = capture_for_stitch(cli, capturer, warmed, std::slice::from_ref(info))?
        .into_iter()
        .next()
        .expect("one capture per requested output");
    if matches!(capture.source, OutputSource::Shm(_)) {
        let mut picture = capture.into_shm_picture();
        if let Some(crop) = crop {
            picture = crop_picture(picture, &crop);
        }
        return sink.take_picture(picture).map(Some);
    }
    let (ox, oy, ow, oh) = capture.logical_rect();
    let (sx, sy) = capture.physical_per_logical();
    // crop is in the output's capture-buffer pixels; the stitch takes
    // logical coords, so divide by the per-axis scale and offset by the
    // monitor's origin. intended_output multiplies back by the same
    // scale, so the readback dims land on the crop's exact pixel counts
    let (a, b) = match &crop {
        None => ((ox, oy), (ox + ow, oy + oh)),
        Some(c) => (
            (ox + c.x as f64 / sx, oy + c.y as f64 / sy),
            (
                ox + (c.x as f64 + c.w as f64) / sx,
                oy + (c.y as f64 + c.h as f64) / sy,
            ),
        ),
    };
    let stitch = create_stitch(vec![capture], warmed)?;
    sink.stitch(&stitch.stitch_ctx(), a, b)?
        .ok_or_else(|| anyhow!("stitch returned no pixels"))
        .map(Some)
}

/// single-display fast path. shm decode of just `idx`, no wgpu. the planner
/// only emits `SingleOutput` when the bytes can come straight off shm, so
/// this requests `OutputDelivery::Cpu` and unwraps the one frame
fn produce_single_display(
    idx: usize,
    include_cursor: bool,
    capturer: &mut dyn Capturer,
    outputs: &[OutputInfo],
) -> Result<crate::image::Picture> {
    let info = outputs.get(idx).with_context(|| {
        format!(
            "display index {idx} requested but only {} output(s) available",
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

/// crop `picture` to `crop` (in picture-pixel coords), returning a new
/// Picture whose rgba is the contiguous sub-rect. crop is clamped to the
/// picture's bounds so an off-by-one round from the planner's f64->i32
/// conversion can't index past the buffer
fn crop_picture(picture: crate::image::Picture, crop: &Region) -> crate::image::Picture {
    let src_w = picture.width as i32;
    let src_h = picture.height as i32;
    let x0 = crop.x.clamp(0, src_w);
    let y0 = crop.y.clamp(0, src_h);
    let x1 = (crop.x + crop.w as i32).clamp(0, src_w);
    let y1 = (crop.y + crop.h as i32).clamp(0, src_h);
    let out_w = (x1 - x0) as usize;
    let out_h = (y1 - y0) as usize;
    let src_stride = picture.width as usize * 4;
    let dst_stride = out_w * 4;
    let mut rgba = vec![0u8; out_h * dst_stride];
    for row in 0..out_h {
        let src_row = (y0 as usize + row) * src_stride + x0 as usize * 4;
        let dst_row = row * dst_stride;
        rgba[dst_row..dst_row + dst_stride]
            .copy_from_slice(&picture.rgba[src_row..src_row + dst_stride]);
    }
    crate::image::Picture {
        rgba,
        width: out_w as u32,
        height: out_h as u32,
    }
}

/// what `run_picker` produces. `Toplevel` carries the window's own buffer
/// (dmabuf where the compositor + driver allowed it, shm otherwise);
/// `Stitch` carries the assembled desktop capture plus the rect, for the
/// sink to render
enum PickerCapture {
    Toplevel(OutputCapture),
    Stitch {
        stitch: Stitch,
        corner_a: (f64, f64),
        corner_b: (f64, f64),
    },
}

/// land a toplevel capture: shm frames go straight to the sink, dmabuf
/// frames import + read back through a single-placement stitch. the
/// capture sits at the origin with logical == physical, so full-rect
/// corners read back exactly the buffer pixels
fn produce_toplevel<W: std::io::Write>(
    capture: OutputCapture,
    warmed: &Prewarmed,
    sink: OutputSink<W>,
) -> Result<Option<Produced>> {
    if matches!(capture.source, OutputSource::Shm(_)) {
        return sink.take_picture(capture.into_shm_picture()).map(Some);
    }
    let (w, h) = capture.physical_size;
    let stitch = create_stitch(vec![capture], warmed)?;
    sink.stitch(
        &stitch.stitch_ctx(),
        (0.0, 0.0),
        (f64::from(w), f64::from(h)),
    )?
    .ok_or_else(|| anyhow!("stitch returned no pixels"))
    .map(Some)
}

/// the picker branch. enumerates toplevels first so the picker can match
/// window-mode rects to wayland identifiers, then drives the picker.
/// returns `None` on user cancel. on a window-mode selection with a known
/// identifier, asks the capturer for the toplevel's own buffer; on any
/// failure returns the `Stitch` variant so the caller falls back to
/// stitching the rect from the desktop capture
fn run_picker(
    cli: &Cli,
    capturer: &mut dyn Capturer,
    warmed: &Prewarmed,
    outputs: &[OutputInfo],
    initial_mode: crate::picker::InitialMode,
) -> Result<Option<PickerCapture>> {
    let captures = capture_for_stitch(cli, capturer, warmed, outputs)?;
    let toplevels = capturer.enumerate_toplevels();
    let Some(picked) = crate::picker::pick(
        captures,
        warmed,
        cli.picker_space,
        initial_mode,
        toplevels,
        crate::picker::PresentationMode::Screenshot,
    )?
    else {
        return Ok(None);
    };
    tracing::debug!(
        corner_a = ?picked.corner_a,
        corner_b = ?picked.corner_b,
        handles = ?picked.handles,
        "picker returned",
    );
    if !picked.handles.is_empty() {
        let modifier_query = dmabuf_modifier_query(warmed);
        match capturer.capture_toplevel(
            &picked.handles,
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
                    handles = ?picked.handles,
                    "toplevel capture failed ({e:#}); falling back to crop-from-desktop",
                );
            }
        }
    }
    Ok(Some(PickerCapture::Stitch {
        stitch: picked.stitch,
        corner_a: picked.corner_a,
        corner_b: picked.corner_b,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::Region;

    fn region(x: i32, y: i32, w: u32, h: u32) -> Region {
        Region { x, y, w, h }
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
        let pic = crate::image::Picture {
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
