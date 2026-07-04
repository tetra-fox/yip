//! interactive region picker. backend-neutral state and input handling
//! live in `app`/`geom`/`input`/`toplevels`; per-platform glue (windowing,
//! event loop, native input) lives in `wayland` (today) or a future
//! `windows` sibling. the GPU stitch the picker hands its selection to
//! lives in [`crate::stitch`], shared with the non-picker capture paths

use anyhow::{Result, bail};

use crate::capture::{OutputCapture, ToplevelInfo, WindowHandles};
use crate::cli::CoordinateSpace;
use crate::gpu::Prewarmed;
use crate::picker::render::PickerMode;
use crate::stitch::Stitch;

pub(crate) mod app;
pub(crate) mod geom;
pub(crate) mod input;
pub(crate) mod render;
pub(crate) mod toplevels;

// `cfg(target_os = "linux")` stands in for `cfg(wayland)`; Rust has no
// Wayland cfg and X11 is out of scope
#[cfg(target_os = "linux")]
pub(crate) mod wayland;

#[cfg(target_os = "windows")]
pub(crate) mod windows;

/// what the picker hands back to the pipeline on a successful selection.
/// `stitch` is the assembled desktop capture; `corner_a`/`corner_b` are
/// the selection rect in logical coords. when `handles` has at least one
/// id set, the pipeline tries `Capturer::capture_toplevel(handles)` first
/// and falls back to stitching the rect on failure
pub(crate) struct Picked {
    pub stitch: Stitch,
    pub corner_a: (f64, f64),
    pub corner_b: (f64, f64),
    pub handles: WindowHandles,
}

/// which sub-mode the picker opens in, from the `-i / -I / -D` flag.
/// drag is the default region-pick; display starts in display-snap mode
#[derive(Copy, Clone, Debug)]
pub(crate) enum InitialMode {
    Region,
    Display,
}

impl From<InitialMode> for PickerMode {
    fn from(m: InitialMode) -> Self {
        match m {
            InitialMode::Region => Self::Drag,
            InitialMode::Display => Self::Display,
        }
    }
}

/// live-desktop picker for recording: no captures, the desktop shows
/// through the dim. placements are built here from the output list so
/// their geometry can't drift from what the screenshot path feeds the
/// same machinery
pub(crate) fn pick_for_recording(
    outputs: &[crate::capture::OutputInfo],
    toplevels: Vec<ToplevelInfo>,
    warmed: &Prewarmed,
    tooltip_space: CoordinateSpace,
) -> Result<Option<Picked>> {
    let captures = outputs
        .iter()
        .map(|o| OutputCapture {
            physical_size: (o.physical_width, o.physical_height),
            logical_origin: (o.logical_x, o.logical_y),
            logical_size: (o.logical_width as u32, o.logical_height as u32),
            name: o.name.clone(),
            // no pixels: the overlay shows the live desktop through it
            source: crate::capture::OutputSource::Shm(Vec::new()),
            y_invert: false,
        })
        .collect();
    pick(
        captures,
        warmed,
        tooltip_space,
        InitialMode::Region,
        toplevels,
        false,
    )
}

/// interactive picker. returns the user's selection (rect plus assembled
/// stitch) on press-release, `Ok(None)` on cancel. `tooltip_space` sets
/// the cursor/size readout's space (logical or physical max-scale).
/// `toplevels` is the capturer's snapshot of mapped wayland toplevels
/// (empty without ext-foreign-toplevel-list-v1), used to attach an
/// identifier to each window-mode rect and ignored in display mode
pub(crate) fn pick(
    captures: Vec<OutputCapture>,
    warmed: &Prewarmed,
    tooltip_space: CoordinateSpace,
    initial_mode: InitialMode,
    toplevels: Vec<ToplevelInfo>,
    freeze: bool,
) -> Result<Option<Picked>> {
    if captures.is_empty() {
        bail!("no captures supplied to picker");
    }
    #[cfg(target_os = "linux")]
    {
        wayland::run(
            captures,
            warmed,
            tooltip_space,
            initial_mode.into(),
            toplevels,
            freeze,
        )
    }
    #[cfg(target_os = "windows")]
    {
        windows::run(
            captures,
            warmed,
            tooltip_space,
            initial_mode.into(),
            toplevels,
            freeze,
        )
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        let _ = (
            captures,
            warmed,
            tooltip_space,
            initial_mode,
            toplevels,
            freeze,
        );
        bail!("picker not yet implemented on this platform");
    }
}
