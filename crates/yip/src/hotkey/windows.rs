//! windows global hotkeys via RegisterHotKey
//!
//! registering with a null hwnd posts WM_HOTKEY to the calling thread's
//! message queue, so the daemon runs this on a dedicated thread with a plain
//! GetMessage pump and no window

use anyhow::{Result, bail};
use windows::Win32::UI::Input::KeyboardAndMouse::{
  HOT_KEY_MODIFIERS, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, MOD_WIN, RegisterHotKey,
  UnregisterHotKey,
};
use windows::Win32::UI::WindowsAndMessaging::{GetMessageW, MSG, WM_HOTKEY};

use super::{ActionSink, Binding, Chord, HotkeyBackend, Key};

pub(crate) struct WindowsHotkeys;

impl HotkeyBackend for WindowsHotkeys {
  fn run(self: Box<Self>, bindings: Vec<Binding>, sink: ActionSink) -> Result<()> {
    // the hotkey id is the index into `actions`, and WM_HOTKEY's wParam
    // carries it back on press. register each chord independently: a chord
    // another app already owns fails with
    // ERROR_HOTKEY_ALREADY_REGISTERED, and one taken chord shouldn't cost
    // the rest. a failed id stays in `actions` (never fired) to keep
    // index == id
    let mut actions: Vec<Binding> = Vec::with_capacity(bindings.len());
    let mut registered = 0usize;
    for (i, b) in bindings.into_iter().enumerate() {
      let vk = vk_code(&b.chord.key);
      // SAFETY: null hwnd routes WM_HOTKEY to this thread's queue, and ids
      // are unique across the loop
      match unsafe { RegisterHotKey(None, i as i32, chord_modifiers(&b.chord), vk) } {
        Ok(()) => {
          tracing::info!(chord = b.label, "hotkey registered");
          registered += 1;
        }
        Err(e) => tracing::warn!(chord = b.label, error = %e, "hotkey unavailable"),
      }
      actions.push(b);
    }
    if registered == 0 {
      bail!("no hotkeys registered, every chord is already in use");
    }

    // block on this thread's queue. WM_HOTKEY wakes it with the id
    let mut msg = MSG::default();
    loop {
      // SAFETY: msg is a valid out-param
      let got = unsafe { GetMessageW(&mut msg, None, 0, 0) };
      // 0 = WM_QUIT, -1 = error. either way stop pumping
      if got.0 < 0 {
        tracing::warn!(error = %windows::core::Error::from_thread(), "hotkey message pump failed");
      }
      if got.0 <= 0 {
        break;
      }
      if msg.message == WM_HOTKEY
        && let Some(binding) = actions.get(msg.wParam.0)
      {
        tracing::debug!(chord = binding.label, "hotkey pressed");
        sink(&binding.action);
      }
    }

    for id in 0..actions.len() as i32 {
      // fails only for the ids whose registration failed above, which
      // have nothing to undo
      // SAFETY: no preconditions. an id that was never registered just fails
      let _ = unsafe { UnregisterHotKey(None, id) };
    }
    Ok(())
  }
}

/// packs a chord's modifiers into a RegisterHotKey mask
///
/// adds NOREPEAT so holding the chord fires once rather than per key-repeat
const fn chord_modifiers(c: &Chord) -> HOT_KEY_MODIFIERS {
  let mut bits = MOD_NOREPEAT.0;
  if c.ctrl {
    bits |= MOD_CONTROL.0;
  }
  if c.shift {
    bits |= MOD_SHIFT.0;
  }
  if c.alt {
    bits |= MOD_ALT.0;
  }
  if c.super_ {
    bits |= MOD_WIN.0;
  }
  HOT_KEY_MODIFIERS(bits)
}

/// returns the virtual-key code for a chord key
///
/// digit VKs are the ascii digit values (VK_3 == '3' == 0x33), so no
/// per-digit constant is needed
fn vk_code(key: &Key) -> u32 {
  match key {
    Key::Digit(d) => u32::from(b'0' + d),
  }
}
