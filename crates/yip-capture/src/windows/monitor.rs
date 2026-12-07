//! monitor enumeration
//!
//! `EnumDisplayMonitors` -> one `OutputInfo` per `HMONITOR`, with the rect from
//! `GetMonitorInfoW`, the native pixel size from the display's `DEVMODE`, and
//! per-monitor dpi for the log line.
//!
//! coordinate model, pending verification on real mixed-dpi hardware: under
//! per-monitor-v2 awareness the monitor rect is expected to be in physical
//! pixels, so `logical_*` (the rect) and `physical_*` (the native mode)
//! coincide and each monitor's scale reads ~1.0. if a rect ever comes back
//! dip-scaled, scale reads dpi/96 instead. the `scale` column of
//! `yip displays` is the diagnostic

use windows::Win32::Foundation::{LPARAM, RECT};
use windows::Win32::Graphics::Gdi::{
  DEVMODEW, ENUM_CURRENT_SETTINGS, EnumDisplayMonitors, EnumDisplaySettingsW, GetMonitorInfoW, HDC,
  HMONITOR, MONITORINFO, MONITORINFOEXW,
};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::core::{BOOL, PCWSTR};

use crate::OutputInfo;

/// per-monitor facts gathered in the enum callback
///
/// projected to the neutral `OutputInfo` afterwards
struct RawMonitor {
  /// HMONITOR pointer as an address, stable per session and opaque
  id: u64,
  name: String,
  /// monitor rect in virtual-desktop coords (physical px under pmv2)
  rect: RECT,
  /// native mode resolution from `DEVMODE`, the pixel size DDA captures at
  physical: (u32, u32),
  /// effective dpi (96 == 100%), for the coordinate-space audit log line
  dpi: u32,
}

pub(super) fn enumerate() -> Vec<OutputInfo> {
  let mut raw: Vec<RawMonitor> = Vec::new();
  // SAFETY: EnumDisplayMonitors invokes the callback synchronously, once
  // per monitor, on this thread before returning. the LPARAM carries a
  // pointer to `raw`, which outlives the call. the callback only pushes
  let ok = unsafe {
    EnumDisplayMonitors(
      None,
      None,
      Some(monitor_enum_proc),
      LPARAM(std::ptr::from_mut(&mut raw) as isize),
    )
  };
  if !ok.as_bool() {
    tracing::warn!("EnumDisplayMonitors returned false");
  }

  // stable, human-sensible order: left to right, then top to bottom
  raw.sort_by_key(|m| (m.rect.left, m.rect.top));

  raw
    .into_iter()
    .map(|m| {
      let (lw, lh) = (m.rect.right - m.rect.left, m.rect.bottom - m.rect.top);
      tracing::debug!(
          name = %m.name,
          rect = ?(m.rect.left, m.rect.top, lw, lh),
          native = ?m.physical,
          dpi = m.dpi,
          "monitor",
      );
      OutputInfo {
        id: m.id,
        name: Some(m.name),
        logical_x: m.rect.left,
        logical_y: m.rect.top,
        logical_width: lw,
        logical_height: lh,
        physical_width: m.physical.0,
        physical_height: m.physical.1,
      }
    })
    .collect()
}

unsafe extern "system" fn monitor_enum_proc(
  hmon: HMONITOR,
  _hdc: HDC,
  _clip: *mut RECT,
  lparam: LPARAM,
) -> BOOL {
  // SAFETY: lparam is the `&mut Vec<RawMonitor>` pointer set in enumerate,
  // valid for the duration of the EnumDisplayMonitors call
  let monitors = unsafe { &mut *(lparam.0 as *mut Vec<RawMonitor>) };

  let mut mi = MONITORINFOEXW::default();
  mi.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
  // SAFETY: hmon is the live handle the enum passed in. the pointer covers
  // the whole MONITORINFOEXW and cbSize says so, so GetMonitorInfoW may fill
  // the trailing szDevice even though the api types the out-param as the
  // base MONITORINFO
  let got = unsafe { GetMonitorInfoW(hmon, std::ptr::from_mut(&mut mi).cast::<MONITORINFO>()) };
  if !got.as_bool() {
    // skip this monitor, keep enumerating the rest
    tracing::debug!(hmonitor = ?hmon, "GetMonitorInfoW failed, skipping the monitor");
    return BOOL(1);
  }

  let name = wide_to_string(&mi.szDevice);
  let rect = mi.monitorInfo.rcMonitor;
  let physical = native_mode(&mi.szDevice).unwrap_or_else(|| {
    tracing::debug!(name = %name, "display mode unavailable, using the monitor rect size");
    (
      (rect.right - rect.left).max(0) as u32,
      (rect.bottom - rect.top).max(0) as u32,
    )
  });

  monitors.push(RawMonitor {
    id: hmon.0 as usize as u64,
    name,
    rect,
    physical,
    dpi: effective_dpi(hmon),
  });
  BOOL(1)
}

/// reads the display's native pixel size from its current mode
///
/// authoritative for physical size regardless of dpi awareness. `None` if the
/// query fails (caller falls back to the rect size)
fn native_mode(device: &[u16; 32]) -> Option<(u32, u32)> {
  let mut dm = DEVMODEW {
    dmSize: size_of::<DEVMODEW>() as u16,
    ..Default::default()
  };
  // SAFETY: `device` is the null-terminated wide device name from
  // MONITORINFOEXW. `dm` is a valid DEVMODEW with dmSize set
  let ok = unsafe { EnumDisplaySettingsW(PCWSTR(device.as_ptr()), ENUM_CURRENT_SETTINGS, &mut dm) };
  ok.as_bool().then_some((dm.dmPelsWidth, dm.dmPelsHeight))
}

/// returns the monitor's effective dpi, or the 96-dpi baseline on failure
fn effective_dpi(hmon: HMONITOR) -> u32 {
  let mut dpi_x = 0u32;
  let mut dpi_y = 0u32;
  // SAFETY: hmon is the valid monitor handle from the enum callback. the
  // out-params are stack u32s
  let r = unsafe { GetDpiForMonitor(hmon, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y) };
  if r.is_ok() && dpi_x != 0 {
    dpi_x
  } else {
    tracing::debug!(hmonitor = ?hmon, "GetDpiForMonitor failed, assuming 96 dpi");
    96
  }
}

/// decodes a null-terminated fixed wide buffer (szDevice) to a String
fn wide_to_string(buf: &[u16]) -> String {
  let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
  String::from_utf16_lossy(&buf[..len])
}
