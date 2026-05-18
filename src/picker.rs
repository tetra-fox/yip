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

// Picker windowing backends. The Linux backend uses wlr-layer-shell;
// `cfg(target_os = "linux")` stands in for `cfg(wayland)` because Rust
// doesn't have a Wayland cfg flag — and that's fine since X11 is out of
// scope (see README). A Windows backend slots in as a parallel
// `#[cfg(target_os = "windows")] pub(crate) mod windows;` below.
#[cfg(target_os = "linux")]
pub(crate) mod wayland;

pub(crate) use render::{Prewarmed, prewarm};

use stitch::{create_headless_stitch, gpu_stitch};

/// Per-monitor source pixels for the picker. Either CPU-side RGBA bytes
/// (the shm capture path uploads via `queue.write_texture`) or a backend
/// GPU-shared handle the compositor wrote into directly (we import it as
/// a wgpu Texture with zero CPU touches). One enum per output so the
/// picker can mix sources, even though in practice all outputs come from
/// the same path per capture batch.
///
/// The GPU-shared variants are cfg-gated per OS because their payload
/// types are inherently OS-specific (Linux dmabuf fd; Windows would add
/// a `SharedTexture(...)` variant carrying an NT shared handle). Match
/// sites need to mirror the cfg branching — there are only a handful;
/// see [`crate::picker::stitch::upload_screenshots`] for the consumer.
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
}

impl OutputCapture {
    /// Build an `OutputCapture` from a neutral [`OutputInfo`] plus an
    /// SHM-decoded `Picture`.
    pub fn from_shm_frame(info: &OutputInfo, frame: Picture) -> Self {
        Self {
            physical_size: (frame.width, frame.height),
            logical_origin: (info.logical_x, info.logical_y),
            logical_size: (info.logical_width as u32, info.logical_height as u32),
            name: info.name.clone(),
            source: OutputSource::Shm(frame.rgba),
        }
    }

    /// Build an `OutputCapture` from a neutral [`OutputInfo`] plus an
    /// imported dmabuf. Linux-only because dmabufs are. Windows backends
    /// would add a sibling `from_shared_texture` for their GPU-shared
    /// handles.
    #[cfg(target_os = "linux")]
    pub(crate) fn from_dmabuf(info: &OutputInfo, handle: DmabufHandle) -> Self {
        Self {
            physical_size: (handle.width, handle.height),
            logical_origin: (info.logical_x, info.logical_y),
            logical_size: (info.logical_width as u32, info.logical_height as u32),
            name: info.name.clone(),
            source: OutputSource::Dmabuf(handle),
        }
    }

    /// Consume this capture, returning its shm bytes wrapped as a `Picture`
    /// if it has any. Returns `None` for dmabuf-source captures — there's no
    /// cheap path to a CPU-side `Picture` without a GPU readback, so callers
    /// for whom that matters (the single-display fast path) should fall back
    /// to a fresh shm capture instead.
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

    /// physical-per-logical scale ratio (for fractional scaling the x and y
    /// ratios match, but compute both to stay correct under odd configurations).
    pub(crate) fn physical_per_logical(&self) -> (f64, f64) {
        (
            self.physical_size.0 as f64 / self.logical_size.0 as f64,
            self.physical_size.1 as f64 / self.logical_size.1 as f64,
        )
    }

    pub(crate) fn logical_intersects(&self, min_x: f64, min_y: f64, max_x: f64, max_y: f64) -> bool {
        let (cx, cy, cw, ch) = self.logical_rect();
        cx < max_x && cx + cw > min_x && cy < max_y && cy + ch > min_y
    }

    /// Largest per-monitor physical-per-logical scale across `placements`.
    /// Used to translate between the user-facing physical-pixel coord system
    /// (what `-r x,y,w,h` accepts and what the tooltip shows) and the
    /// internal logical-pixel coord system that all picker math uses.
    /// Returns 1.0 for an empty slice as a safe identity.
    pub(crate) fn global_scale(placements: &[Self]) -> f64 {
        placements
            .iter()
            .map(|p| p.physical_per_logical().0)
            .fold(1.0_f64, f64::max)
    }

