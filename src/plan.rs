//! request planner: turn a parsed [`Cli`] plus the backend's current
//! output list into a [`CapturePlan`], the single description of which
//! capture path a request takes. pure (no I/O, no wgpu, no compositor),
//! so the routing decision is unit-testable and lives in exactly one
//! place. [`crate::pipeline`] walks the plan to drive the backend; the
//! one-shot in [`crate::main`] reads [`CapturePlan::needs_wgpu`] to decide
//! whether to spawn the gpu prewarm thread, so the prewarm-skip and the
//! capture routing can't drift
//!
//! coordinate spaces: `-r` is logical (slurp/grim units), `-R` is physical
//! at the desktop's max scale (one unit = one PNG pixel). [`normalize`]
//! folds either flag into a single physical-space `Region` before any plan
//! is built, so every variant below speaks physical max-scale coords

use anyhow::{Context, Result, bail};

use crate::capture::{OutputCapture, OutputInfo};
use crate::cli::{Cli, CoordinateSpace, Region};
use crate::picker::InitialMode;

/// the capture path a request resolves to, chosen from the cli flags and
/// the live output set. one variant per distinct pipeline; the orchestrator
/// in [`crate::pipeline`] matches on this and nothing else routes
#[derive(Debug)]
pub enum CapturePlan {
    /// servable from one output without wgpu. `crop` `None` means the whole
    /// output frame is the answer; `Some` shm-captures the output then
    /// memcpys the sub-rect (cheaper than spinning up wgpu just to crop).
    /// fires for `-d N`, bare-on-single-monitor, and `-r`/`-R` rects that
    /// equal or sit inside one output without crossing a seam
    SingleOutput { idx: usize, crop: Option<Region> },
    /// interactive picker (`-i`/`-I`/`-D`). captures every output, runs the
    /// overlay, and either crops the desktop stitch or asks the backend for
    /// a toplevel buffer depending on the user's selection
    Picker { initial_mode: InitialMode },
    /// explicit `-r`/`-R` region that crosses a monitor seam (or whose
    /// scale couldn't be derived pre-capture). `capture_set` is the outputs
    /// to capture (filtered to those the region intersects when scale is
    /// known, else all of them); `region` is in physical max-scale coords;
    /// `scale` is the physical/logical ratio for the post-capture rect
    /// conversion. `None` scale means "derive it from the captures"
    RegionStitch {
        region: Region,
        capture_set: Vec<OutputInfo>,
        scale: Option<f64>,
    },
    /// bare `yip` on a multi-monitor desktop: stitch the bounding box across
    /// every output, gaps filled opaque black
    FullDesktop,
}

impl CapturePlan {
    /// true when the plan needs the wgpu stitch pipeline (everything except
    /// the single-output shm fast path). the one-shot uses this to gate the
    /// prewarm thread; gating on the plan rather than re-deriving the
    /// condition keeps the prewarm-skip in sync with the actual routing.
    ///
    /// SingleOutput returns false so the one-shot skips the prewarm and
    /// serves the frame straight off shm. daemon requests already hold a
    /// warmed device, and [`crate::pipeline`] reroutes them through the
    /// dmabuf capture + cropped gpu readback when it sees one
    pub const fn needs_wgpu(&self) -> bool {
        !matches!(self, Self::SingleOutput { .. })
    }

    /// true when this request will open the interactive overlay, so prewarm
    /// should build the picker render pipeline. the stitch one-shot paths
    /// (full-desktop, region) need wgpu but never the picker pipeline, so on
    /// dx12 (no on-disk pipeline cache) they skip its shader compile
    pub const fn needs_picker(&self) -> bool {
        matches!(self, Self::Picker { .. })
    }
}

/// project a rect from logical coords (`-r`, slurp/grim/wayshot units) into
/// the physical max-scale space the pipeline operates in. every component
/// is multiplied by `scale`. assumes a single global scale; heterogeneous-
/// scale setups must use `-R` instead
fn logical_to_physical(r: &Region, scale: f64) -> Region {
    Region {
        x: (r.x as f64 * scale).round() as i32,
        y: (r.y as f64 * scale).round() as i32,
        w: ((r.w as f64 * scale).round() as u32).max(1),
        h: ((r.h as f64 * scale).round() as u32).max(1),
    }
}

