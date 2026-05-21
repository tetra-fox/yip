//! top-level capture pipeline. dispatches between the picker, full-desktop
//! stitch, explicit-region stitch, and the `-d X` shm fast path, and feeds
//! the resulting pixels to one of two consumers: an in-memory `Picture`
//! (clipboard path) or a streaming PNG writer (file/stdout path)

use anyhow::{Context, Result, anyhow, bail};

use crate::capture::{Capturer, OutputCapture, OutputInfo};
use crate::cli::{Cli, CoordinateSpace, Region};
use crate::gpu::{Prewarmed, dmabuf_modifier_query};
use crate::image::Picture;
use crate::picker::stitch::{Stitch, create_stitch, gpu_stitch, gpu_stitch_to_png};

/// project a rect from the logical coordinate space (compositor units,
/// what `-r` and slurp/grim/wayshot use) into the physical max-scale
/// space (what the pipeline operates in). conversion is uniform: every
/// component multiplied by `scale`. assumes the output set has a single
/// global scale -- callers in heterogeneous-scale setups should reject
/// `-r` and require `-R` instead
fn logical_to_physical(r: &Region, scale: f64) -> Region {
    Region {
        x: (r.x as f64 * scale).round() as i32,
        y: (r.y as f64 * scale).round() as i32,
        w: ((r.w as f64 * scale).round() as u32).max(1),
        h: ((r.h as f64 * scale).round() as u32).max(1),
    }
}

/// fold whichever region flag the user passed into `cli.region` in the
/// physical coordinate space, and set `picker_space` to whichever space
/// the interactive flag asked for. pipeline code downstream only sees
/// physical-space rects and doesn't need to branch on the source flag.
///
/// must be called once per request, after `Capturer::ready_outputs()`
/// returns. consumes `cli.region_physical` so the daemon's per-request
/// re-normalization is idempotent across follow-up calls
pub fn normalize_region(cli: &mut Cli, outputs: &[OutputInfo]) -> Result<()> {
    cli.picker_space = if cli.interactive_physical {
        CoordinateSpace::Physical
    } else {
        CoordinateSpace::Logical
    };
    if let Some(rp) = cli.region_physical.take() {
        cli.region = Some(rp);
        return Ok(());
    }
    if let Some(logical) = &cli.region {
        let scale = OutputCapture::info_global_scale(outputs).context(
            "-r needs a uniform display scale across all outputs; use -R \
             (physical coords) on mixed-scale setups",
        )?;
        cli.region = Some(logical_to_physical(logical, scale));
    }
    Ok(())
}

/// "screenshot of everything" (bare `yip`, no flags): bounding box in
/// logical coords across every display, scaled by the highest
/// physical/logical ratio. gaps between monitors fill opaque black.
/// `on_stitch` runs against the assembled `Stitch` and bounding corners
pub fn capture_full<F, T>(
    captures: Vec<OutputCapture>,
    warmed: &Prewarmed,
    on_stitch: F,
) -> Result<T>
where
    F: FnOnce(&Stitch, (f64, f64), (f64, f64)) -> Result<T>,
{
    if captures.is_empty() {
        bail!("no captures supplied to capture_full");
    }
    let stitch = create_stitch(captures, warmed)?;
    let (min_x, min_y, max_x, max_y) = OutputCapture::bounding_rect(stitch.placements())
        .expect("non-empty placements (checked above)");
    on_stitch(&stitch, (min_x, min_y), (max_x, max_y))
}

/// stitch a rect (in *physical* pixels, matching the picker tooltip
/// and saved PNG dims). may cross monitors. gaps fill opaque black.
/// `Err` if the rect doesn't intersect any placement supplied.
///
/// `scale` is the physical/logical ratio used to translate the region
/// into logical coords. caller passes the global scale derived from the
/// *original* (unfiltered) output set so the conversion stays consistent
/// when `captures` has been pre-filtered to only intersecting outputs
pub fn capture_region<F, T>(
    captures: Vec<OutputCapture>,
    warmed: &Prewarmed,
    r: &Region,
    scale: f64,
    on_stitch: F,
) -> Result<T>
where
    F: FnOnce(&Stitch, (f64, f64), (f64, f64)) -> Result<T>,
{
    if captures.is_empty() {
        bail!("no captures supplied to capture_region");
    }
    let stitch = create_stitch(captures, warmed)?;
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
    on_stitch(&stitch, (x0, y0), (x1, y1))
}

