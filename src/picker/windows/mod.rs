//! windows picker backend. one opaque, borderless, topmost overlay HWND per
//! monitor, each hosting a wgpu surface that shows the frozen capture. win32
//! messages translate into the backend-neutral [`PickerInput`]; the shared
//! `app`/`render` code does the rest. on a selection we drop the overlays
//! and hand the stitch assets back for the pipeline to finish.
//!
//! per-monitor-v2 dpi awareness is established by the capture backend
//! (`capture::windows`) earlier in the process, so CreateWindowExW here
//! places windows in the same physical-pixel virtual-desktop space the
//! captures were enumerated in

use std::cell::RefCell;
use std::num::NonZeroIsize;

use anyhow::{Context, Result};
use raw_window_handle::{
    RawDisplayHandle, RawWindowHandle, Win32WindowHandle, WindowsDisplayHandle,
};
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::{BLACK_BRUSH, GetStockObject, HBRUSH, ValidateRect};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, ReleaseCapture, SetCapture, SetFocus, VIRTUAL_KEY, VK_CONTROL, VK_DOWN, VK_ESCAPE,
    VK_LEFT, VK_MENU, VK_RIGHT, VK_SHIFT, VK_SPACE, VK_TAB, VK_UP,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GWLP_USERDATA, GetCursorPos,
    GetWindowLongPtrW, IDC_CROSS, LoadCursorW, MSG, MWMO_INPUTAVAILABLE,
    MsgWaitForMultipleObjectsEx, PM_REMOVE, PeekMessageW, QS_ALLINPUT, RegisterClassW, SW_SHOW,
    SetCursorPos, SetForegroundWindow, SetWindowLongPtrW, ShowWindow, TranslateMessage, WM_KEYDOWN,
    WM_KEYUP, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_PAINT, WM_SYSKEYDOWN,
    WM_SYSKEYUP, WNDCLASSW, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};
use windows::core::w;

use crate::capture::{OutputCapture, ToplevelInfo};
use crate::gpu::Prewarmed;
use crate::picker::Picked;
use crate::picker::app::{
    PickerOutcome, handle_picker_input, mark_window_dirty, tick_tween, update_uniforms_and_redraw,
};
use crate::picker::geom::Modifiers;
use crate::picker::input::{PickerButton, PickerInput, PickerKey};
use crate::picker::render::{
    BackendSurface, OsCursorWarp, PickerBase, PickerMode, PickerState, create_picker_state,
    reconfigure_surface, render_window,
};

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
            // SAFETY: no preconditions; a bad coord just clamps to the desktop
            let _ = unsafe { SetCursorPos(x, y) };
        }
    }
}

/// win32 wake bit for MsgWaitForMultipleObjectsEx: block forever until a
/// message arrives (used when no animation is in flight)
const INFINITE: u32 = u32::MAX;
/// wheel notch magnitude; WM_MOUSEWHEEL deltas are multiples of this
const WHEEL_DELTA: i32 = 120;

/// raw win32 event, pushed from the wndproc and drained on the main thread.
/// pointer moves carry the source window so the drain can add that monitor's
/// origin to reach VD coords
enum RawEvent {
    Moved { window: usize, x: i32, y: i32 },
    Button { pressed: bool },
    Scroll { steps: i32 },
    Key(PickerKey),
    Modifiers(Modifiers),
    Redraw(usize),
}

thread_local! {
    /// wndproc runs synchronously inside DispatchMessageW on this thread, so
    /// a thread-local queue bridges it to the drain loop without unsafe
    /// aliasing of the picker state
    static EVENTS: RefCell<Vec<RawEvent>> = const { RefCell::new(Vec::new()) };
}

fn push_event(e: RawEvent) {
    EVENTS.with_borrow_mut(|q| q.push(e));
}

