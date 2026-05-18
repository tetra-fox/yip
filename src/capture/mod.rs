//! Screen capture abstraction. Backend impls under [`wayland`] (and,
//! eventually, `windows`) do the platform-specific dirty work — wayland
//! protocols, gbm allocation, vulkan-hal dmabuf import,
//! Windows.Graphics.Capture, etc. Shared code calls them through the
//! [`Capturer`] trait so tinysnap's core never sees a `wl_*` type or
//! `HWND` directly.
//!
//! See memory:feedback-cross-platform-parity for the design rule.

use anyhow::Result;

use crate::image::Picture;
use crate::picker::OutputCapture;
use crate::picker::render::Prewarmed;

// dmabuf is a Linux concept (kernel-side buffer sharing via fd + DRM
// modifiers + vulkan-ash import). Windows uses NT shared handles
// instead, and would add a sibling module here when its backend lands.
#[cfg(target_os = "linux")]
pub mod dmabuf;

#[cfg(target_os = "linux")]
pub mod wayland;

/// Backend-neutral output metadata. Both axes of position and size are in
/// compositor logical (VD) pixels — the same space the picker uses for
/// hit-tests. Backends produce these from their native enumeration
/// (xdg-output on Wayland; `EnumDisplayMonitors` on Windows, etc.) and
/// keep their own private mapping from `id` back to a native handle.
#[derive(Clone, Debug)]
pub struct OutputInfo {
    /// Stable per-output identifier for this session. Treat as opaque —
    /// don't compare across backends, don't persist across runs.
    /// (Wayland: `wl_registry` `global_name`. Windows: `HMONITOR` cast.)
    pub id: u64,
    /// Human-readable name (e.g. `DP-1`, `HDMI-A-1`). `None` when the
    /// backend doesn't expose one yet.
    pub name: Option<String>,
    pub logical_x: i32,
    pub logical_y: i32,
    pub logical_width: i32,
    pub logical_height: i32,
}

/// Anything that can enumerate and capture the host's outputs. One impl
/// per backend; methods take `&mut self` so the impl owns all the
/// platform-specific plumbing (wayland event queue + state, Windows
/// graphics-capture session, etc.) internally — callers never see it.
pub trait Capturer {
    /// Snapshot of outputs ready to capture. Re-read on every request so
    /// hot-plug events are picked up automatically.
    fn ready_outputs(&mut self) -> Vec<OutputInfo>;

    /// True iff the zero-copy capture path is available (Wayland with
    /// linux-dmabuf-v1 + compatible compositor + a vulkan adapter that
    /// can import the modifier list). When false, [`Self::capture_all`]
    /// always returns shm-backed captures. Reserved for callers that
    /// want to skip the dmabuf attempt entirely (e.g. profiling); the
    /// daemon's hot path goes straight through `capture_all` and doesn't
    /// need it.
    #[allow(dead_code)]
    fn dmabuf_available(&self) -> bool;

    /// SHM-only capture path. Always works; always slower than dmabuf.
    /// Used by the `-d X` single-display fast path (no GPU readback
    /// needed because the output is already CPU-side bytes).
    fn capture_shm(&mut self, outputs: &[OutputInfo]) -> Result<Vec<Picture>>;

    /// Best-effort capture: try the zero-copy dmabuf path first, fall
    /// back to shm on any negotiation hiccup. Returns one
    /// [`OutputCapture`] per requested output, in matching order; each
    /// carries either shm bytes or a dmabuf handle the picker/stitch can
    /// import to wgpu without CPU touches. `warmed` is needed to query
    /// the vulkan adapter's supported dmabuf modifiers for negotiation.
    fn capture_all(
        &mut self,
        outputs: &[OutputInfo],
        warmed: &Prewarmed,
    ) -> Result<Vec<OutputCapture>>;
}

/// Build the right [`Capturer`] for the running platform.
#[cfg(target_os = "linux")]
pub fn new_for_platform() -> Result<Box<dyn Capturer>> {
    let cap = wayland::WaylandCapturer::new()?;
    Ok(Box::new(cap))
}