/// single-display fast path. shm decode of just `idx`, no wgpu. returns
/// the cached shm Picture if a hint pre-capture already produced one,
/// else captures fresh
fn produce_single_display(
    idx: usize,
    include_cursor: bool,
    capturer: &mut dyn Capturer,
    outputs: &[OutputInfo],
    cached: Option<Vec<OutputCapture>>,
) -> Result<Picture> {
    let info = outputs.get(idx).with_context(|| {
        format!(
            "display index {idx} requested but only {} output(s) available",
            outputs.len(),
        )
    })?;
    let cached_shm = cached
        .and_then(|c| c.into_iter().nth(idx))
        .and_then(OutputCapture::into_shm_picture);
    match cached_shm {
        Some(p) => Ok(p),
        None => Ok(capturer
            .capture_shm(std::slice::from_ref(info), include_cursor)?
            .into_iter()
            .next()
            .unwrap()),
    }
}

/// crop `picture` to `crop` (in picture-pixel coords). returns a new
/// Picture whose rgba is the contiguous sub-rect. crop is clamped to
/// the picture's bounds so an off-by-one round from
/// `single_output_path`'s f64->i32 conversion doesn't index past the
/// buffer; the typical case is an exact-fit crop where no clamping
/// applies
fn crop_picture(picture: Picture, crop: &Region) -> Picture {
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
    Picture {
        rgba,
        width: out_w as u32,
        height: out_h as u32,
    }
}

/// outputs whose max-scale physical bounds intersect the region.
/// `None` if any output is missing mode info (can't compute the
/// conversion safely); caller falls back to capturing every output.
/// the empty-result case (region fully outside the desktop) is a
/// `Some(empty)` -- caller bails before paying any compositor work
fn intersecting_outputs(outputs: &[OutputInfo], r: &Region) -> Option<Vec<OutputInfo>> {
    let scale = OutputCapture::info_global_scale(outputs)?;
    let rx = r.x as f64;
    let ry = r.y as f64;
    let rw = r.w as f64;
    let rh = r.h as f64;
    Some(
        outputs
            .iter()
            .filter(|o| {
                let px = (o.logical_x as f64) * scale;
                let py = (o.logical_y as f64) * scale;
                let pw = (o.logical_width as f64) * scale;
                let ph = (o.logical_height as f64) * scale;
                rx < px + pw && rx + rw > px && ry < py + ph && ry + rh > py
            })
            .cloned()
            .collect(),
    )
}

/// fast-path routing for requests that can be served from a single
/// output without wgpu. `Full` means use that output's shm capture
/// verbatim; `Cropped` means use the output's shm capture then memcpy
/// out the sub-rect. callers (one-shot main, daemon, pipeline routing)
/// share this so the decision and the prewarm-skip stay in sync
pub enum SingleOutputPath {
    /// the whole captured frame from output[idx] is the answer
    Full(usize),
    /// shm-capture output[idx], then crop the rgba to `crop`. `crop` is
    /// in the capture buffer's own pixel coords (top-left = (0,0))
    Cropped { idx: usize, crop: Region },
}

