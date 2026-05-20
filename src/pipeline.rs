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
             run `awrf` with no args to see what's captured)",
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

/// idx the request can be routed to the single-display shm fast path on.
/// fires for `-d N`, bare invocation on a single-monitor desktop, and
/// `-r X,Y,W,H` rectangles that exactly equal one output's max-scale
/// physical bounds. callers (one-shot main, daemon, pipeline routing)
/// share this so the decision and the prewarm-skip stay in sync
pub fn single_display_idx(cli: &Cli, outputs: &[OutputInfo]) -> Option<usize> {
    // explicit -d N. picker mode (-r bare) overrides
    if cli.display.is_some() && !matches!(cli.region, Some(RegionArg::Pick)) {
        return cli.display;
    }
    // bare invocation, single monitor: nothing to stitch, no region to crop
    if outputs.len() == 1 && cli.region.is_none() && cli.display.is_none() {
        return Some(0);
    }
    // explicit region exactly covering one output
    let Some(RegionArg::Explicit(r)) = &cli.region else {
        return None;
    };
    let scale = OutputCapture::info_global_scale(outputs)?;
    // epsilon tolerates rounding from fractional scale (logical_width *
    // scale isn't always an exact integer)
    let approx_eq = |a: f64, b: f64| (a - b).abs() < 0.5;
    outputs.iter().enumerate().find_map(|(i, o)| {
        let px = (o.logical_x as f64) * scale;
        let py = (o.logical_y as f64) * scale;
        let pw = (o.logical_width as f64) * scale;
        let ph = (o.logical_height as f64) * scale;
        let matches = approx_eq(r.x as f64, px)
            && approx_eq(r.y as f64, py)
            && approx_eq(r.w as f64, pw)
            && approx_eq(r.h as f64, ph);
        matches.then_some(i)
    })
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
    // for an explicit region: filter the output set to those that
    // actually intersect, so capture_all skips outputs the user can't
    // see. needs mode-info-derived scale; missing mode falls back to
    // capture-all-then-crop. the scale captured here is then passed
    // through to capture_region so the same value gates both the
    // pre-capture filter and the post-capture physical->logical conversion
    let (capture_set, region_scale): (Vec<OutputInfo>, Option<f64>) = match &cli.region {
        Some(RegionArg::Explicit(r)) => match intersecting_outputs(outputs, r) {
            Some(filtered) if filtered.is_empty() => bail!(
                "region {},{}+{}x{} doesn't intersect any display \
                 (coords are physical pixels at the display's max scale; \
                 run `awrf` with no args to see what's captured)",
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
        _ => (outputs.to_vec(), None),
    };
    let captures = match cached {
        Some(c) => c,
        None => {
            let modifier_query = dmabuf_modifier_query(warmed);
            capturer.capture_all(&capture_set, &modifier_query, cli.include_cursor)?
        }
    };
    match &cli.region {
        Some(RegionArg::Pick) => crate::picker::pick(captures, warmed, on_stitch),
        Some(RegionArg::Explicit(r)) => {
            // missing mode info -> fall back to the captures' own
            // global_scale (today's behavior)
            let scale = region_scale.unwrap_or_else(|| OutputCapture::global_scale(&captures));
            capture_region(captures, warmed, r, scale, on_stitch).map(Some)
        }
        None => capture_full(captures, warmed, on_stitch).map(Some),
    }
}

/// produce a Picture for the cli. `Ok(None)` = picker cancelled. picks
/// the single-display fast path when `single_display_idx` resolves a
/// candidate (`-d X`, or `-r X,Y,W,H` covering exactly one output),
/// otherwise goes through the gpu_stitch pipeline.
///
/// `cached` = daemon hint-cached captures (`None` for one-shot). `warmed`
/// is required except when single_display_idx fires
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
    if let Some(idx) = single_display_idx(cli, outputs) {
        return produce_single_display(idx, cli.include_cursor, capturer, outputs, cached)
            .map(Some);
    }
    let warmed = warmed.context("internal: wgpu prewarm required for stitch")?;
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
    if let Some(idx) = single_display_idx(cli, outputs) {
        // single-display shm decode produces a Picture already, so the
        // streaming entry point just encodes that
        let picture = produce_single_display(idx, cli.include_cursor, capturer, outputs, cached)?;
        crate::image::write_png(&picture, writer)?;
        return Ok(Some((picture.width, picture.height)));
    }
    let warmed = warmed.context("internal: wgpu prewarm required for stitch")?;
    with_stitch(cli, capturer, warmed, outputs, cached, |stitch, a, b| {
        gpu_stitch_to_png(&stitch.stitch_ctx(), a, b, writer)?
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

    fn cli_with(region: Option<RegionArg>, display: Option<usize>) -> Cli {
        Cli {
            region,
            display,
            output: None,
            clipboard: false,
            include_cursor: false,
        }
    }

    #[test]
    fn single_display_idx_honors_d_flag() {
        let outs = vec![info(0, 0, 1920, 1080, 1.0), info(1920, 0, 1920, 1080, 1.0)];
        let cli = cli_with(None, Some(1));
        assert_eq!(single_display_idx(&cli, &outs), Some(1));
    }

    #[test]
    fn single_display_idx_bare_invocation_single_monitor() {
        // bare `awrf` with one connected display should hit the shm path
        // (nothing to stitch). pins the prewarm-skip in main.rs against
        // a regression
        let outs = vec![info(0, 0, 1920, 1080, 1.0)];
        let cli = cli_with(None, None);
        assert_eq!(single_display_idx(&cli, &outs), Some(0));
    }

    #[test]
    fn single_display_idx_bare_invocation_multi_monitor_falls_through() {
        let outs = vec![info(0, 0, 1920, 1080, 1.0), info(1920, 0, 1920, 1080, 1.0)];
        let cli = cli_with(None, None);
        assert_eq!(single_display_idx(&cli, &outs), None);
    }

    #[test]
    fn single_display_idx_picker_overrides_d_flag() {
        // -d N + -r (bare/pick) means picker; the cli validation forbids
        // -d + explicit -r but bare -r passes through, and picker mode must
        // not short-circuit to a single display
        let outs = vec![info(0, 0, 1920, 1080, 1.0)];
        let cli = cli_with(Some(RegionArg::Pick), Some(0));
        assert_eq!(single_display_idx(&cli, &outs), None);
    }

    #[test]
    fn single_display_idx_region_equals_one_output_at_scale_1() {
        let outs = vec![info(0, 0, 1920, 1080, 1.0), info(1920, 0, 1920, 1080, 1.0)];
        let cli = cli_with(Some(RegionArg::Explicit(region(1920, 0, 1920, 1080))), None);
        assert_eq!(single_display_idx(&cli, &outs), Some(1));
    }

    #[test]
    fn single_display_idx_region_equals_one_output_under_hidpi() {
        // scale=2 4K logical 0,0,1920,1080 has max-scale physical 0,0,3840,2160.
        // user passing `-r 0,0,3840,2160` should hit the shm fast path
        let outs = vec![info(0, 0, 1920, 1080, 2.0)];
        let cli = cli_with(Some(RegionArg::Explicit(region(0, 0, 3840, 2160))), None);
        assert_eq!(single_display_idx(&cli, &outs), Some(0));
    }

    #[test]
    fn single_display_idx_partial_region_falls_through() {
        // partial region needs cropping -- can't use the shm fast path
        let outs = vec![info(0, 0, 1920, 1080, 1.0)];
        let cli = cli_with(Some(RegionArg::Explicit(region(100, 100, 800, 600))), None);
        assert_eq!(single_display_idx(&cli, &outs), None);
    }
}
