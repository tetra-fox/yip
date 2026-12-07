//! windows picker backend
//!
//! one opaque, borderless, topmost overlay HWND per monitor, each hosting a
//! wgpu surface that shows the frozen capture. win32 messages translate into
//! the backend-neutral [`PickerInput`] for the shared `app`/`render` code. on
//! a selection the overlays drop and the stitch assets go back for the
//! pipeline to finish.
//!
//! per-monitor-v2 dpi awareness is established by the capture backend
//! (yip-capture's windows backend) earlier in the process, so CreateWindowExW
//! here places windows in the same physical-pixel virtual-desktop space the
//! captures were enumerated in

use std::cell::RefCell;
use std::num::NonZeroIsize;

use anyhow::{Context, Result};
use raw_window_handle::{
  RawDisplayHandle, RawWindowHandle, Win32WindowHandle, WindowsDisplayHandle,
};
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, WAIT_FAILED, WPARAM};
use windows::Win32::Graphics::Gdi::{BLACK_BRUSH, GetStockObject, HBRUSH, ValidateRect};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::INFINITE;
use windows::Win32::UI::Input::KeyboardAndMouse::{
  GetKeyState, ReleaseCapture, SetCapture, SetFocus, VIRTUAL_KEY, VK_CONTROL, VK_DOWN, VK_ESCAPE,
  VK_LEFT, VK_MENU, VK_RIGHT, VK_SHIFT, VK_SPACE, VK_TAB, VK_UP,
};
use windows::Win32::UI::WindowsAndMessaging::{
  CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GWLP_USERDATA, GetCursorPos,
  GetWindowLongPtrW, IDC_CROSS, LoadCursorW, MSG, MWMO_INPUTAVAILABLE, MsgWaitForMultipleObjectsEx,
  PM_REMOVE, PeekMessageW, QS_ALLINPUT, RegisterClassW, SW_SHOW, SetCursorPos, SetForegroundWindow,
  SetWindowLongPtrW, ShowWindow, TranslateMessage, WM_KEYDOWN, WM_KEYUP, WM_LBUTTONDOWN,
  WM_LBUTTONUP, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_PAINT, WM_SYSKEYDOWN, WM_SYSKEYUP, WNDCLASSW,
  WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};
use windows::core::w;

use crate::gpu::Prewarmed;
use crate::picker::Picked;
use crate::picker::app::{
  PickerOutcome, handle_picker_input, invalidate, mark_window_dirty, tick_tween,
};
use crate::picker::geom::Modifiers;
use crate::picker::input::{PickerButton, PickerInput, PickerKey, WheelSteps};
use crate::picker::render::{
  BackendSurface, PickerBase, create_picker_state, reconfigure_surface, refresh_uniforms,
  render_window,
};
use crate::picker::state::{OsCursorWarp, PickerMode, PickerState};
use yip_capture::{OutputCapture, ToplevelInfo};

/// warps the OS pointer to keep it under the picker's arrow-key nudges
struct WindowsCursorWarp;

impl OsCursorWarp for WindowsCursorWarp {
  fn warp_relative(&self, dx_logical: f64, dy_logical: f64) {
    // VD coords == physical desktop pixels on windows, so the logical
    // delta is already a physical-pixel delta. SetCursorPos is absolute
    // and, unlike a relative SendInput, bypasses pointer acceleration, so
    // the pointer lands exactly where the picker predicted cursor_vd
    let mut pt = POINT::default();
    // SAFETY: pt is a valid out-param
    if unsafe { GetCursorPos(&mut pt) }.is_ok() {
      let x = pt.x + dx_logical.round() as i32;
      let y = pt.y + dy_logical.round() as i32;
      // SAFETY: no preconditions. a bad coord just clamps to the desktop
      if let Err(e) = unsafe { SetCursorPos(x, y) } {
        // the pointer stays put and the next real motion resyncs cursor_vd
        tracing::debug!("SetCursorPos: {e}");
      }
    }
  }
}

