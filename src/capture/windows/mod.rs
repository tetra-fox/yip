//! windows capture backend. `ready_outputs` enumerates monitors through
//! the win32 GDI + HiDPI apis; the output-capture path (Windows.Graphics.
//! Capture + d3d11 readback) lands next. per-window capture (toplevels)
//! is picker-era work and stubbed out for now

use anyhow::{Result, bail};

use crate::capture::{
    Capturer, OutputCapture, OutputDelivery, OutputInfo, OutputRequest, ToplevelInfo, WindowHandles,
};

mod dpi;
mod monitor;

/// windows [`Capturer`]. holds no live session yet: monitor enumeration is
/// stateless per call and the capture path will own its d3d11 device here
pub struct WindowsCapturer {}

impl WindowsCapturer {
    pub fn new() -> Result<Self> {
        // must precede any monitor query so rects/sizes come back in
        // physical pixels and per-monitor dpi is meaningful
        dpi::ensure_per_monitor_v2();
        Ok(Self {})
    }
}

impl Capturer for WindowsCapturer {
    fn ready_outputs(&mut self) -> Vec<OutputInfo> {
        monitor::enumerate()
    }

    fn capture_outputs(&mut self, _request: OutputRequest<'_>) -> Result<Vec<OutputCapture>> {
        bail!("windows output capture not implemented yet")
    }

    fn enumerate_toplevels(&mut self) -> Vec<ToplevelInfo> {
        // no per-window capture protocol yet; the picker falls back to
        // crop-from-desktop
        Vec::new()
    }

    fn capture_toplevel(
        &mut self,
        _handles: &WindowHandles,
        _delivery: OutputDelivery<'_>,
        _include_cursor: bool,
    ) -> Result<OutputCapture> {
        bail!("windows toplevel capture not implemented yet")
    }
}