pub(crate) fn run(
    captures: Vec<OutputCapture>,
    warmed: &Prewarmed,
    tooltip_space: crate::cli::CoordinateSpace,
    initial_mode: PickerMode,
    _capturer_toplevels: Vec<ToplevelInfo>,
    freeze: bool,
) -> Result<Option<Picked>> {
    let hmodule = unsafe { GetModuleHandleW(None) }.context("GetModuleHandleW")?;
    let hinstance = HINSTANCE(hmodule.0);
    register_class(hinstance)?;

    let mut hwnds: Vec<HWND> = Vec::with_capacity(captures.len());
    let mut surfaces: Vec<BackendSurface> = Vec::with_capacity(captures.len());
    for (i, cap) in captures.iter().enumerate() {
        let (ox, oy) = cap.logical_origin;
        let (w, h) = cap.physical_size;
        let hwnd = create_overlay(hinstance, ox, oy, w, h)?;
        // stash the window index so the wndproc can tag pointer events for
        // the VD-coordinate translation in `drain_events`
        unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, i as isize) };
        hwnds.push(hwnd);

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

    // screenshots freeze the captured desktop; the live/recording base isn't
    // ported yet, but keep the branch honest
    let base = if freeze {
        PickerBase::Frozen
    } else {
        PickerBase::Live { magnifier: false }
    };
    // enumerate toplevels for window mode; each rect carries its bounds so the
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
    update_uniforms_and_redraw(&mut picker);

    // reveal each overlay and immediately present its first frame. the overlays
    // were created hidden so the slow setup above (upload, pipeline) doesn't
    // show. a swapchain configured while hidden stays occluded, so reconfigure
    // on the now-visible window, then render before moving on: the window's
    // first composited frame is the fade=0 scene rather than a black buffer
    for (idx, &hwnd) in hwnds.iter().enumerate() {
        let _ = unsafe { ShowWindow(hwnd, SW_SHOW) };
        reconfigure_surface(&mut picker, idx);
        render_window(&mut picker, idx)?;
    }
    picker.dirty.clear();

    // pull keyboard focus to an overlay so key events (esc/arrows/space/tab)
    // arrive regardless of which monitor the pointer is over
    if let Some(&first) = hwnds.first() {
        unsafe {
            let _ = SetForegroundWindow(first);
            let _ = SetFocus(Some(first));
        }
    }

    let outcome = event_loop(&mut picker)?;

    match outcome {
        PickerOutcome::Selected {
            corner_a,
            corner_b,
            handles,
        } => {
            // drop the wgpu surfaces (and thus the HWND references) before
            // destroying the windows, so the overlay is gone before the
            // slower stitch runs in the pipeline
            let stitch = picker.into_stitch_assets();
            dismiss(&hwnds);
            Ok(Some(Picked {
                stitch,
                corner_a,
                corner_b,
                handles,
            }))
        }
        PickerOutcome::Cancelled => {
            drop(picker);
            dismiss(&hwnds);
            Ok(None)
        }
        PickerOutcome::Error(e) => {
            drop(picker);
            dismiss(&hwnds);
            Err(e)
        }
        PickerOutcome::Continue => unreachable!("event_loop returns only on a non-Continue outcome"),
    }
}

/// message pump. blocks on MsgWaitForMultipleObjectsEx until input arrives,
/// or wakes every ~16ms while a rect-slide tween is in flight so the
/// animation advances
fn event_loop(picker: &mut PickerState) -> Result<PickerOutcome> {
    loop {
        let timeout = if picker.animating() { 16 } else { INFINITE };
        unsafe {
            MsgWaitForMultipleObjectsEx(None, timeout, QS_ALLINPUT, MWMO_INPUTAVAILABLE);
        }

        let mut msg = MSG::default();
        while unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) }.as_bool() {
            unsafe {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }

        if let Some(outcome) = drain_events(picker)? {
            return Ok(outcome);
        }
        if picker.animating() {
            tick_tween(picker);
        }
        pump_dirty(picker)?;
    }
}

/// translate the queued raw events into [`PickerInput`] and route them
/// through the shared handler, returning the first non-`Continue` outcome
fn drain_events(picker: &mut PickerState) -> Result<Option<PickerOutcome>> {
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
                PickerInput::PointerMoved {
                    position: (ox as f64 + x as f64, oy as f64 + y as f64),
                }
            }
            RawEvent::Button { pressed } => PickerInput::PointerButton {
                button: PickerButton::Left,
                pressed,
            },
            RawEvent::Scroll { steps } => PickerInput::PointerScroll { delta_steps: steps },
            RawEvent::Key(key) => PickerInput::KeyPressed { key },
            RawEvent::Modifiers(mods) => PickerInput::Modifiers { mods },
            RawEvent::Redraw(idx) => {
                mark_window_dirty(picker, idx);
                continue;
            }
        };
        match handle_picker_input(picker, input) {
            PickerOutcome::Continue => {}
            other => return Ok(Some(other)),
        }
    }
    Ok(None)
}