/// raw win32 event, queued by the wndproc for the main thread
///
/// pointer moves carry the source window so the drain can add that monitor's
/// origin to reach VD coords
enum RawEvent {
  Moved {
    window: usize,
    x: i32,
    y: i32,
  },
  Button {
    pressed: bool,
  },
  /// raw WM_MOUSEWHEEL delta, 120 per notch
  Scroll {
    delta: i32,
  },
  Key(PickerKey),
  Modifiers(Modifiers),
  Redraw(usize),
}

thread_local! {
    /// raw events queued by the wndproc for the drain loop
    ///
    /// wndproc runs synchronously inside DispatchMessageW on this thread, so
    /// a thread-local queue bridges it to the drain loop without unsafe
    /// aliasing of the picker state
    static EVENTS: RefCell<Vec<RawEvent>> = const { RefCell::new(Vec::new()) };
}

fn push_event(e: RawEvent) {
  EVENTS.with_borrow_mut(|q| q.push(e));
}

/// the overlay windows, destroyed on drop
///
/// so every exit from `run`, errors included, takes the topmost windows off
/// the monitors
struct Overlays(Vec<HWND>);

impl Drop for Overlays {
  fn drop(&mut self) {
    for &hwnd in &self.0 {
      // SAFETY: each hwnd came from CreateWindowExW on this thread, which
      // DestroyWindow requires, and nothing else destroys it
      if let Err(e) = unsafe { DestroyWindow(hwnd) } {
        tracing::warn!("destroying a picker overlay: {e}");
      }
    }
  }
}

pub(crate) fn run(
  captures: Vec<OutputCapture>,
  warmed: &Prewarmed,
  tooltip_space: yip_capture::CoordinateSpace,
  initial_mode: PickerMode,
  _capturer_toplevels: Vec<ToplevelInfo>,
  freeze: bool,
) -> Result<Option<Picked>> {
  // SAFETY: None asks for this executable's own module handle
  let hmodule = unsafe { GetModuleHandleW(None) }.context("GetModuleHandleW")?;
  let hinstance = HINSTANCE(hmodule.0);
  register_class(hinstance)?;

  // declared before `picker` so the wgpu surfaces, which reference these
  // windows, drop first
  let mut overlays = Overlays(Vec::with_capacity(captures.len()));
  let mut surfaces: Vec<BackendSurface> = Vec::with_capacity(captures.len());
  for (i, cap) in captures.iter().enumerate() {
    let (ox, oy) = cap.logical_origin;
    let (w, h) = cap.physical_size;
    let hwnd = create_overlay(hinstance, ox, oy, w, h)?;
    tracing::debug!(output = ?cap.name, x = ox, y = oy, w, h, "picker overlay created");
    overlays.0.push(hwnd);
    // stash the window index so the wndproc can tag pointer events for
    // the VD-coordinate translation in `drain_events`
    // SAFETY: hwnd is a live window this thread created
    unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, i as isize) };

    let mut win = Win32WindowHandle::new(
      NonZeroIsize::new(hwnd.0 as isize).context("CreateWindowExW returned a null HWND")?,
    );
    win.hinstance = NonZeroIsize::new(hinstance.0 as isize);
    surfaces.push(BackendSurface {
      display_handle: RawDisplayHandle::Windows(WindowsDisplayHandle::new()),
      window_handle: RawWindowHandle::Win32(win),
      initial_size: (w, h),
      placement_index: i,
    });
  }

  // screenshots freeze the captured desktop. the live base for recording
  // isn't ported to windows yet
  let base = if freeze {
    PickerBase::Frozen
  } else {
    PickerBase::Live { magnifier: false }
  };
  // enumerate toplevels for window mode. each rect carries its bounds so the
  // picker can highlight the hovered window and crop it from the desktop
  let toplevels = match crate::picker::toplevels::detect() {
    Some(src) => src.list().unwrap_or_else(|e| {
      tracing::warn!("window enumeration failed: {e}");
      Vec::new()
    }),
    None => Vec::new(),
  };
  tracing::debug!(count = toplevels.len(), "enumerated toplevels");
  let mut picker = create_picker_state(
    captures,
    warmed,
    surfaces,
    toplevels,
    tooltip_space,
    initial_mode,
    base,
  )?;
  // arrow-key nudges warp the OS pointer to match, so moving the mouse
  // doesn't discard the nudged position
  picker.cursor_warp = Some(Box::new(WindowsCursorWarp));

  // start the fade and write the fade=0 frame into the surface buffers while
  // the overlays are still hidden, so the first thing each window presents is
  // the frozen desktop (== the live desktop), not an empty swapchain
  picker.fade_start = Some(std::time::Instant::now());
  invalidate(&mut picker);
  refresh_uniforms(&mut picker, |_| true);
  // the reveal below renders every window itself. a frame it can't present
  // goes back on the queue for the event loop
  picker.dirty.clear();

  // reveal each overlay and immediately present its first frame. the overlays
  // were created hidden so the slow setup above (upload, pipeline) doesn't
  // show. a swapchain configured while hidden stays occluded, so reconfigure
  // on the now-visible window, then render before moving on: the window's
  // first composited frame is the fade=0 scene rather than a black buffer
  for (idx, &hwnd) in overlays.0.iter().enumerate() {
    // the return is the previous visibility, not an error
    // SAFETY: hwnd is a live window this thread created
    let _ = unsafe { ShowWindow(hwnd, SW_SHOW) };
    reconfigure_surface(&mut picker, idx);
    render_window(&mut picker, idx)?;
  }

  // pull keyboard focus to an overlay so key events (esc/arrows/space/tab)
  // arrive regardless of which monitor the pointer is over
  if let Some(&first) = overlays.0.first() {
    // SAFETY: first is a live window this thread created
    if !unsafe { SetForegroundWindow(first) }.as_bool() {
      tracing::warn!(
        "couldn't take keyboard focus (another app holds the foreground lock), so esc, tab, \
         space and the arrow keys won't reach the picker"
      );
    }
    // a null return means either no previous focus or a failure, and a
    // failure here follows the foreground refusal already warned about
    // SAFETY: first is a live window this thread created
    let _ = unsafe { SetFocus(Some(first)) };
  }

  // the overlays drop when this returns, so they're gone before the
  // pipeline's slower stitch runs
  match event_loop(&mut picker)? {
    PickerOutcome::Selected { rect, handle } => Ok(Some(Picked {
      stitch: picker.into_stitch_assets(),
      rect,
      handle,
    })),
    PickerOutcome::Cancelled => Ok(None),
    PickerOutcome::Error(e) => Err(e),
    PickerOutcome::Continue => unreachable!("event_loop returns only on a non-Continue outcome"),
  }
}

