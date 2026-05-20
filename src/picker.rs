//! interactive region picker. backend-neutral state and input handling
//! live in `app`/`geom`/`input`/`toplevels`; per-platform glue (windowing,
//! event loop, native input) lives in `wayland` (today) or a future
//! `windows` sibling. `stitch` and `render` host shared GPU work used by
//! the picker and by the non-picker stitch paths in [`crate::pipeline`]

use anyhow::{Result, bail};

use crate::capture::{OutputCapture, ToplevelInfo, WindowHandles};
use crate::cli::CoordinateSpace;
use crate::gpu::Prewarmed;
use crate::picker::stitch::Stitch;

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

/// what the picker hands back to the pipeline on a successful selection.
/// `stitch` is the assembled desktop capture; `corner_a`/`corner_b` are
/// the selection rect in logical coords. `handles` carries any window
/// identifiers the picker resolved -- when at least one is set the
/// pipeline tries `Capturer::capture_toplevel(handles)` first and falls
/// back to stitching the rect on any failure
pub(crate) struct Picked {
    pub stitch: Stitch,
    pub corner_a: (f64, f64),
    pub corner_b: (f64, f64),
    pub handles: WindowHandles,
}

/// interactive region picker. returns the user's selection (rect plus
/// the assembled stitch) on press-release, `Ok(None)` on cancel.
/// `tooltip_space` controls which coordinate space the picker's
/// cursor/size readout reports in -- logical (slurp-style) or physical
/// (max-scale pixels). `toplevels` is the capturer's snapshot of
/// currently-mapped wayland toplevels (empty when the compositor
/// doesn't expose ext-foreign-toplevel-list-v1); the picker uses it
/// to attach an identifier to each window-mode rect
pub(crate) fn pick(
    captures: Vec<OutputCapture>,
    warmed: &Prewarmed,
    tooltip_space: CoordinateSpace,
    toplevels: Vec<ToplevelInfo>,
) -> Result<Option<Picked>> {
    if captures.is_empty() {
        bail!("no captures supplied to picker");
    }
    #[cfg(target_os = "linux")]
    {
        wayland::run(captures, warmed, tooltip_space, toplevels)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (captures, warmed, tooltip_space, toplevels);
        bail!("picker not yet implemented on this platform");
    }
}
