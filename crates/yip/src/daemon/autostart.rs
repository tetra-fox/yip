//! per-user logon autostart for the windows daemon
//!
//! a value under `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`
//! launches the daemon at logon, with no admin and no service. the launched
//! instance passes `--hidden` so it doesn't leave a console window open

use anyhow::{Context, Result};
use std::os::windows::process::CommandExt;
use windows::Win32::Foundation::ERROR_FILE_NOT_FOUND;
use windows::Win32::System::Console::GetConsoleWindow;
use windows::Win32::System::Registry::{
  HKEY_CURRENT_USER, REG_SZ, RegDeleteKeyValueW, RegSetKeyValueW,
};
use windows::Win32::System::Threading::CREATE_NO_WINDOW;
use windows::Win32::UI::WindowsAndMessaging::{SW_HIDE, ShowWindow};
use windows::core::{HSTRING, PCWSTR, w};
use yip_capture::NAME;

/// the Run key the value lives under. explorer runs each value here at logon
const RUN_KEY: PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");

/// registers the daemon to start at logon and starts it now
///
/// the immediate start is skipped when a daemon is already running
pub(crate) fn install() -> Result<()> {
  let exe = std::env::current_exe().with_context(|| format!("locating the {NAME} executable"))?;
  let command = format!("\"{}\" daemon serve --hidden", exe.display());
  // a plain buffer rather than an HSTRING, since REG_SZ data is sized in
  // bytes and must count its null terminator
  let wide: Vec<u16> = command.encode_utf16().chain(std::iter::once(0)).collect();

  // SAFETY: RUN_KEY is a valid null-terminated wide string. wide is a REG_SZ
  // payload of cbdata bytes including its null terminator
  unsafe {
    RegSetKeyValueW(
      HKEY_CURRENT_USER,
      RUN_KEY,
      &value_name(),
      REG_SZ.0,
      Some(wide.as_ptr().cast()),
      (wide.len() * 2) as u32,
    )
  }
  .ok()
  .context("writing the autostart registry value")?;
  tracing::debug!(%command, "autostart registry value written");

  let started = super::transport::connect().is_err();
  if started {
    spawn_daemon()?;
  }

  eprintln!(
    "{NAME}: autostart enabled, daemon {}",
    if started {
      "started"
    } else {
      "already running"
    }
  );
  Ok(())
}

/// spawns the daemon server as a hidden background process
///
/// no console window. shared by `yip daemon start` and `install`. the logon
/// path can't pass CREATE_NO_WINDOW (the Run key just runs a command line), so
/// it relies on `--hidden` instead
pub(super) fn spawn_daemon() -> Result<()> {
  let exe = std::env::current_exe().with_context(|| format!("locating the {NAME} executable"))?;
  let child = std::process::Command::new(&exe)
    .arg("daemon")
    .arg("serve")
    .creation_flags(CREATE_NO_WINDOW.0)
    .spawn()
    .context("starting the daemon")?;
  tracing::debug!(pid = child.id(), "daemon process spawned");
  Ok(())
}

/// removes the logon autostart value
///
/// a daemon already running keeps running and doesn't come back at the next
/// logon
pub(crate) fn uninstall() -> Result<()> {
  // SAFETY: RUN_KEY is a valid null-terminated wide string
  let status = unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, RUN_KEY, &value_name()) };
  // absent value: already uninstalled, treat as success
  if status != ERROR_FILE_NOT_FOUND {
    status
      .ok()
      .context("removing the autostart registry value")?;
  }
  eprintln!(
    "{NAME}: autostart disabled. a running daemon keeps running until `{NAME} daemon stop`"
  );
  Ok(())
}

/// hides this process's console window
///
/// the logon-launched daemon gets a console from explorer that it doesn't
/// want. `--hidden` calls this at startup. a no-op when there's no console
/// (e.g. the CREATE_NO_WINDOW start)
pub(crate) fn hide_console() {
  // SAFETY: returns a null handle when the process has no console
  let hwnd = unsafe { GetConsoleWindow() };
  if !hwnd.is_invalid() {
    // the return value is the window's previous visibility, not an error
    // SAFETY: hwnd is this process's own console window
    let _ = unsafe { ShowWindow(hwnd, SW_HIDE) };
  }
}

/// the Run value name, the crate name
fn value_name() -> HSTRING {
  HSTRING::from(NAME)
}