/// detect a single-output fast path that bypasses wgpu. fires for:
/// - `-d N` (full output N)
/// - bare invocation on a single-monitor desktop (full output 0)
/// - `-r` rectangles that exactly equal one output's max-scale physical bounds
/// - `-r` rectangles fully contained within one output
///
/// the partial-region case (`Cropped`) wins when the region doesn't cross
/// a monitor seam: shm-capture one output then memcpy the sub-rect is
/// cheaper than spinning up wgpu just to crop. picker mode (`-i` / `-I`)
/// blocks the fast path because the picker UI itself needs wgpu
pub fn single_output_path(cli: &Cli, outputs: &[OutputInfo]) -> Result<Option<SingleOutputPath>> {
    // picker mode always goes through wgpu; cli-level conflicts prevent
    // -i/-I from being combined with -d or an explicit region, so we just
    // bail before considering any fast path
    if cli.is_interactive() {
        return Ok(None);
    }
    // -d carries either an index or a name; the resolver errors on an
    // unknown name or out-of-range index, which we surface to the caller
    if let Some(idx) = cli.display_index(outputs)? {
        return Ok(Some(SingleOutputPath::Full(idx)));
    }
    // bare invocation, single monitor: nothing to stitch, no region to crop
    if outputs.len() == 1 && cli.region.is_none() {
        return Ok(Some(SingleOutputPath::Full(0)));
    }
    let Some(r) = &cli.region else {
        return Ok(None);
    };
    let Some(global_scale) = OutputCapture::info_global_scale(outputs) else {
        return Ok(None);
    };
    // epsilon tolerates rounding from fractional scale (logical_width *
    // global_scale isn't always an exact integer)
    let approx_eq = |a: f64, b: f64| (a - b).abs() < 0.5;
    for (i, o) in outputs.iter().enumerate() {
        let px = (o.logical_x as f64) * global_scale;
        let py = (o.logical_y as f64) * global_scale;
        let pw = (o.logical_width as f64) * global_scale;
        let ph = (o.logical_height as f64) * global_scale;
        if approx_eq(r.x as f64, px)
            && approx_eq(r.y as f64, py)
            && approx_eq(r.w as f64, pw)
            && approx_eq(r.h as f64, ph)
        {
            return Ok(Some(SingleOutputPath::Full(i)));
        }
        let inside = (r.x as f64) >= px - 0.5
            && (r.y as f64) >= py - 0.5
            && (r.x as f64) + (r.w as f64) <= px + pw + 0.5
            && (r.y as f64) + (r.h as f64) <= py + ph + 0.5;
        if inside {
            // translate max-scale region coords into this output's actual
            // capture-buffer coords. when this output's physical resolution
            // is lower than its max-scale projection (heterogeneous-scale
            // multi-monitor), the region needs the same ratio scaling so
            // the crop reaches the right pixels
            let ratio = (o.physical_width as f64) / pw;
            let local_x = ((r.x as f64) - px) * ratio;
            let local_y = ((r.y as f64) - py) * ratio;
            let local_w = (r.w as f64) * ratio;
            let local_h = (r.h as f64) * ratio;
            let crop = Region {
                x: local_x.round() as i32,
                y: local_y.round() as i32,
                w: local_w.round().max(0.0) as u32,
                h: local_h.round().max(0.0) as u32,
            };
            return Ok(Some(SingleOutputPath::Cropped { idx: i, crop }));
        }
    }
    Ok(None)
}

/// run `on_stitch` against whichever stitch the cli selected for
/// non-picker paths (full-desktop, explicit region). handles `cached`
/// capture reuse. the picker path bypasses this -- see [`run_picker`].
/// callers pick what the closure does -- `produce_picture` builds a
/// Picture, `produce_streamed` writes straight to a writer
fn with_stitch<F, T>(
    cli: &Cli,
    capturer: &mut dyn Capturer,
    warmed: &Prewarmed,
    outputs: &[OutputInfo],
    cached: Option<Vec<OutputCapture>>,
    on_stitch: F,
) -> Result<Option<T>>
where
    F: FnOnce(&Stitch, (f64, f64), (f64, f64)) -> Result<T>,
{
    // for an explicit region: filter the output set to those that
    // actually intersect, so capture_all skips outputs the user can't
    // see. needs mode-info-derived scale; missing mode falls back to
    // capture-all-then-crop. the scale captured here is then passed
    // through to capture_region so the same value gates both the
    // pre-capture filter and the post-capture physical->logical conversion
    let (capture_set, region_scale): (Vec<OutputInfo>, Option<f64>) = match &cli.region {
        Some(r) => match intersecting_outputs(outputs, r) {
            Some(filtered) if filtered.is_empty() => bail!(
                "region \"{},{} {}x{}\" doesn't intersect any display. \
                 run `yip` with no args to see what's captured",
                r.x,
                r.y,
                r.w,
                r.h,
            ),
            Some(filtered) => {
                let scale = OutputCapture::info_global_scale(outputs)
                    .expect("info_global_scale matched in intersecting_outputs");
                (filtered, Some(scale))
            }
            None => (outputs.to_vec(), None),
        },
        None => (outputs.to_vec(), None),
    };
    let captures = match cached {
        Some(c) => c,
        None => {
            let modifier_query = dmabuf_modifier_query(warmed);
            capturer.capture_all(&capture_set, &modifier_query, cli.include_cursor)?
        }
    };
    match &cli.region {
        Some(r) => {
            // missing mode info -> fall back to the captures' own
            // global_scale (today's behavior)
            let scale = region_scale.unwrap_or_else(|| OutputCapture::global_scale(&captures));
            capture_region(captures, warmed, r, scale, on_stitch).map(Some)
        }
        None => capture_full(captures, warmed, on_stitch).map(Some),
    }
}

