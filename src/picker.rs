use std::thread::JoinHandle;

use anyhow::{Context, Result, anyhow, bail};

use crate::capture::{Capturer, OutputCapture, OutputInfo};
use crate::cli::{Cli, Region, RegionArg};
use crate::image::Picture;

pub(crate) mod app;
pub(crate) mod geom;
pub(crate) mod input;
pub(crate) mod render;
pub(crate) mod stitch;
pub(crate) mod toplevels;

// `cfg(target_os = "linux")` stands in for `cfg(wayland)` since Rust
// has no Wayland cfg and X11 is out of scope. Future Windows lands as
// a parallel `#[cfg(target_os = "windows")] mod windows;`.
#[cfg(target_os = "linux")]
pub(crate) mod wayland;

pub(crate) use render::{Prewarmed, prewarm};

use stitch::{Stitch, create_stitch, gpu_stitch, gpu_stitch_to_png};

/// build the `Capturer::capture_all` modifier-query closure from the picker's
/// wgpu state. lives here (not in `capture::`) because the wgpu device is a
/// picker-owned resource. on non-linux backends nobody calls the query, so
/// the closure returns an empty list
pub(crate) fn dmabuf_modifier_query(warmed: &Prewarmed) -> impl Fn(u32) -> Vec<u64> + use<> {
    #[cfg(target_os = "linux")]
    {
        let device = warmed.device.clone();
        move |fcc: u32| crate::capture::dmabuf::driver_supported_modifiers(&device, fcc)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = warmed;
        |_fcc: u32| Vec::new()
    }
}

/// handle to the background wgpu-init thread. [`Self::wait`] joins it
pub struct Prewarm {
    handle: JoinHandle<Result<render::Prewarmed>>,
}

impl Prewarm {
    pub fn wait(self) -> Result<render::Prewarmed> {
        self.handle
            .join()
            .map_err(|_| anyhow!("wgpu prewarm thread panicked"))?
    }
}

/// spawn wgpu init on a background thread. ~30-80ms of vulkan-loader +
/// adapter selection then overlaps with capture-backend setup
pub fn start_prewarm() -> Prewarm {
    Prewarm {
        handle: std::thread::spawn(render::prewarm),
    }
}

/// interactive region picker. runs `on_stitch` against the assembled
/// `Stitch` and selection corners once the user releases; the closure
/// decides whether to build a Picture or stream directly to a writer.
/// `Ok(None)` on user cancel
pub fn pick<F, T>(
    captures: Vec<OutputCapture>,
    warmed: &render::Prewarmed,
    on_stitch: F,
) -> Result<Option<T>>
where
    F: FnOnce(&Stitch, (f64, f64), (f64, f64)) -> Result<T>,
{
    if captures.is_empty() {
        bail!("no captures supplied to picker");
    }
    #[cfg(target_os = "linux")]
    {
        wayland::run(captures, warmed, on_stitch)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (captures, warmed, on_stitch);
        bail!("picker not yet implemented on this platform");
    }
}

/// "screenshot of everything" (bare `awrf`, no flags): bounding box in
/// logical coords across every display, scaled by the highest
/// physical/logical ratio. gaps between monitors fill opaque black.
/// `on_stitch` runs against the assembled `Stitch` and bounding corners
pub fn capture_full<F, T>(
    captures: Vec<OutputCapture>,
    warmed: &render::Prewarmed,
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
    warmed: &render::Prewarmed,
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
    warmed: &render::Prewarmed,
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
        Some(RegionArg::Pick) => pick(captures, warmed, on_stitch),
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
    warmed: Option<&render::Prewarmed>,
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
    warmed: Option<&render::Prewarmed>,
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