/// pumps win32 messages until the picker reaches an outcome
///
/// blocks on MsgWaitForMultipleObjectsEx until input arrives, or wakes every
/// ~16ms while a rect-slide tween is in flight so the animation advances
fn event_loop(picker: &mut PickerState) -> Result<PickerOutcome> {
  let mut wheel = WheelSteps::default();
  loop {
    let timeout = if picker.animating() { 16 } else { INFINITE };
    // SAFETY: no handles are passed, the call only waits on this thread's
    // message queue
    let wait =
      unsafe { MsgWaitForMultipleObjectsEx(None, timeout, QS_ALLINPUT, MWMO_INPUTAVAILABLE) };
    if wait == WAIT_FAILED {
      return Err(windows::core::Error::from_thread()).context("MsgWaitForMultipleObjectsEx");
    }

    let mut msg = MSG::default();
    // SAFETY: msg is a valid out-param
    while unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) }.as_bool() {
      // SAFETY: msg was just filled by PeekMessageW. DispatchMessageW runs
      // wndproc synchronously on this thread, and wndproc only borrows
      // EVENTS for the length of one push, so no borrow is held across it
      unsafe {
        // the return says whether a char message was posted, not an error
        let _ = TranslateMessage(&msg);
        DispatchMessageW(&msg);
      }
    }

    if let Some(outcome) = drain_events(picker, &mut wheel) {
      return Ok(outcome);
    }
    if picker.animating() {
      tick_tween(picker);
    }
    pump_dirty(picker)?;
  }
}

