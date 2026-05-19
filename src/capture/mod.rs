//! screen capture abstraction. backends impl [`Capturer`] under
//! [`wayland`] (and future `windows`). core code talks to the trait

use anyhow::Result;

use crate::image::Picture;
use crate::picker::OutputCapture;
use crate::picker::render::Prewarmed;

#[cfg(target_os = "linux")]
pub mod dmabuf;

#[cfg(target_os = "linux")]
pub mod wayland;

/// backend-neutral output metadata in compositor logical (VD) pixels
#[derive(Clone, Debug)]
pub struct OutputInfo {
    /// stable per-session opaque id. (Wayland: `wl_registry` global_name.
    /// Windows: `HMONITOR` cast.) don't compare across backends or persist
    pub id: u64,
    pub name: Option<String>,
    pub logical_x: i32,
    pub logical_y: i32,
    pub logical_width: i32,
    pub logical_height: i32,
}

/// enumerate + capture outputs. `&mut self` so the impl can own its
/// event queue / capture session / etc. behind the trait
pub trait Capturer {
    /// currently-ready outputs. re-read per request for hot-plug
    fn ready_outputs(&mut self) -> Vec<OutputInfo>;

    /// whether [`Self::capture_all`] can take the zero-copy path. reserved
    /// for callers that want to skip the dmabuf attempt (e.g. profiling)
    #[allow(dead_code)]
    fn dmabuf_available(&self) -> bool;

    /// SHM-only capture path. slower than dmabuf but always available.
    /// used by `-d X` (no GPU readback needed -- already CPU-side bytes).
    /// `include_cursor` -> protocol's `paint_cursors` option
    fn capture_shm(
        &mut self,
        outputs: &[OutputInfo],
        include_cursor: bool,
    ) -> Result<Vec<Picture>>;

    /// dmabuf-preferred with shm fallback. `warmed` is needed to query
    /// the vulkan adapter's supported dmabuf modifiers. `include_cursor`
    /// -> protocol's `paint_cursors` option
    fn capture_all(
        &mut self,
        outputs: &[OutputInfo],
        warmed: &Prewarmed,
        include_cursor: bool,
    ) -> Result<Vec<OutputCapture>>;
}

#[cfg(target_os = "linux")]
pub fn new_for_platform() -> Result<Box<dyn Capturer>> {
    Ok(Box::new(wayland::WaylandCapturer::new()?))
}
