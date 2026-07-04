//! windows capture backend. `ready_outputs` enumerates monitors through the
//! win32 GDI + HiDPI apis; `capture_outputs` grabs whole monitors via DXGI
//! desktop duplication (shm only); `capture_toplevel` grabs a single window
//! via PrintWindow. `start_background_capture` prefetches the desktop grab on
//! a thread so it overlaps the wgpu prewarm

use anyhow::{Context, Result, anyhow};
use windows::Win32::Foundation::HWND;

use crate::capture::{
    Capturer, OutputCapture, OutputDelivery, OutputInfo, OutputRequest, ToplevelInfo, WindowHandles,
};

mod dda;
mod dpi;
mod monitor;
mod window;

/// an in-flight [`WindowsCapturer::start_background_capture`], joined by the
/// matching `capture_outputs`
struct PendingCapture {
    ids: Vec<u64>,
    handle: std::thread::JoinHandle<Result<Vec<OutputCapture>>>,
}

pub struct WindowsCapturer {
    /// prefetched desktop capture running concurrently with the wgpu prewarm.
    /// `capture_outputs` joins it when the requested outputs match
    pending: Option<PendingCapture>,
}

impl WindowsCapturer {
    pub fn new() -> Result<Self> {
        // must precede any monitor query so rects/sizes come back in
        // physical pixels and per-monitor dpi is meaningful
        dpi::ensure_per_monitor_v2();
        Ok(Self { pending: None })
    }
}

/// capture every listed output to shm through one DDA duplicator
fn capture_all(outputs: &[OutputInfo]) -> Result<Vec<OutputCapture>> {
    let dupl = dda::Duplicator::new()?;
    outputs
        .iter()
        .map(|info| {
            let frame = dupl.capture(info.id)?;
            Ok(OutputCapture::from_shm_frame(info, frame))
        })
        .collect()
}

impl Capturer for WindowsCapturer {
    fn ready_outputs(&mut self) -> Vec<OutputInfo> {
        monitor::enumerate()
    }

    fn start_background_capture(&mut self, outputs: &[OutputInfo]) {
        let owned = outputs.to_vec();
        let ids = owned.iter().map(|o| o.id).collect();
        // the DDA path is d3d11 + cpu readback, independent of wgpu, so it can
        // run while the prewarm builds the d3d12 device and pipelines
        self.pending = Some(PendingCapture {
            ids,
            handle: std::thread::spawn(move || capture_all(&owned)),
        });
    }

    fn capture_outputs(&mut self, request: OutputRequest<'_>) -> Result<Vec<OutputCapture>> {
        // windows produces only shm (cpu rgba); a GpuPreferred request takes
        // the same path and downstream uploads it. DDA excludes the cursor, so
        // include_cursor has no effect yet
        let request_ids: Vec<u64> = request.outputs.iter().map(|o| o.id).collect();
        if let Some(p) = self.pending.take() {
            if p.ids == request_ids {
                return p
                    .handle
                    .join()
                    .map_err(|_| anyhow!("background capture thread panicked"))?;
            }
            // request differs from the prefetch; its result is dropped and we
            // capture fresh below
        }
        capture_all(request.outputs)
    }

    fn enumerate_toplevels(&mut self) -> Vec<ToplevelInfo> {
        // window geometry for the picker comes from picker::toplevels::windows
        // (EnumWindows); this capturer-side list is only used by wayland's
        // identifier matching, so it stays empty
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