/// routes the queued raw events through the shared handler
///
/// translates them into [`PickerInput`] first, and returns the first
/// non-`Continue` outcome
fn drain_events(picker: &mut PickerState, wheel: &mut WheelSteps) -> Option<PickerOutcome> {
  let events = EVENTS.with_borrow_mut(std::mem::take);
  for e in events {
    let input = match e {
      RawEvent::Moved { window, x, y } => {
        // window-local client coords -> VD coords: add the monitor's
        // logical origin. under SetCapture the coords can run past
        // this window's own bounds, which is correct: origin + local
        // is the absolute VD position across the contiguous desktop
        let placement = &picker.placements[picker.windows[window].placement_index];
        let (ox, oy) = placement.logical_origin;
        let position = (ox as f64 + x as f64, oy as f64 + y as f64);
        tracing::trace!(window, ?position, "picker pointer moved");
        PickerInput::PointerMoved { position }
      }
      RawEvent::Button { pressed } => PickerInput::PointerButton {
        button: PickerButton::Left,
        pressed,
      },
      RawEvent::Scroll { delta } => match wheel.push(delta) {
        0 => continue,
        steps => PickerInput::PointerScroll { delta_steps: steps },
      },
      RawEvent::Key(key) => PickerInput::KeyPressed { key },
      RawEvent::Modifiers(mods) => PickerInput::Modifiers { mods },
      RawEvent::Redraw(idx) => {
        mark_window_dirty(&mut picker.dirty, idx);
        continue;
      }
    };
    match handle_picker_input(picker, input) {
      PickerOutcome::Continue => {}
      other => return Some(other),
    }
  }
  None
}

/// renders the windows the last loop turn changed
///
/// the loop drains every queued message first, so a burst of input costs one
/// refresh of the uniforms
fn pump_dirty(picker: &mut PickerState) -> Result<()> {
  refresh_uniforms(picker, |_| true);
  let dirty = std::mem::take(&mut picker.dirty);
  for idx in dirty {
    render_window(picker, idx)?;
  }
  Ok(())
}

fn register_class(hinstance: HINSTANCE) -> Result<()> {
  // SAFETY: IDC_CROSS is a system cursor id, loaded with no module
  let cursor = unsafe { LoadCursorW(None, IDC_CROSS) }.context("load crosshair cursor")?;
  let wc = WNDCLASSW {
    lpfnWndProc: Some(wndproc),
    hInstance: hinstance,
    lpszClassName: w!("yip_picker_overlay"),
    hCursor: cursor,
    // opaque black background avoids a one-frame flash before the first
    // wgpu present
    // SAFETY: stock objects are system-owned and never freed
    hbrBackground: HBRUSH(unsafe { GetStockObject(BLACK_BRUSH) }.0),
    ..Default::default()
  };
  // 0 also comes back for ERROR_CLASS_ALREADY_EXISTS (a repeat in-process
  // invocation). CreateWindowExW surfaces a real failure, so don't bail here
  // SAFETY: wc and the static class name it points to outlive the call
  let _ = unsafe { RegisterClassW(&wc) };
  Ok(())
}

