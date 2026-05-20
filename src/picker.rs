//! interactive region picker. backend-neutral state and input handling
//! live in `app`/`geom`/`input`/`toplevels`; per-platform glue (windowing,
//! event loop, native input) lives in `wayland` (today) or a future
//! `windows` sibling. `stitch` and `render` host shared GPU work used by
//! the picker and by the non-picker stitch paths in [`crate::pipeline`]

use anyhow::{Result, bail};

use crate::capture::OutputCapture;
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

/// interactive region picker. runs `on_stitch` against the assembled
/// `Stitch` and selection corners once the user releases; the closure
/// decides whether to build a Picture or stream directly to a writer.
/// `Ok(None)` on user cancel. `tooltip_space` controls which coordinate
/// space the picker's cursor/size readout reports in -- logical
/// (slurp-style) or physical (max-scale pixels)
pub(crate) fn pick<F, T>(
    captures: Vec<OutputCapture>,
    warmed: &Prewarmed,
    tooltip_space: CoordinateSpace,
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
        wayland::run(captures, warmed, tooltip_space, on_stitch)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (captures, warmed, tooltip_space, on_stitch);
        bail!("picker not yet implemented on this platform");
    }
}
