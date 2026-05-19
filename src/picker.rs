use std::thread::JoinHandle;

use anyhow::{Context, Result, anyhow, bail};

#[cfg(target_os = "linux")]
use crate::capture::dmabuf::DmabufHandle;
use crate::capture::{Capturer, OutputInfo};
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

use stitch::{create_headless_stitch, gpu_stitch};

/// per-monitor source pixels: CPU-side RGBA (shm) or a GPU-shared
/// handle imported into wgpu zero-copy. GPU variants are OS-specific --
/// today only Linux dmabuf, Windows would add `SharedTexture(_)`
pub enum OutputSource {
    Shm(Vec<u8>),
    #[cfg(target_os = "linux")]
    Dmabuf(DmabufHandle),
}

pub struct OutputCapture {
    /// capture buffer dimensions in physical pixels
    pub physical_size: (u32, u32),
    /// top-left of the monitor in compositor logical coords (from xdg-output)
    pub logical_origin: (i32, i32),
    /// monitor dimensions in compositor logical coords (from xdg-output)
    pub logical_size: (u32, u32),
    pub name: Option<String>,
    pub source: OutputSource,
    /// true if the underlying buffer is y-inverted relative to the
    /// compositor's logical orientation. shm captures flip CPU-side during
    /// decode so this stays false for them. set only on the dmabuf path,
    /// consumed by `upload_screenshots` which blits a flipped copy so
    /// downstream (stitch + picker) can treat the texture as natural
    pub y_invert: bool,
}

impl OutputCapture {
    pub fn from_shm_frame(info: &OutputInfo, frame: Picture) -> Self {
        Self {
            physical_size: (frame.width, frame.height),
            logical_origin: (info.logical_x, info.logical_y),
            logical_size: (info.logical_width as u32, info.logical_height as u32),
            name: info.name.clone(),
            source: OutputSource::Shm(frame.rgba),
            y_invert: false,
        }
    }

    /// linux-only because dmabufs are. windows backends would add a
    /// sibling `from_shared_texture` for their GPU-shared handles
    #[cfg(target_os = "linux")]
    pub(crate) fn from_dmabuf(info: &OutputInfo, handle: DmabufHandle, y_invert: bool) -> Self {
        Self {
            physical_size: (handle.width, handle.height),
            logical_origin: (info.logical_x, info.logical_y),
            logical_size: (info.logical_width as u32, info.logical_height as u32),
            name: info.name.clone(),
            source: OutputSource::Dmabuf(handle),
            y_invert,
        }
    }

    /// `Some(picture)` for shm-backed captures, `None` for dmabuf
    /// (no cheap GPU->CPU readback -- callers re-capture as shm).
    pub fn into_shm_picture(self) -> Option<Picture> {
        match self.source {
            OutputSource::Shm(rgba) => Some(Picture {
                rgba,
                width: self.physical_size.0,
                height: self.physical_size.1,
            }),
            #[cfg(target_os = "linux")]
            OutputSource::Dmabuf(_) => None,
        }
    }

    /// (x, y, width, height) in compositor logical coords.
    pub(crate) fn logical_rect(&self) -> (f64, f64, f64, f64) {
        (
            self.logical_origin.0 as f64,
            self.logical_origin.1 as f64,
            self.logical_size.0 as f64,
            self.logical_size.1 as f64,
        )
    }

    /// per-axis physical/logical ratio. x and y match for normal fractional
    /// scaling. both computed to stay correct under odd configs
    pub(crate) fn physical_per_logical(&self) -> (f64, f64) {
        (
            self.physical_size.0 as f64 / self.logical_size.0 as f64,
            self.physical_size.1 as f64 / self.logical_size.1 as f64,
        )
    }

    pub(crate) fn logical_intersects(
        &self,
        min_x: f64,
        min_y: f64,
        max_x: f64,
        max_y: f64,
    ) -> bool {
        let (cx, cy, cw, ch) = self.logical_rect();
        cx < max_x && cx + cw > min_x && cy < max_y && cy + ch > min_y
    }

    /// max physical/logical scale across placements -- the conversion
    /// factor between user-facing physical pixels (`-r x,y,w,h`, tooltip)
    /// and internal logical pixels. 1.0 for an empty slice
    pub(crate) fn global_scale(placements: &[Self]) -> f64 {
        placements
            .iter()
            .map(|p| p.physical_per_logical().0)
            .fold(1.0_f64, f64::max)
    }