fn create_overlay(hinstance: HINSTANCE, x: i32, y: i32, w: u32, h: u32) -> Result<HWND> {
  // SAFETY: the class was registered above with this hinstance, and the
  // name strings are static
  unsafe {
    CreateWindowExW(
      WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
      w!("yip_picker_overlay"),
      w!("yip"),
      // created hidden. the caller shows it after its surface is
      // (re)configured, so the slow setup doesn't flash a black window
      WS_POPUP,
      x,
      y,
      w as i32,
      h as i32,
      None,
      None,
      Some(hinstance),
      None,
    )
  }
  .context("CreateWindowExW")
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
  match msg {
    WM_MOUSEMOVE => {
      // SAFETY: hwnd is the window this message is for, and `run` set its
      // userdata to the window index before showing it
      let window = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as usize;
      push_event(RawEvent::Moved {
        window,
        x: loword_signed(lparam.0),
        y: hiword_signed(lparam.0),
      });
      LRESULT(0)
    }
    WM_LBUTTONDOWN => {
      // capture so a drag keeps reporting after the pointer leaves this
      // window (onto another monitor). the return is the previous capture
      // window, not an error
      // SAFETY: hwnd is the window this message is for
      unsafe { SetCapture(hwnd) };
      push_event(RawEvent::Modifiers(current_modifiers()));
      push_event(RawEvent::Button { pressed: true });
      LRESULT(0)
    }
    WM_LBUTTONUP => {
      // SAFETY: no preconditions
      if let Err(e) = unsafe { ReleaseCapture() } {
        // nothing held capture, the end state is the same
        tracing::debug!("ReleaseCapture: {e}");
      }
      push_event(RawEvent::Button { pressed: false });
      LRESULT(0)
    }
    WM_MOUSEWHEEL => {
      // wheel delta is the signed high word of wParam. positive = wheel
      // forward = zoom in, matching PickerScroll's convention, so no sign
      // flip (unlike wayland)
      push_event(RawEvent::Scroll {
        delta: hiword_signed(wparam.0 as isize),
      });
      LRESULT(0)
    }
    // WM_SYSKEY* covers alt-held combinations: alt (VK_MENU) and any key
    // pressed while alt is down arrive here, not as WM_KEYDOWN. without
    // this the alt (from-center) modifier never reaches the picker
    WM_KEYDOWN | WM_SYSKEYDOWN => {
      let vk = wparam.0 as u16;
      if is_modifier_vk(vk) {
        push_event(RawEvent::Modifiers(current_modifiers()));
        LRESULT(0)
      } else if let Some(key) = map_vk(vk) {
        push_event(RawEvent::Key(key));
        LRESULT(0)
      } else {
        // unhandled key: let the system act on it (alt+f4 etc.), which
        // is why WM_SYSKEYDOWN must reach DefWindowProc
        // SAFETY: forwards this message's own arguments unchanged
        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
      }
    }
    WM_KEYUP | WM_SYSKEYUP => {
      if is_modifier_vk(wparam.0 as u16) {
        push_event(RawEvent::Modifiers(current_modifiers()));
        LRESULT(0)
      } else {
        // SAFETY: forwards this message's own arguments unchanged
        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
      }
    }
    WM_PAINT => {
      // SAFETY: as in WM_MOUSEMOVE
      let window = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as usize;
      // we paint via wgpu, so just clear the invalid region and ask the
      // loop to re-render this window. ValidateRect fails only for an
      // invalid hwnd, and this one is the message's own
      // SAFETY: hwnd is the window this message is for
      let _ = unsafe { ValidateRect(Some(hwnd), None) };
      push_event(RawEvent::Redraw(window));
      LRESULT(0)
    }
    // SAFETY: forwards this message's own arguments unchanged
    _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
  }
}

/// returns the signed low word of a 32-bit-packed lparam (GET_X_LPARAM)
const fn loword_signed(v: isize) -> i32 {
  (v & 0xffff) as u16 as i16 as i32
}

/// returns the signed high word (GET_Y_LPARAM / GET_WHEEL_DELTA_WPARAM)
const fn hiword_signed(v: isize) -> i32 {
  ((v >> 16) & 0xffff) as u16 as i16 as i32
}

const fn is_modifier_vk(vk: u16) -> bool {
  vk == VK_SHIFT.0 || vk == VK_CONTROL.0 || vk == VK_MENU.0
}

const fn map_vk(vk: u16) -> Option<PickerKey> {
  let key = match VIRTUAL_KEY(vk) {
    VK_ESCAPE => PickerKey::Escape,
    VK_SPACE => PickerKey::Space,
    VK_TAB => PickerKey::Tab,
    VK_UP => PickerKey::ArrowUp,
    VK_DOWN => PickerKey::ArrowDown,
    VK_LEFT => PickerKey::ArrowLeft,
    VK_RIGHT => PickerKey::ArrowRight,
    _ => return None,
  };
  Some(key)
}

fn current_modifiers() -> Modifiers {
  Modifiers {
    shift: key_down(VK_SHIFT),
    ctrl: key_down(VK_CONTROL),
    alt: key_down(VK_MENU),
  }
}

/// checks whether the virtual key is pressed (high-order bit set)
fn key_down(vk: VIRTUAL_KEY) -> bool {
  // SAFETY: no preconditions, any virtual-key code is accepted
  (unsafe { GetKeyState(vk.0 as i32) } as u16 & 0x8000) != 0
}
