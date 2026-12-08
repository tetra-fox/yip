//! interactive region picker
//!
//! backend-neutral state and input handling live in `state`, `app`, `geom`, `input` and
//! `toplevels`. `render` derives each frame's uniforms and tooltip and draws them on the GPU.
//! per-platform glue (windowing, event loop, native input) lives in `wayland` and `windows`. the
//! GPU stitch the picker hands its selection to lives in [`crate::stitch`], shared with the
//! non-picker capture paths

use anyhow::{Result, bail};

use crate::gpu::Prewarmed;
use crate::picker::state::PickerMode;
use crate::stitch::Stitch;
use yip_capture::CoordinateSpace;
use yip_capture::{OutputCapture, Rect, ToplevelInfo, WindowHandle};

pub(crate) mod app;
pub(crate) mod geom;
pub(crate) mod input;
pub(crate) mod render;
pub(crate) mod state;
pub(crate) mod toplevels;

/// COSMIC toplevel queries the recording panel uses to follow a window
#[cfg(target_os = "linux")]
pub use toplevels::cosmic::CosmicSource;
/// hyprland IPC queries the recording panel uses to follow a window
#[cfg(target_os = "linux")]
pub use toplevels::hyprland::HyprlandSource;
/// sway IPC queries the recording panel uses to follow a window
#[cfg(target_os = "linux")]
pub use toplevels::sway::SwaySource;

// `cfg(target_os = "linux")` stands in for `cfg(wayland)`. Rust has no
// Wayland cfg and X11 is out of scope
#[cfg(target_os = "linux")]
pub(crate) mod wayland;

#[cfg(target_os = "windows")]
pub(crate) mod windows;

/// smallest width or height the encoder takes, in physical pixels
///
/// lives here so the recording picker can turn a smaller drag down before
/// the overlay closes
pub const MIN_RECORD_SIDE_PX: u32 = 16;

/// what the picker hands back to the pipeline on a successful selection
///
/// `stitch` holds the uploaded monitor captures that gpu_stitch crops from.
/// `rect` is the selection in logical coords. with a
/// `handle`, the pipeline tries `Capturer::capture_toplevel(handle)` first and
/// falls back to stitching the rect on failure
pub struct Picked {
  pub stitch: Stitch,
  pub rect: Rect,
  pub handle: Option<WindowHandle>,
}

/// which mode the picker opens in, from the `-i`, `-I` or `-D` flag
///
/// `Region` opens in drag mode, `Display` in display-snap mode
#[derive(Copy, Clone, Debug)]
pub enum InitialMode {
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

/// runs the live-desktop picker for recording
///
/// no captures are taken, the desktop shows through the dim. placements are
/// built here from the output list so their geometry can't drift from what
/// the screenshot path feeds the same machinery
pub fn pick_for_recording(
  outputs: &[yip_capture::OutputInfo],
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
      source: yip_capture::OutputSource::Shm(Vec::new()),
      transform: yip_capture::BufferTransform::Normal,
    })
    .collect();
  pick(
    captures,
    warmed,
    tooltip_space,
    InitialMode::Region,
    toplevels,
    Scene::Recording,
  )
}

/// what the picker shows under its dim, and what the pick is for
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scene {
  /// a screenshot, over frozen captures
  Screenshot,
  /// a recording, over the live desktop
  ///
  /// the drag keeps to one monitor with even sides, since one encoder takes
  /// one fixed size
  Recording,
  /// a recording over frozen captures, where the picker's surfaces can't
  /// show the desktop through them (GNOME)
  FrozenRecording,
}

impl Scene {
  /// whether the picker shows its captures rather than the live desktop
  pub(crate) const fn frozen(self) -> bool {
    match self {
      Self::Screenshot | Self::FrozenRecording => true,
      Self::Recording => false,
    }
  }

  /// whether the recording drag rules apply
  pub(crate) const fn recording(self) -> bool {
    match self {
      Self::Recording | Self::FrozenRecording => true,
      Self::Screenshot => false,
    }
  }
}

/// runs the interactive picker over `captures`
///
/// returns the selected rect and the stitch resources on release, `Ok(None)`
/// on cancel. `tooltip_space` sets the cursor/size readout's space (logical
/// or physical max-scale). `toplevels` is the capturer's snapshot of mapped
/// wayland toplevels (empty without ext-foreign-toplevel-list-v1), used to
/// attach an identifier to each window-mode rect and ignored in display mode
#[tracing::instrument(
  level = "debug",
  name = "picker",
  skip_all,
  fields(outputs = captures.len(), toplevels = toplevels.len())
)]
pub fn pick(
  captures: Vec<OutputCapture>,
  warmed: &Prewarmed,
  tooltip_space: CoordinateSpace,
  initial_mode: InitialMode,
  toplevels: Vec<ToplevelInfo>,
  scene: Scene,
) -> Result<Option<Picked>> {
  if captures.is_empty() {
    bail!("no captures supplied to picker");
  }
  tracing::info!(?initial_mode, ?scene, "picker opened");
  let picked = run_backend(
    captures,
    warmed,
    tooltip_space,
    initial_mode,
    toplevels,
    scene,
  );
  match &picked {
    Ok(Some(p)) => tracing::info!(rect = ?p.rect, window = p.handle.is_some(), "picker selected"),
    Ok(None) => tracing::info!("picker cancelled"),
    // the caller reports the error
    Err(_) => {}
  }
  picked
}

/// runs the platform's picker backend
fn run_backend(
  captures: Vec<OutputCapture>,
  warmed: &Prewarmed,
  tooltip_space: CoordinateSpace,
  initial_mode: InitialMode,
  toplevels: Vec<ToplevelInfo>,
  scene: Scene,
) -> Result<Option<Picked>> {
  #[cfg(target_os = "linux")]
  {
    wayland::run(
      captures,
      warmed,
      tooltip_space,
      initial_mode.into(),
      toplevels,
      scene,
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
      scene,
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
      scene,
    );
    bail!("picker not yet implemented on this platform");
  }
}
