//! process dpi awareness. per-monitor-v2 makes the monitor apis report
//! physical pixels and lets each monitor's dpi be queried, which is what
//! the capture geometry and the future picker need

use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};

/// opt the process into per-monitor-v2 dpi awareness. idempotent in effect:
/// a second call, or awareness already set by a manifest, fails with
/// ERROR_ACCESS_DENIED, which we ignore since the awareness we wanted is
/// already in force
pub fn ensure_per_monitor_v2() {
    // SAFETY: no preconditions; the call only sets a process-wide flag.
    // the error is deliberately dropped (see the doc comment above)
    let _ = unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
}