/// what `run_picker` produces. `Toplevel` carries an already-captured
/// CPU-side Picture (compositor wrote into our shm buffer); `Stitch`
/// carries the assembled desktop capture plus the rect, leaving the
/// caller to dispatch through `gpu_stitch` (picture) or
/// `gpu_stitch_to_png` (streaming)
enum PickerCapture {
    Toplevel(Picture),
    Stitch {
        stitch: Stitch,
        corner_a: (f64, f64),
        corner_b: (f64, f64),
    },
}

/// the picker branch. enumerates toplevels first so the picker can match
/// window-mode rects to wayland identifiers, then drives the picker.
/// returns `None` on user cancel. on a window-mode selection with a known
/// identifier, asks the capturer for the toplevel's own buffer; on any
/// failure (no protocol support, toplevel closed, compositor refused)
/// returns the `Stitch` variant so the caller falls back to stitching
/// the rect from the desktop capture
fn run_picker(
    cli: &Cli,
    capturer: &mut dyn Capturer,
    warmed: &Prewarmed,
    outputs: &[OutputInfo],
    cached: Option<Vec<OutputCapture>>,
) -> Result<Option<PickerCapture>> {
    let captures = match cached {
        Some(c) => c,
        None => {
            let modifier_query = dmabuf_modifier_query(warmed);
            capturer.capture_all(outputs, &modifier_query, cli.include_cursor)?
        }
    };
    let toplevels = capturer.enumerate_toplevels();
    let initial_mode = if cli.interactive_display {
        crate::picker::InitialMode::Display
    } else {
        crate::picker::InitialMode::Region
    };
    let Some(picked) =
        crate::picker::pick(captures, warmed, cli.picker_space, initial_mode, toplevels)?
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
        match capturer.capture_toplevel(&picked.handles, cli.include_cursor) {
            Ok(pic) => {
                tracing::debug!(
                    width = pic.width,
                    height = pic.height,
                    "toplevel capture succeeded",
                );
                return Ok(Some(PickerCapture::Toplevel(pic)));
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

/// produce a Picture for the cli. `Ok(None)` = picker cancelled. picks
/// the single-output fast path when `single_output_path` resolves a
/// candidate (`-d X`, or a region covering or contained within one
/// output), otherwise goes through the gpu_stitch pipeline.
///
/// `cached` = daemon hint-cached captures (`None` for one-shot). `warmed`
/// is required except when single_output_path fires
pub fn produce_picture(
    cli: &Cli,
    capturer: &mut dyn Capturer,
    warmed: Option<&Prewarmed>,
    outputs: &[OutputInfo],
    cached: Option<Vec<OutputCapture>>,
) -> Result<Option<Picture>> {
    if outputs.is_empty() {
        bail!("no outputs available");
    }
    match single_output_path(cli, outputs)? {
        Some(SingleOutputPath::Full(idx)) => {
            return produce_single_display(idx, cli.include_cursor, capturer, outputs, cached)
                .map(Some);
        }
        // shm-capture-then-CPU-crop only wins when wgpu isn't already
        // warm. with a warmed device available (daemon), the dmabuf path
        // captures zerocopy and the GPU readback is only the cropped
        // pixels, beating shm's full-output memcpy. measured 17 ms vs
        // 42 ms for a 300x200 region on a 4k monitor
        Some(SingleOutputPath::Cropped { idx, crop }) if warmed.is_none() => {
            let pic = produce_single_display(idx, cli.include_cursor, capturer, outputs, cached)?;
            return Ok(Some(crop_picture(pic, &crop)));
        }
        _ => {}
    }
    let warmed = warmed.context("internal: wgpu prewarm required for stitch")?;
    if cli.is_interactive() {
        return match run_picker(cli, capturer, warmed, outputs, cached)? {
            None => Ok(None),
            Some(PickerCapture::Toplevel(pic)) => Ok(Some(pic)),
            Some(PickerCapture::Stitch {
                stitch,
                corner_a,
                corner_b,
            }) => {
                let pic = gpu_stitch(&stitch.stitch_ctx(), corner_a, corner_b)?
                    .ok_or_else(|| anyhow!("stitch returned no pixels"))?;
                Ok(Some(pic))
            }
        };
    }
    with_stitch(cli, capturer, warmed, outputs, cached, |stitch, a, b| {
        gpu_stitch(&stitch.stitch_ctx(), a, b)?.ok_or_else(|| anyhow!("stitch returned no pixels"))
    })
}

/// produce a PNG straight into `writer`. on the gpu_stitch paths this
/// skips the full-rgba allocation that `produce_picture` builds; tiles
/// stream into a strip buffer and mtpng's workers compress in the
/// background while the next strip renders.
///
/// not usable when the caller also needs the raw rgba (e.g. clipboard);
/// use `produce_picture` then `write_png` for that
pub fn produce_streamed<W: std::io::Write>(
    cli: &Cli,
    capturer: &mut dyn Capturer,
    warmed: Option<&Prewarmed>,
    outputs: &[OutputInfo],
    cached: Option<Vec<OutputCapture>>,
    writer: W,
) -> Result<Option<(u32, u32)>> {
    if outputs.is_empty() {
        bail!("no outputs available");
    }
    // Cropped only wins for one-shot; see produce_picture comment
    let fast_path = match single_output_path(cli, outputs)? {
        Some(SingleOutputPath::Full(idx)) => Some((idx, None)),
        Some(SingleOutputPath::Cropped { idx, crop }) if warmed.is_none() => {
            Some((idx, Some(crop)))
        }
        _ => None,
    };
    if let Some((idx, crop)) = fast_path {
        let mut picture =
            produce_single_display(idx, cli.include_cursor, capturer, outputs, cached)?;
        if let Some(crop) = crop {
            picture = crop_picture(picture, &crop);
        }
        crate::image::write_png(&picture, cli.compression, writer)?;
        return Ok(Some((picture.width, picture.height)));
    }
    let warmed = warmed.context("internal: wgpu prewarm required for stitch")?;
    let compression = cli.compression;
    if cli.is_interactive() {
        return match run_picker(cli, capturer, warmed, outputs, cached)? {
            None => Ok(None),
            Some(PickerCapture::Toplevel(pic)) => {
                // toplevel buffers are one window's worth of pixels; the
                // streaming optimization is for full-desktop sized buffers,
                // a plain in-memory write_png is fine here
                let mut writer = writer;
                crate::image::write_png(&pic, compression, &mut writer)?;
                Ok(Some((pic.width, pic.height)))
            }
            Some(PickerCapture::Stitch {
                stitch,
                corner_a,
                corner_b,
            }) => gpu_stitch_to_png(
                &stitch.stitch_ctx(),
                corner_a,
                corner_b,
                compression,
                writer,
            )?
            .ok_or_else(|| anyhow!("stitch returned no pixels"))
            .map(Some),
        };
    }
    with_stitch(cli, capturer, warmed, outputs, cached, |stitch, a, b| {
        gpu_stitch_to_png(&stitch.stitch_ctx(), a, b, compression, writer)?
            .ok_or_else(|| anyhow!("stitch returned no pixels"))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(lx: i32, ly: i32, lw: i32, lh: i32, scale: f64) -> OutputInfo {
        OutputInfo {
            id: lx as u64,
            name: Some(format!("test-{lx}")),
            logical_x: lx,
            logical_y: ly,
            logical_width: lw,
            logical_height: lh,
            physical_width: (lw as f64 * scale) as u32,
            physical_height: (lh as f64 * scale) as u32,
        }
    }

    fn region(x: i32, y: i32, w: u32, h: u32) -> Region {
        Region { x, y, w, h }
    }

    fn ids(outs: &[OutputInfo]) -> Vec<u64> {
        outs.iter().map(|o| o.id).collect()
    }

    #[test]
    fn intersecting_outputs_filters_to_one_on_scale_1() {
        // 3 monitors side by side at scale 1; region fully inside the middle one
        let outs = vec![
            info(0, 0, 1920, 1080, 1.0),
            info(1920, 0, 1920, 1080, 1.0),
            info(3840, 0, 1920, 1080, 1.0),
        ];
        let r = region(2100, 200, 100, 100);
        let got = intersecting_outputs(&outs, &r).expect("scale info present");
        assert_eq!(ids(&got), vec![1920]);
    }

    #[test]
    fn intersecting_outputs_spans_seam_returns_both() {
        let outs = vec![info(0, 0, 1920, 1080, 1.0), info(1920, 0, 1920, 1080, 1.0)];
        let r = region(1900, 500, 100, 100);
        let got = intersecting_outputs(&outs, &r).expect("scale info present");
        assert_eq!(ids(&got), vec![0, 1920]);
    }

    #[test]
    fn intersecting_outputs_outside_desktop_returns_empty() {
        // pins the early-bail path -- caller checks `.is_empty()` and refuses
        // to capture instead of letting capture_region do it post-capture
        let outs = vec![info(0, 0, 1920, 1080, 1.0)];
        let r = region(5000, 5000, 100, 100);
        let got = intersecting_outputs(&outs, &r).expect("scale info present");
        assert!(got.is_empty());
    }

    #[test]
    fn intersecting_outputs_none_when_mode_missing() {
        // pins the fallback path -- caller captures everything when we
        // can't safely derive a scale
        let mut outs = vec![info(0, 0, 1920, 1080, 1.0)];
        outs[0].physical_width = 0;
        assert!(intersecting_outputs(&outs, &region(0, 0, 100, 100)).is_none());
    }

    #[test]
    fn intersecting_outputs_heterogeneous_scale() {
        // [scale=2 4K logical 0,0,1920,1080] + [scale=1 1080p logical 1920,0,1920,1080]
        // global_scale = 2. region in the scale=1 monitor's max-scale bounds:
        // logical 1920,0,1920,1080 -> max-scale 3840,0,3840,2160
        let outs = vec![info(0, 0, 1920, 1080, 2.0), info(1920, 0, 1920, 1080, 1.0)];
        // region inside the scale=1 monitor (using max-scale coords)
        let r = region(5000, 500, 100, 100);
        let got = intersecting_outputs(&outs, &r).expect("scale info present");
        assert_eq!(ids(&got), vec![1920]);
    }

    fn cli_with(region: Option<Region>, display: Option<usize>) -> Cli {
        Cli {
            region,
            region_physical: None,
            interactive_logical: false,
            interactive_physical: false,
            interactive_display: false,
            display: display.map(crate::cli::DisplaySelector::Index),
            output: None,
            clipboard: false,
            include_cursor: false,
            compression: crate::cli::Compression::Fast,
            encoding: None,
            quality: None,
            verbose: 0,
            completions: None,
            list_displays: false,
            version: false,
            picker_space: Default::default(),
        }
    }

    fn cli_picker(display: Option<usize>) -> Cli {
        let mut c = cli_with(None, display);
        c.interactive_logical = true;
        c
    }

    fn full_idx(p: Option<SingleOutputPath>) -> Option<usize> {
        match p {
            Some(SingleOutputPath::Full(i)) => Some(i),
            _ => None,
        }
    }

    fn cropped(p: Option<SingleOutputPath>) -> Option<(usize, Region)> {
        match p {
            Some(SingleOutputPath::Cropped { idx, crop }) => Some((idx, crop)),
            _ => None,
        }
    }

    #[test]
    fn single_output_path_honors_d_flag() {
        let outs = vec![info(0, 0, 1920, 1080, 1.0), info(1920, 0, 1920, 1080, 1.0)];
        let cli = cli_with(None, Some(1));
        assert_eq!(full_idx(single_output_path(&cli, &outs).unwrap()), Some(1));
    }

    #[test]
    fn single_output_path_bare_invocation_single_monitor() {
        // bare `yip` with one connected display should hit the shm path
        // (nothing to stitch). pins the prewarm-skip in main.rs against
        // a regression
        let outs = vec![info(0, 0, 1920, 1080, 1.0)];
        let cli = cli_with(None, None);
        assert_eq!(full_idx(single_output_path(&cli, &outs).unwrap()), Some(0));
    }

    #[test]
    fn single_output_path_bare_invocation_multi_monitor_falls_through() {
        let outs = vec![info(0, 0, 1920, 1080, 1.0), info(1920, 0, 1920, 1080, 1.0)];
        let cli = cli_with(None, None);
        assert!(single_output_path(&cli, &outs).unwrap().is_none());
    }

    #[test]
    fn single_output_path_picker_blocks_fast_path() {
        // picker mode (-i / -I) always goes through wgpu, even on a
        // single-monitor desktop where the bare-invocation fast path
        // would otherwise fire. cli-level conflicts forbid -i with -d,
        // so the picker-with-display case can't reach this function
        let outs = vec![info(0, 0, 1920, 1080, 1.0)];
        let cli = cli_picker(None);
        assert!(single_output_path(&cli, &outs).unwrap().is_none());
    }

    #[test]
    fn single_output_path_region_equals_one_output_at_scale_1() {
        let outs = vec![info(0, 0, 1920, 1080, 1.0), info(1920, 0, 1920, 1080, 1.0)];
        let cli = cli_with(Some(region(1920, 0, 1920, 1080)), None);
        assert_eq!(full_idx(single_output_path(&cli, &outs).unwrap()), Some(1));
    }

    #[test]
    fn single_output_path_region_equals_one_output_under_hidpi() {
        // scale=2 4K logical 0,0,1920,1080 has max-scale physical 0,0,3840,2160.
        // user passing `-r 0,0,3840,2160` should hit the Full fast path
        let outs = vec![info(0, 0, 1920, 1080, 2.0)];
        let cli = cli_with(Some(region(0, 0, 3840, 2160)), None);
        assert_eq!(full_idx(single_output_path(&cli, &outs).unwrap()), Some(0));
    }

    #[test]
    fn single_output_path_partial_region_inside_one_output_is_cropped() {
        // partial region fully inside one output: should take the shm+crop
        // path. at scale=1 the region is its own crop
        let outs = vec![info(0, 0, 1920, 1080, 1.0)];
        let cli = cli_with(Some(region(100, 100, 800, 600)), None);
        let got =
            cropped(single_output_path(&cli, &outs).unwrap()).expect("partial inside one output");
        assert_eq!(got.0, 0);
        assert_eq!((got.1.x, got.1.y, got.1.w, got.1.h), (100, 100, 800, 600));
    }

    #[test]
    fn single_output_path_partial_region_under_hidpi_translates_to_local_pixels() {
        // scale=2 4K output. max-scale region 200,200,400x300 lands inside
        // the output. capture buffer is at physical 3840x2160 so the local
        // crop is the same coordinates (this output IS the max-scale one)
        let outs = vec![info(0, 0, 1920, 1080, 2.0)];
        let cli = cli_with(Some(region(200, 200, 400, 300)), None);
        let got =
            cropped(single_output_path(&cli, &outs).unwrap()).expect("partial inside one output");
        assert_eq!(got.0, 0);
        assert_eq!((got.1.x, got.1.y, got.1.w, got.1.h), (200, 200, 400, 300));
    }

    #[test]
    fn single_output_path_partial_region_heterogeneous_scale_targets_lower_dpi_output() {
        // global_scale = 2. output 0 is scale=1 1080p at logical 0,0;
        // its max-scale projection is 0,0 to 3840,2160 but the capture
        // buffer is only 1920x1080. a max-scale region 500,400,200x100
        // on this output translates to 250,200,100x50 in capture buffer
        // coords
        let outs = vec![info(0, 0, 1920, 1080, 1.0), info(1920, 0, 1920, 1080, 2.0)];
        let cli = cli_with(Some(region(500, 400, 200, 100)), None);
        let got =
            cropped(single_output_path(&cli, &outs).unwrap()).expect("partial inside one output");
        assert_eq!(got.0, 0);
        assert_eq!((got.1.x, got.1.y, got.1.w, got.1.h), (250, 200, 100, 50));
    }

    #[test]
    fn single_output_path_cross_seam_region_falls_through() {
        // region spans two monitors -- shm+crop can't help, must stitch
        let outs = vec![info(0, 0, 1920, 1080, 1.0), info(1920, 0, 1920, 1080, 1.0)];
        let cli = cli_with(Some(region(1800, 100, 400, 300)), None);
        assert!(single_output_path(&cli, &outs).unwrap().is_none());
    }

    #[test]
    fn crop_picture_extracts_subrect() {
        // build a 4x4 RGBA where pixel (x,y) is (x,y,0,255) so we can
        // assert the right cells after cropping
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
