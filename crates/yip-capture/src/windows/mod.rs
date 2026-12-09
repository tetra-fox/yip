//! windows capture backend
//!
//! `ready_outputs` enumerates monitors through the win32 GDI + HiDPI apis.
//! `capture_outputs` grabs whole monitors via DXGI desktop duplication (shm
//! only). `capture_toplevel` grabs a single window via PrintWindow.
//! `start_background_capture` prefetches the desktop grab on a thread so it
//! overlaps the wgpu prewarm

use anyhow::{Result, anyhow};
use windows::Win32::Foundation::HWND;

use crate::{
  Capturer, OutputCapture, OutputDelivery, OutputInfo, OutputRequest, ToplevelInfo, WindowHandle,
};

mod cursor;
mod dda;
mod dpi;
mod monitor;
mod window;

// the continuous duplication stream backs the recording frame source
pub use dda::DuplicationStream;

/// an in-flight [`WindowsCapturer::start_background_capture`]
///
/// joined by the matching `capture_outputs`
struct PendingCapture {
  ids: Vec<u64>,
  include_cursor: bool,
  handle: std::thread::JoinHandle<Result<Vec<OutputCapture>>>,
}

pub(crate) struct WindowsCapturer {
  /// prefetched desktop capture running alongside the wgpu prewarm
  ///
  /// `capture_outputs` joins it when the requested outputs match
  pending: Option<PendingCapture>,
}

impl WindowsCapturer {
  pub(crate) fn new() -> Self {
    // must precede any monitor query so rects/sizes come back in
    // physical pixels and per-monitor dpi is meaningful
    dpi::ensure_per_monitor_v2();
    Self { pending: None }
  }
}

/// captures every listed output to shm through one DDA duplicator
///
/// draws the OS cursor onto the monitor it sits over when `include_cursor` is
/// set (DDA itself omits the cursor)
fn capture_all(outputs: &[OutputInfo], include_cursor: bool) -> Result<Vec<OutputCapture>> {
  let dupl = dda::Duplicator::new()?;
  outputs
    .iter()
    .map(|info| {
      let mut frame = dupl.capture(info.id)?;
      if include_cursor {
        cursor::composite(&mut frame, info);
      }
      Ok(OutputCapture::from_shm_frame(info, frame))
    })
    .collect()
}

impl Capturer for WindowsCapturer {
  fn ready_outputs(&mut self) -> Result<Vec<OutputInfo>> {
    Ok(monitor::enumerate())
  }

  fn start_background_capture(&mut self, outputs: &[OutputInfo], include_cursor: bool) {
    let owned = outputs.to_vec();
    let ids = owned.iter().map(|o| o.id).collect();
    tracing::debug!(
      outputs = owned.len(),
      cursor = include_cursor,
      "background capture started"
    );
    // the DDA path is d3d11 + cpu readback, independent of wgpu, so it can
    // run while the prewarm builds the d3d12 device and pipelines
    self.pending = Some(PendingCapture {
      ids,
      include_cursor,
      handle: std::thread::spawn(move || capture_all(&owned, include_cursor)),
    });
  }

  #[tracing::instrument(
    level = "debug",
    name = "capture_outputs",
    skip_all,
    fields(outputs = request.outputs.len(), cursor = request.include_cursor)
  )]
  fn capture_outputs(&mut self, request: OutputRequest<'_>) -> Result<Vec<OutputCapture>> {
    // windows produces only shm (cpu rgba). a GpuPreferred request takes
    // the same path and downstream uploads it
    let request_ids: Vec<u64> = request.outputs.iter().map(|o| o.id).collect();
    if let Some(p) = self.pending.take() {
      // the prefetch is reusable only if it captured the same outputs and
      // made the same cursor choice
      if p.ids == request_ids && p.include_cursor == request.include_cursor {
        tracing::debug!("joining the background capture");
        return p
          .handle
          .join()
          .map_err(|_| anyhow!("background capture thread panicked"))?;
      }
      // the thread may still hold duplications of these outputs, and
      // DuplicateOutput refuses a second one from the same process. its
      // result is for another output set or cursor choice, so it goes unused
      tracing::debug!("background capture doesn't match the request, capturing again");
      if p.handle.join().is_err() {
        tracing::debug!("stale background capture thread panicked");
      }
    }
    capture_all(request.outputs, request.include_cursor)
  }

  fn enumerate_toplevels(&mut self) -> Vec<ToplevelInfo> {
    // window geometry for the picker comes from picker::toplevels::windows
    // (EnumWindows). this capturer-side list is only used by wayland's
    // identifier matching, so it stays empty
    Vec::new()
  }

  #[tracing::instrument(level = "debug", name = "capture_toplevel", skip_all, fields(?handle))]
  fn capture_toplevel(
    &mut self,
    handle: &WindowHandle,
    _delivery: OutputDelivery<'_>,
    _include_cursor: bool,
  ) -> Result<OutputCapture> {
    let WindowHandle::Win32 { hwnd } = *handle;
    let frame = window::capture_window(HWND(hwnd as *mut std::ffi::c_void))?;
    Ok(OutputCapture::from_toplevel_frame(frame))
  }
}
