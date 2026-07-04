//! windows capture backend. `ready_outputs` enumerates monitors through
//! the win32 GDI + HiDPI apis; the output-capture path (Windows.Graphics.
//! Capture + d3d11 readback) lands next. per-window capture (toplevels)
//! is picker-era work and stubbed out for now

use anyhow::{Context, Result};
use windows::Win32::Foundation::HWND;

use crate::capture::{
    Capturer, OutputCapture, OutputDelivery, OutputInfo, OutputRequest, ToplevelInfo, WindowHandles,
};

mod dda;
mod dpi;
mod monitor;
mod window;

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

    fn capture_outputs(&mut self, request: OutputRequest<'_>) -> Result<Vec<OutputCapture>> {
        // windows produces only shm (cpu rgba). a GpuPreferred request takes
        // the same path; downstream uploads the shm capture like any other.
        // DDA excludes the cursor, so include_cursor has no effect yet
        let dupl = dda::Duplicator::new()?;
        request
            .outputs
            .iter()
            .map(|info| {
                let frame = dupl.capture(info.id)?;
                Ok(OutputCapture::from_shm_frame(info, frame))
            })
            .collect()
    }

    fn enumerate_toplevels(&mut self) -> Vec<ToplevelInfo> {
        // no per-window capture protocol yet; the picker falls back to
        // crop-from-desktop
        Vec::new()
    }

    fn capture_toplevel(
        &mut self,
        handles: &WindowHandles,
        _delivery: OutputDelivery<'_>,
        _include_cursor: bool,
    ) -> Result<OutputCapture> {
        // PrintWindow grabs the window's own pixels; on failure the caller
        // falls back to cropping the desktop capture at the window rect
        let hwnd = handles.windows_hwnd.context("no window handle to capture")?;
        let frame = window::capture_window(HWND(hwnd as *mut std::ffi::c_void))?;
        Ok(OutputCapture::from_toplevel_frame(frame))
    }
}