/// fold whichever region flag the user passed into `cli.region` in physical
/// coords, and set `picker_space` to the space the interactive flag asked
/// for. downstream plan + pipeline code only sees physical-space rects.
///
/// call once per request, after `Capturer::ready_outputs()` returns.
/// consumes `cli.region_physical` so the daemon's per-request
/// re-normalization is idempotent
pub fn normalize(cli: &mut Cli, outputs: &[OutputInfo]) -> Result<()> {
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

/// resolve a request to its [`CapturePlan`]. `outputs` is the backend's
/// current list; `cli.region` is already physical max-scale (call
/// [`normalize`] first). errors only on `-d` resolution (unknown name /
/// out-of-range index) and an empty output set
pub fn plan(cli: &Cli, outputs: &[OutputInfo]) -> Result<CapturePlan> {
    if outputs.is_empty() {
        bail!("no outputs available");
    }
    // picker mode always goes through wgpu; it captures everything and runs
    // the overlay regardless of monitor count
    if cli.is_interactive() {
        let initial_mode = if cli.interactive_display {
            InitialMode::Display
        } else {
            InitialMode::Region
        };
        return Ok(CapturePlan::Picker { initial_mode });
    }
    if let Some(single) = single_output(cli, outputs)? {
        return Ok(single);
    }
    match &cli.region {
        Some(region) => region_stitch(region, outputs),
        None => Ok(CapturePlan::FullDesktop),
    }
}

/// detect a single-output path that bypasses wgpu, as a
/// [`CapturePlan::SingleOutput`]. fires for:
/// - `-d N` (full output N)
/// - bare invocation on a single-monitor desktop (full output 0)
/// - `-r`/`-R` rectangles that exactly equal one output's max-scale bounds
/// - `-r`/`-R` rectangles fully contained within one output
///
/// the `Cropped` case applies when the region doesn't cross a monitor seam:
/// shm-capture one output then memcpy the sub-rect. `Ok(None)` falls
/// through to the stitch paths. assumes the caller already ruled out picker
/// mode (the only `-d`-incompatible interactive case is forbidden at the
/// cli layer, so `-d` and a region never coexist here)
fn single_output(cli: &Cli, outputs: &[OutputInfo]) -> Result<Option<CapturePlan>> {
    // -d carries an index or name; the resolver errors on an unknown name
    // or out-of-range index
    if let Some(idx) = cli.display_index(outputs)? {
        return Ok(Some(CapturePlan::SingleOutput { idx, crop: None }));
    }
    // bare invocation, single monitor: nothing to stitch, no region to crop
    if outputs.len() == 1 && cli.region.is_none() {
        return Ok(Some(CapturePlan::SingleOutput { idx: 0, crop: None }));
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
        let (px, py, pw, ph) = o.physical_bounds(global_scale);
        if approx_eq(r.x as f64, px)
            && approx_eq(r.y as f64, py)
            && approx_eq(r.w as f64, pw)
            && approx_eq(r.h as f64, ph)
        {
            return Ok(Some(CapturePlan::SingleOutput { idx: i, crop: None }));
        }
        let inside = (r.x as f64) >= px - 0.5
            && (r.y as f64) >= py - 0.5
            && (r.x as f64) + (r.w as f64) <= px + pw + 0.5
            && (r.y as f64) + (r.h as f64) <= py + ph + 0.5;
        if inside {
            // translate max-scale region coords into this output's
            // capture-buffer coords. when the output's physical resolution
            // is below its max-scale projection (heterogeneous-scale multi-
            // monitor), the region needs the same ratio scaling to reach
            // the right pixels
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
            return Ok(Some(CapturePlan::SingleOutput {
                idx: i,
                crop: Some(crop),
            }));
        }
    }
    Ok(None)
}

/// build a [`CapturePlan::RegionStitch`] for a seam-crossing region. filters
/// the capture set to outputs the region intersects so the backend skips
/// outputs outside it; an undecidable scale (missing mode info) falls back
/// to capturing every output and deriving the scale post-capture. an empty
/// intersection means the region is off-desktop, which we reject here
/// before any compositor work rather than after a no-op capture
fn region_stitch(region: &Region, outputs: &[OutputInfo]) -> Result<CapturePlan> {
    match intersecting_outputs(outputs, region) {
        Some(filtered) if filtered.is_empty() => bail!(
            "region \"{},{} {}x{}\" doesn't intersect any display. \
             run `yip` with no args to see what's captured",
            region.x,
            region.y,
            region.w,
            region.h,
        ),
        Some(filtered) => {
            let scale = OutputCapture::info_global_scale(outputs)
                .expect("info_global_scale matched in intersecting_outputs");
            Ok(CapturePlan::RegionStitch {
                region: region.clone(),
                capture_set: filtered,
                scale: Some(scale),
            })
        }
        None => Ok(CapturePlan::RegionStitch {
            region: region.clone(),
            capture_set: outputs.to_vec(),
            scale: None,
        }),
    }
}

/// outputs whose max-scale physical bounds intersect the region. `None` if
/// any output is missing mode info (caller captures every output instead).
/// a region fully outside the desktop returns `Some(empty)`, which the
/// pipeline bails on before any compositor work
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
                let (px, py, pw, ph) = o.physical_bounds(scale);
                rx < px + pw && rx + rw > px && ry < py + ph && ry + rh > py
            })
            .cloned()
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::DisplaySelector;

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

    fn cli_with(region: Option<Region>, display: Option<usize>) -> Cli {
        let mut cli = Cli::for_test();
        cli.region = region;
        cli.display = display.map(DisplaySelector::Index);
        cli
    }

    fn cli_picker(display: Option<usize>) -> Cli {
        let mut c = cli_with(None, display);
        c.interactive_logical = true;
        c
    }

    fn single(p: &CapturePlan) -> Option<(usize, Option<Region>)> {
        match p {
            CapturePlan::SingleOutput { idx, crop } => Some((*idx, crop.clone())),
            _ => None,
        }
    }

    fn full_idx(p: &CapturePlan) -> Option<usize> {
        single(p).filter(|(_, crop)| crop.is_none()).map(|(i, _)| i)
    }

    fn cropped(p: &CapturePlan) -> Option<(usize, Region)> {
        single(p).and_then(|(i, crop)| crop.map(|c| (i, c)))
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
        // pins the early-bail path -- the pipeline checks `.is_empty()` and
        // refuses to capture instead of letting capture_region do it
        // post-capture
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
        let r = region(5000, 500, 100, 100);
        let got = intersecting_outputs(&outs, &r).expect("scale info present");
        assert_eq!(ids(&got), vec![1920]);
    }

    #[test]
    fn plan_honors_d_flag() {
        let outs = vec![info(0, 0, 1920, 1080, 1.0), info(1920, 0, 1920, 1080, 1.0)];
        let cli = cli_with(None, Some(1));
        assert_eq!(full_idx(&plan(&cli, &outs).unwrap()), Some(1));
    }

    #[test]
    fn plan_bare_invocation_single_monitor() {
        // bare `yip` with one connected display should hit the shm path
        // (nothing to stitch). pins the prewarm-skip in main.rs against a
        // regression: SingleOutput.needs_wgpu() is false
        let outs = vec![info(0, 0, 1920, 1080, 1.0)];
        let cli = cli_with(None, None);
        let p = plan(&cli, &outs).unwrap();
        assert_eq!(full_idx(&p), Some(0));
        assert!(!p.needs_wgpu());
    }

    #[test]
    fn plan_bare_invocation_multi_monitor_is_full_desktop() {
        let outs = vec![info(0, 0, 1920, 1080, 1.0), info(1920, 0, 1920, 1080, 1.0)];
        let cli = cli_with(None, None);
        let p = plan(&cli, &outs).unwrap();
        assert!(matches!(p, CapturePlan::FullDesktop));
        assert!(p.needs_wgpu());
    }

    #[test]
    fn plan_picker_blocks_fast_path() {
        // picker mode (-i / -I) always goes through wgpu, even on a
        // single-monitor desktop where the bare-invocation fast path would
        // otherwise fire. cli-level conflicts forbid -i with -d, so the
        // picker-with-display case can't reach the planner
        let outs = vec![info(0, 0, 1920, 1080, 1.0)];
        let cli = cli_picker(None);
        let p = plan(&cli, &outs).unwrap();
        assert!(matches!(p, CapturePlan::Picker { .. }));
        assert!(p.needs_wgpu());
    }

    #[test]
    fn plan_region_equals_one_output_at_scale_1() {
        let outs = vec![info(0, 0, 1920, 1080, 1.0), info(1920, 0, 1920, 1080, 1.0)];
        let cli = cli_with(Some(region(1920, 0, 1920, 1080)), None);
        assert_eq!(full_idx(&plan(&cli, &outs).unwrap()), Some(1));
    }

    #[test]
    fn plan_region_equals_one_output_under_hidpi() {
        // scale=2 4K logical 0,0,1920,1080 has max-scale physical 0,0,3840,2160.
        // user passing `-R 0,0 3840x2160` should hit the Full fast path
        let outs = vec![info(0, 0, 1920, 1080, 2.0)];
        let cli = cli_with(Some(region(0, 0, 3840, 2160)), None);
        assert_eq!(full_idx(&plan(&cli, &outs).unwrap()), Some(0));
    }

    #[test]
    fn plan_partial_region_inside_one_output_is_cropped() {
        // partial region fully inside one output: should take the shm+crop
        // path. at scale=1 the region is its own crop
        let outs = vec![info(0, 0, 1920, 1080, 1.0)];
        let cli = cli_with(Some(region(100, 100, 800, 600)), None);
        let (idx, crop) = cropped(&plan(&cli, &outs).unwrap()).expect("partial inside one output");
        assert_eq!(idx, 0);
        assert_eq!((crop.x, crop.y, crop.w, crop.h), (100, 100, 800, 600));
    }

    #[test]
    fn plan_partial_region_under_hidpi_translates_to_local_pixels() {
        // scale=2 4K output. max-scale region 200,200,400x300 lands inside
        // the output. capture buffer is at physical 3840x2160 so the local
        // crop is the same coordinates (this output IS the max-scale one)
        let outs = vec![info(0, 0, 1920, 1080, 2.0)];
        let cli = cli_with(Some(region(200, 200, 400, 300)), None);
        let (idx, crop) = cropped(&plan(&cli, &outs).unwrap()).expect("partial inside one output");
        assert_eq!(idx, 0);
        assert_eq!((crop.x, crop.y, crop.w, crop.h), (200, 200, 400, 300));
    }

    #[test]
    fn plan_partial_region_heterogeneous_scale_targets_lower_dpi_output() {
        // global_scale = 2. output 0 is scale=1 1080p at logical 0,0; its
        // max-scale projection is 0,0 to 3840,2160 but the capture buffer is
        // only 1920x1080. a max-scale region 500,400,200x100 on this output
        // translates to 250,200,100x50 in capture buffer coords
        let outs = vec![info(0, 0, 1920, 1080, 1.0), info(1920, 0, 1920, 1080, 2.0)];
        let cli = cli_with(Some(region(500, 400, 200, 100)), None);
        let (idx, crop) = cropped(&plan(&cli, &outs).unwrap()).expect("partial inside one output");
        assert_eq!(idx, 0);
        assert_eq!((crop.x, crop.y, crop.w, crop.h), (250, 200, 100, 50));
    }

    #[test]
    fn plan_region_off_desktop_is_rejected() {
        // a region entirely outside every display is caught at plan time,
        // before any compositor work, with the off-desktop message
        let outs = vec![info(0, 0, 1920, 1080, 1.0)];
        let cli = cli_with(Some(region(5000, 5000, 100, 100)), None);
        let err = plan(&cli, &outs).unwrap_err().to_string();
        assert!(err.contains("doesn't intersect any display"), "got: {err}");
    }

    #[test]
    fn plan_cross_seam_region_is_region_stitch() {
        // region spans two monitors -- shm+crop can't help, must stitch
        let outs = vec![info(0, 0, 1920, 1080, 1.0), info(1920, 0, 1920, 1080, 1.0)];
        let cli = cli_with(Some(region(1800, 100, 400, 300)), None);
        let p = plan(&cli, &outs).unwrap();
        match &p {
            CapturePlan::RegionStitch {
                capture_set, scale, ..
            } => {
                assert_eq!(ids(capture_set), vec![0, 1920]);
                assert_eq!(*scale, Some(1.0));
            }
            _ => panic!("expected RegionStitch"),
        }
        assert!(p.needs_wgpu());
    }
}
