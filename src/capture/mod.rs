//! Screen capture abstraction. Backends impl [`Capturer`] under
//! [`wayland`] (and future `windows`); core code talks to the trait.

use anyhow::Result;

use crate::image::Picture;
use crate::picker::OutputCapture;
use crate::picker::render::Prewarmed;

#[cfg(target_os = "linux")]
pub mod dmabuf;

#[cfg(target_os = "linux")]
pub mod wayland;

/// Backend-neutral output metadata in compositor logical (VD) pixels.
#[derive(Clone, Debug)]
pub struct OutputInfo {
    /// Stable per-session opaque id. (Wayland: `wl_registry` global_name.
    /// Windows: `HMONITOR` cast.) Don't compare across backends or persist.
    pub id: u64,
    pub name: Option<String>,
    pub logical_x: i32,
    pub logical_y: i32,
    pub logical_width: i32,
    pub logical_height: i32,
}

/// Enumerate + capture outputs. `&mut self` so the impl can own its
/// event queue / capture session / etc. behind the trait.
pub trait Capturer {
    /// Currently-ready outputs. Re-read per request for hot-plug.
    fn ready_outputs(&mut self) -> Vec<OutputInfo>;

    /// Whether [`Self::capture_all`] can take the zero-copy path. Reserved
    /// for callers that want to skip the dmabuf attempt (e.g. profiling).
    #[allow(dead_code)]
    fn dmabuf_available(&self) -> bool;

    /// SHM-only capture path. Slower than dmabuf but always available.
    /// Used by `-d X` (no GPU readback needed - already CPU-side bytes).
    fn capture_shm(&mut self, outputs: &[OutputInfo]) -> Result<Vec<Picture>>;

    /// Dmabuf-preferred with shm fallback. `warmed` is needed to query
    /// the vulkan adapter's supported dmabuf modifiers.
    fn capture_all(
        &mut self,
        outputs: &[OutputInfo],
        warmed: &Prewarmed,
    ) -> Result<Vec<OutputCapture>>;
}

#[cfg(target_os = "linux")]
pub fn new_for_platform() -> Result<Box<dyn Capturer>> {
    Ok(Box::new(wayland::WaylandCapturer::new()?))
}
