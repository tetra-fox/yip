//! process dpi awareness
//!
//! per-monitor-v2 makes the monitor apis report physical pixels and lets each
//! monitor's dpi be queried. the capture geometry and the picker overlays rely
//! on it

use windows::Win32::Foundation::ERROR_ACCESS_DENIED;
use windows::Win32::UI::HiDpi::{
  AreDpiAwarenessContextsEqual, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
  GetThreadDpiAwarenessContext, SetProcessDpiAwarenessContext,
};

/// opts the process into per-monitor-v2 dpi awareness
///
/// ERROR_ACCESS_DENIED means the process default was set earlier, by a call, the
/// manifest or the exe's compatibility override. it warns when that default is
/// not per-monitor-v2, since monitor rects then come back dpi-scaled
pub(super) fn ensure_per_monitor_v2() {
  // SAFETY: no preconditions. the call only sets a process-wide flag
  let set = unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
  let Err(e) = set else {
    return;
  };
  if e.code() != ERROR_ACCESS_DENIED.to_hresult() {
    tracing::warn!("setting per-monitor-v2 dpi awareness failed: {e}");
    return;
  }
  // SAFETY: no preconditions. both are dpi awareness context handles, the
  // thread's own and a predefined one
  let in_force = unsafe {
    AreDpiAwarenessContextsEqual(
      GetThreadDpiAwarenessContext(),
      DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
    )
  };
  if !in_force.as_bool() {
    tracing::warn!(
      "dpi awareness set before startup is not per-monitor-v2, geometry may be scaled"
    );
  }
}