fn pump_dirty(picker: &mut PickerState) -> Result<()> {
    let dirty = std::mem::take(&mut picker.dirty);
    for idx in dirty {
        render_window(picker, idx)?;
    }
    Ok(())
}

fn dismiss(hwnds: &[HWND]) {
    for &hwnd in hwnds {
        // best-effort teardown; the picker session is ending
        let _ = unsafe { DestroyWindow(hwnd) };
    }
}

fn register_class(hinstance: HINSTANCE) -> Result<()> {
    let cursor = unsafe { LoadCursorW(None, IDC_CROSS) }.context("load crosshair cursor")?;
    let wc = WNDCLASSW {
        lpfnWndProc: Some(wndproc),
        hInstance: hinstance,
        lpszClassName: w!("yip_picker_overlay"),
        hCursor: cursor,
        // opaque black background avoids a one-frame flash before the first
        // wgpu present
        hbrBackground: HBRUSH(unsafe { GetStockObject(BLACK_BRUSH) }.0),
        ..Default::default()
    };
    // 0 also comes back for ERROR_CLASS_ALREADY_EXISTS (a repeat in-process
    // invocation); CreateWindowExW surfaces a real failure, so don't bail here
    let _ = unsafe { RegisterClassW(&wc) };
    Ok(())
}

fn create_overlay(hinstance: HINSTANCE, x: i32, y: i32, w: u32, h: u32) -> Result<HWND> {
    unsafe {
        CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
            w!("yip_picker_overlay"),
            w!("yip"),
            // created hidden; the caller shows it after its surface is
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

unsafe extern "system" fn wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_MOUSEMOVE => {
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
            // window (onto another monitor)
            unsafe { SetCapture(hwnd) };
            push_event(RawEvent::Modifiers(current_modifiers()));
            push_event(RawEvent::Button { pressed: true });
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let _ = unsafe { ReleaseCapture() };
            push_event(RawEvent::Button { pressed: false });
            LRESULT(0)
        }
        WM_MOUSEWHEEL => {
            // wheel delta is the signed high word of wParam. positive = wheel
            // forward = zoom in, matching PickerScroll's convention, so no sign
            // flip (unlike wayland)
            let steps = hiword_signed(wparam.0 as isize) / WHEEL_DELTA;
            push_event(RawEvent::Scroll { steps });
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
                unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
            }
        }
        WM_KEYUP | WM_SYSKEYUP => {
            if is_modifier_vk(wparam.0 as u16) {
                push_event(RawEvent::Modifiers(current_modifiers()));
                LRESULT(0)
            } else {
                unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
            }
        }
        WM_PAINT => {
            let window = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as usize;
            // we paint via wgpu, so just clear the invalid region and ask the
            // loop to re-render this window
            let _ = unsafe { ValidateRect(Some(hwnd), None) };
            push_event(RawEvent::Redraw(window));
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

/// signed low word of a 32-bit-packed lparam value (GET_X_LPARAM)
fn loword_signed(v: isize) -> i32 {
    (v & 0xffff) as u16 as i16 as i32
}

/// signed high word (GET_Y_LPARAM / GET_WHEEL_DELTA_WPARAM)
fn hiword_signed(v: isize) -> i32 {
    ((v >> 16) & 0xffff) as u16 as i16 as i32
}

fn is_modifier_vk(vk: u16) -> bool {
    vk == VK_SHIFT.0 || vk == VK_CONTROL.0 || vk == VK_MENU.0
}

fn map_vk(vk: u16) -> Option<PickerKey> {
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

/// true if the virtual key's high-order bit is set (currently pressed)
fn key_down(vk: VIRTUAL_KEY) -> bool {
    (unsafe { GetKeyState(vk.0 as i32) } as u16 & 0x8000) != 0
}
