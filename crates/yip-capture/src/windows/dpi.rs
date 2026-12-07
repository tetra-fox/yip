//! process dpi awareness
//!
//! per-monitor-v2 makes the monitor apis report physical pixels and lets each
//! monitor's dpi be queried. the capture geometry and the picker overlays rely
//! on it

use windows::Win32::Foundation::ERROR_ACCESS_DENIED;
use windows::Win32::UI::HiDpi::{
  DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};

/// opts the process into per-monitor-v2 dpi awareness
///
/// idempotent in effect: a later call fails with ERROR_ACCESS_DENIED because
/// the first already set it, and that error is ignored
pub(super) fn ensure_per_monitor_v2() {
  // SAFETY: no preconditions. the call only sets a process-wide flag
  let set = unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
  if let Err(e) = set
    && e.code() != ERROR_ACCESS_DENIED.to_hresult()
  {
    tracing::warn!("setting per-monitor-v2 dpi awareness failed: {e}");
  }
}
