//! win32 toplevel enumeration for the picker's window mode
//!
//! EnumWindows walks top-level windows in z-order (topmost first), filtered to
//! the same set the alt-tab switcher shows. each rect comes from the DWM
//! extended frame bounds, i.e. the visible frame with no drop shadow, so the
//! highlight matches what the user sees

use anyhow::{Context, Result};
use windows::Win32::Foundation::{HWND, LPARAM, RECT};
use windows::Win32::Graphics::Dwm::{
  DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute,
};
use windows::Win32::UI::WindowsAndMessaging::{
  EnumWindows, GW_OWNER, GWL_EXSTYLE, GetClassNameW, GetWindow, GetWindowLongW, GetWindowRect,
  GetWindowTextLengthW, GetWindowTextW, IsIconic, IsWindowVisible, WS_EX_APPWINDOW,
  WS_EX_TOOLWINDOW,
};
use windows::core::BOOL;

use super::{WindowRect, WindowSource};
use yip_capture::WindowHandle;

pub(super) fn detect() -> Box<dyn WindowSource> {
  Box::new(Win32Windows)
}

struct Win32Windows;

impl WindowSource for Win32Windows {
  fn list(self: Box<Self>) -> Result<Vec<WindowRect>> {
    let mut rects: Vec<WindowRect> = Vec::new();
    // SAFETY: EnumWindows invokes the callback synchronously for each
    // top-level window in z-order before returning. the LPARAM carries a
    // pointer to `rects`, which outlives the call. the callback only pushes,
    // and always returns TRUE, so an Err is a real failure, never an early stop
    unsafe {
      EnumWindows(
        Some(enum_proc),
        LPARAM(std::ptr::from_mut(&mut rects) as isize),
      )
    }
    .context("EnumWindows")?;
    Ok(rects)
  }
}

unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
  // SAFETY: lparam is the &mut Vec<WindowRect> set in `list`, valid for the
  // duration of the EnumWindows call
  let rects = unsafe { &mut *(lparam.0 as *mut Vec<WindowRect>) };
  if let Some(r) = window_rect(hwnd) {
    rects.push(r);
  }
  BOOL(1)
}

fn window_rect(hwnd: HWND) -> Option<WindowRect> {
  if !is_alt_tab_window(hwnd) {
    return None;
  }
  let b = frame_bounds(hwnd)?;
  let (w, h) = (b.right - b.left, b.bottom - b.top);
  if w <= 0 || h <= 0 {
    return None;
  }
  let rect = WindowRect {
    rect: yip_capture::Rect::from_xywh(b.left as f64, b.top as f64, w as f64, h as f64),
    app_id: window_class(hwnd),
    title: window_title(hwnd),
    handle: Some(WindowHandle::Win32 {
      hwnd: hwnd.0 as isize,
    }),
  };
  tracing::trace!(
    class = %rect.app_id,
    title = %rect.title,
    rect = ?rect.rect,
    "win32 window",
  );
  Some(rect)
}

/// checks whether the alt-tab switcher would list `hwnd`
///
/// the alt-tab window heuristic: visible, not minimized, not cloaked, has a
/// title, not a tool window, and either unowned or explicitly an app window
fn is_alt_tab_window(hwnd: HWND) -> bool {
  // SAFETY: hwnd is a live top-level window from EnumWindows
  if !unsafe { IsWindowVisible(hwnd) }.as_bool() || unsafe { IsIconic(hwnd) }.as_bool() {
    return false;
  }
  if is_cloaked(hwnd) {
    return false;
  }
  // SAFETY: hwnd is a live top-level window from EnumWindows
  let ex = unsafe { GetWindowLongW(hwnd, GWL_EXSTYLE) } as u32;
  if ex & WS_EX_TOOLWINDOW.0 != 0 {
    return false;
  }
  // SAFETY: hwnd is valid
  if unsafe { GetWindowTextLengthW(hwnd) } == 0 {
    return false;
  }
  // owned windows (dialogs, popups) aren't their own alt-tab entry unless
  // they opt in with WS_EX_APPWINDOW
  // SAFETY: hwnd is valid. an unowned window returns a null HWND, which
  // the bindings turn into Err, so Err reads as "no owner"
  let has_owner = unsafe { GetWindow(hwnd, GW_OWNER) }.is_ok_and(|o| !o.is_invalid());
  !has_owner || ex & WS_EX_APPWINDOW.0 != 0
}

fn is_cloaked(hwnd: HWND) -> bool {
  let mut cloaked = 0u32;
  // SAFETY: cloaked is a u32 out-param, cbAttribute matches its size
  let hr = unsafe {
    DwmGetWindowAttribute(
      hwnd,
      DWMWA_CLOAKED,
      std::ptr::from_mut(&mut cloaked).cast(),
      size_of::<u32>() as u32,
    )
  };
  hr.is_ok() && cloaked != 0
}

/// returns the visible frame bounds (no drop shadow), else the raw window rect
fn frame_bounds(hwnd: HWND) -> Option<RECT> {
  let mut rect = RECT::default();
  // SAFETY: rect is a valid RECT out-param, cbAttribute matches its size
  let dwm = unsafe {
    DwmGetWindowAttribute(
      hwnd,
      DWMWA_EXTENDED_FRAME_BOUNDS,
      std::ptr::from_mut(&mut rect).cast(),
      size_of::<RECT>() as u32,
    )
  };
  if dwm.is_ok() {
    return Some(rect);
  }
  tracing::trace!(hwnd = ?hwnd.0, "no dwm frame bounds, using the window rect");
  // SAFETY: rect is a valid out-param
  unsafe { GetWindowRect(hwnd, &mut rect) }
    .ok()
    .map(|()| rect)
}

fn window_title(hwnd: HWND) -> String {
  // SAFETY: hwnd is valid
  let len = unsafe { GetWindowTextLengthW(hwnd) };
  if len <= 0 {
    return String::new();
  }
  let mut buf = vec![0u16; len as usize + 1];
  // SAFETY: buf has room for len chars plus the null terminator
  let n = unsafe { GetWindowTextW(hwnd, &mut buf) };
  String::from_utf16_lossy(&buf[..n as usize])
}

fn window_class(hwnd: HWND) -> String {
  let mut buf = [0u16; 256];
  // SAFETY: buf is a valid fixed wide buffer
  let n = unsafe { GetClassNameW(hwnd, &mut buf) };
  String::from_utf16_lossy(&buf[..n.max(0) as usize])
}
