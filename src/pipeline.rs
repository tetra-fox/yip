//! top-level capture pipeline. dispatches between the picker, full-desktop
//! stitch, explicit-region stitch, and the `-d X` shm fast path, and feeds
//! the resulting pixels to one of two consumers: an in-memory `Picture`
//! (clipboard path) or a streaming PNG writer (file/stdout path)

use anyhow::{Context, Result, anyhow, bail};

use crate::capture::{Capturer, OutputCapture, OutputInfo};
use crate::cli::{Cli, Region, RegionArg};
use crate::gpu::{Prewarmed, dmabuf_modifier_query};
use crate::image::Picture;
use crate::picker::stitch::{Stitch, create_stitch, gpu_stitch, gpu_stitch_to_png};

/// "screenshot of everything" (bare `awrf`, no flags): bounding box in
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
/// `Err` if the rect doesn't intersect any display.
///
/// physical->logical conversion uses the global max scale (an
/// intersection-specific scale would chicken-and-egg the intersection
/// test). exact on homogeneous-scale setups. on mixed-scale setups it
/// stretches lower-scale monitors to match -- same thing gpu_stitch does
pub fn capture_region<F, T>(
    captures: Vec<OutputCapture>,
    warmed: &Prewarmed,
    r: &Region,
    on_stitch: F,
) -> Result<T>
where
    F: FnOnce(&Stitch, (f64, f64), (f64, f64)) -> Result<T>,
{
    if captures.is_empty() {
        bail!("no captures supplied to capture_region");
    }
    let stitch = create_stitch(captures, warmed)?;
    let scale = OutputCapture::global_scale(stitch.placements());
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
             run `awrf` with no args to see what's captured)",
            r.x,
            r.y,
            r.w,
            r.h,
        );
    }
    on_stitch(&stitch, (x0, y0), (x1, y1))
}

/// single-display fast path. handles the `-d X` cli flag (shm decode of
/// just that monitor, no wgpu). returns the cached shm Picture if the
/// daemon already captured one, else captures fresh
fn produce_single_display(
    cli: &Cli,
    capturer: &mut dyn Capturer,
    outputs: &[OutputInfo],
    cached: Option<Vec<OutputCapture>>,
) -> Result<Picture> {
    let idx = cli.display.expect("called only when cli.display is Some");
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
            .capture_shm(std::slice::from_ref(info), cli.include_cursor)?
            .into_iter()
            .next()
            .unwrap()),
    }
}

/// run `on_stitch` against whichever stitch the cli selected (picker,
/// full-desktop, or explicit region). takes care of `cached` capture
/// reuse and the picker-cancel `None` path. callers pick what the
/// closure does -- `produce_picture` builds a Picture, `produce_streamed`
/// writes straight to a writer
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
    let captures = match cached {
        Some(c) => c,
        None => {
            let modifier_query = dmabuf_modifier_query(warmed);
            capturer.capture_all(outputs, &modifier_query, cli.include_cursor)?
        }
    };
    match &cli.region {
        Some(RegionArg::Pick) => crate::picker::pick(captures, warmed, on_stitch),
        Some(RegionArg::Explicit(r)) => {
            capture_region(captures, warmed, r, on_stitch).map(Some)
        }
        None => capture_full(captures, warmed, on_stitch).map(Some),
    }
}

/// produce a Picture for the cli. `Ok(None)` = picker cancelled. picks
/// the single-display fast path on `-d X`, otherwise goes through the
/// gpu_stitch pipeline.
///
/// `cached` = daemon hint-cached captures (`None` for one-shot). `warmed`
/// is required except on `-d X`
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
    // -d X without picker: single-display shm fast path. no wgpu
    if cli.display.is_some() && !matches!(cli.region, Some(RegionArg::Pick)) {
        return produce_single_display(cli, capturer, outputs, cached).map(Some);
    }
    let warmed = warmed.context("internal: wgpu prewarm required for stitch")?;
    with_stitch(cli, capturer, warmed, outputs, cached, |stitch, a, b| {
        gpu_stitch(&stitch.stitch_ctx(), a, b)?
            .ok_or_else(|| anyhow!("stitch returned no pixels"))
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
    if cli.display.is_some() && !matches!(cli.region, Some(RegionArg::Pick)) {
        // single-display shm decode produces a Picture already, so the
        // streaming entry point just encodes that
        let picture = produce_single_display(cli, capturer, outputs, cached)?;
        crate::image::write_png(&picture, writer)?;
        return Ok(Some((picture.width, picture.height)));
    }
    let warmed = warmed.context("internal: wgpu prewarm required for stitch")?;
    with_stitch(cli, capturer, warmed, outputs, cached, |stitch, a, b| {
        gpu_stitch_to_png(&stitch.stitch_ctx(), a, b, writer)?
            .ok_or_else(|| anyhow!("stitch returned no pixels"))
    })
}