    /// bounding box `(min_x, min_y, max_x, max_y)` over a slice of placements
    /// in compositor logical coords. `None` only if the slice is empty
    pub(crate) fn bounding_rect(placements: &[Self]) -> Option<(f64, f64, f64, f64)> {
        let mut iter = placements.iter();
        let first = iter.next()?;
        let (x, y, w, h) = first.logical_rect();
        let (mut min_x, mut min_y, mut max_x, mut max_y) = (x, y, x + w, y + h);
        for p in iter {
            let (x, y, w, h) = p.logical_rect();
            min_x = min_x.min(x);
            min_y = min_y.min(y);
            max_x = max_x.max(x + w);
            max_y = max_y.max(y + h);
        }
        Some((min_x, min_y, max_x, max_y))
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

/// interactive region picker. returns the stitched selection, or
/// `Ok(None)` on user cancel. dispatches to `picker/<backend>/`
pub fn pick(captures: Vec<OutputCapture>, warmed: &render::Prewarmed) -> Result<Option<Picture>> {
    if captures.is_empty() {
        bail!("no captures supplied to picker");
    }
    #[cfg(target_os = "linux")]
    {
        wayland::run(captures, warmed)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (captures, warmed);
        bail!("picker not yet implemented on this platform");
    }
}

/// "screenshot of everything" (bare `awrf`, no flags): stitch every
/// display into one image at native res. output dims = bounding box in
/// logical coords × highest physical/logical ratio. gaps between
/// monitors fill opaque black
pub fn capture_full(captures: Vec<OutputCapture>, warmed: &render::Prewarmed) -> Result<Picture> {
    if captures.is_empty() {
        bail!("no captures supplied to capture_full");
    }
    let stitch = create_headless_stitch(captures, warmed)?;
    let (min_x, min_y, max_x, max_y) = OutputCapture::bounding_rect(stitch.placements())
        .expect("non-empty placements (checked above)");
    gpu_stitch(&stitch.stitch_ctx(), (min_x, min_y), (max_x, max_y))?
        .ok_or_else(|| anyhow!("full-desktop stitch returned no pixels (zero-size bounds?)"))
}

/// stitch a rect (in *physical* pixels, matching the picker tooltip
/// and saved PNG dims). may cross monitors. gaps fill opaque black.
/// `Err` if the rect doesn't intersect any display.
///
/// physical->logical conversion uses the global max scale (an
/// intersection-specific scale would chicken-and-egg the intersection
/// test). exact on homogeneous-scale setups. on mixed-scale setups it
/// stretches lower-scale monitors to match -- same thing gpu_stitch does
pub fn capture_region(
    captures: Vec<OutputCapture>,
    warmed: &render::Prewarmed,
    r: &Region,
) -> Result<Picture> {
    if captures.is_empty() {
        bail!("no captures supplied to capture_region");
    }
    let stitch = create_headless_stitch(captures, warmed)?;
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
    gpu_stitch(&stitch.stitch_ctx(), (x0, y0), (x1, y1))?
        .ok_or_else(|| anyhow!("region stitch returned no pixels"))
}

/// single entry for the 4-way pipeline decision (picker / full / region
/// / single-display). `Ok(None)` = picker cancelled (caller exits 1).
///
/// `cached` = daemon hint-cached captures (`None` for one-shot). `warmed`
/// is required except on `-d X` (single-display shm fast path)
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

    // picker takes precedence -- `-d` is ignored in picker mode (per CLI doc)
    if matches!(cli.region, Some(RegionArg::Pick)) {
        let warmed = warmed.context("internal: wgpu prewarm required for picker mode")?;
        let captures = match cached {
            Some(c) => c,
            None => capturer.capture_all(outputs, warmed, cli.include_cursor)?,
        };
        return pick(captures, warmed);
    }

    // -d X: single-display shm fast path. no wgpu
    if let Some(idx) = cli.display {
        let info = outputs.get(idx).with_context(|| {
            format!(
                "display index {idx} requested but only {} output(s) available",
                outputs.len(),
            )
        })?;
        let cached_shm = cached
            .and_then(|c| c.into_iter().nth(idx))
            .and_then(OutputCapture::into_shm_picture);
        let frame = match cached_shm {
            Some(p) => p,
            None => {
                // capture_shm always returns 1 result for a 1-element input
                capturer
                    .capture_shm(std::slice::from_ref(info), cli.include_cursor)?
                    .into_iter()
                    .next()
                    .unwrap()
            }
        };
        return Ok(Some(frame));
    }

    // no -d, no Pick: full-desktop (no flags) or explicit-region. both
    // route through the GPU stitch path
    let warmed = warmed.context("internal: wgpu prewarm required for stitch")?;
    let captures = match cached {
        Some(c) => c,
        None => capturer.capture_all(outputs, warmed, cli.include_cursor)?,
    };
    let picture = match &cli.region {
        Some(RegionArg::Explicit(r)) => capture_region(captures, warmed, r)?,
        None => capture_full(captures, warmed)?,
        Some(RegionArg::Pick) => unreachable!("handled above"),
    };
    Ok(Some(picture))
}