    /// Bounding box `(min_x, min_y, max_x, max_y)` over a slice of placements
    /// in compositor logical coords. `None` only if the slice is empty.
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

/// Background-thread handle that warms up the wgpu instance/adapter/device
/// while the caller does other work (e.g. capture-backend setup). Call [`Self::wait`]
/// to block until the device is ready (cheap if already done).
pub struct Prewarm {
    handle: JoinHandle<Result<render::Prewarmed>>,
}

impl Prewarm {
    /// Block until prewarm finishes; returns the ready wgpu state. The dmabuf
    /// capture path needs this early (to query driver-supported modifiers),
    /// which costs the parallelism between wgpu init + capture-backend
    /// setup — usually fine because backend setup is ~ms while prewarm
    /// is ~10-80ms.
    pub fn wait(self) -> Result<render::Prewarmed> {
        self.handle
            .join()
            .map_err(|_| anyhow!("wgpu prewarm thread panicked"))?
    }
}

/// Spawn a thread that initializes wgpu. Call as early as possible if you know
/// you'll use the picker; ~30-80ms of vulkan-loader + adapter selection then
/// runs in parallel with capture-backend setup + first capture.
pub fn start_prewarm() -> Prewarm {
    Prewarm {
        handle: std::thread::spawn(render::prewarm),
    }
}

/// Run the interactive region picker. Spawns one fullscreen overlay per
/// capture, shows the captures dimmed, and returns the user's region
/// stitched into a single Picture. Returns `Ok(None)` if the user
/// cancels.
///
/// Backend-specific surface roles (wlr-layer-shell on Linux; transparent
/// topmost HWND planned for Windows) live behind the `picker/<backend>/`
/// modules — this function dispatches via `cfg(target_os)`.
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


/// Stitch every captured display into one image at native resolution. No
/// picker UI; just the GPU stitch path. Used when the user runs `tinysnap`
/// with no -d (no specific display) and no -r (no region) — the natural
/// "screenshot of everything" intent.
///
/// Output dimensions = bounding box across all displays in compositor logical
/// coords, scaled by the highest physical-per-logical ratio so HiDPI monitors
/// land at native res. Gaps between monitors are filled with opaque black.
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

/// Stitch a specific rect specified in *physical* pixels (matching the
/// picker tooltip and the captured PNG's dimensions). The rect may cross
/// display boundaries; gaps between displays are filled with opaque black.
/// Returns `Err` if the rect doesn't intersect any display.
///
/// Internally we convert physical → logical via the global max scale
/// (intersection-specific scale would create a chicken-and-egg with the
/// intersection check); for homogeneous-scale setups this is exact, and for
/// mixed-scale setups it stretches lower-scale monitors to the highest
/// scale, matching what gpu_stitch already does for the output buffer.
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
             run `tinysnap` with no args to see what's captured)",
            r.x, r.y, r.w, r.h,
        );
    }
    gpu_stitch(&stitch.stitch_ctx(), (x0, y0), (x1, y1))?
        .ok_or_else(|| anyhow!("region stitch returned no pixels"))
}

/// Run the right capture+stitch pipeline for this `Cli` and return the
/// resulting image. Used by both the one-shot ([`crate::main`]) and the
/// daemon ([`crate::daemon::server`]) so the four-way decision (picker /
/// full / region / single-display) lives in exactly one place.
///
/// - `Ok(Some(pic))` — finished capture.
/// - `Ok(None)`      — picker mode and the user cancelled. Caller should exit 1.
/// - `Err(e)`        — capture/stitch/picker failure.
///
/// `cached` is for the daemon's hint-driven pre-capture; one-shot passes
/// `None`. When provided, multi-output paths reuse it directly; the `-d X`
/// path uses it only if the cached entry at that index is shm-backed
/// (dmabuf would need a GPU readback we don't want to pay for here).
///
/// `warmed` is required for any path that touches wgpu (picker, full,
/// region). Callers that avoid the prewarm cost for `-d X` can pass
/// `None`; this function returns an internal error if a wgpu-using path
/// receives `None`.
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

    // Picker takes precedence; -d is ignored in picker mode (see CLI doc on
    // [`crate::cli::Cli::display`]).
    if matches!(cli.region, Some(RegionArg::Pick)) {
        let warmed = warmed.context("internal: wgpu prewarm required for picker mode")?;
        let captures = match cached {
            Some(c) => c,
            None => capturer.capture_all(outputs, warmed)?,
        };
        return pick(captures, warmed);
    }

    // -d X: single-display shm fast path. No wgpu.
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
            None => capturer
                .capture_shm(std::slice::from_ref(info))?
                .into_iter()
                .next()
                .unwrap(),
        };
        return Ok(Some(frame));
    }

    // No -d, no Pick: full-desktop (no flags) or explicit-region. Both
    // route through the GPU stitch path.
    let warmed = warmed.context("internal: wgpu prewarm required for stitch")?;
    let captures = match cached {
        Some(c) => c,
        None => capturer.capture_all(outputs, warmed)?,
    };
    let picture = match &cli.region {
        Some(RegionArg::Explicit(r)) => capture_region(captures, warmed, r)?,
        None => capture_full(captures, warmed)?,
        Some(RegionArg::Pick) => unreachable!("handled above"),
    };
    Ok(Some(picture))
}
