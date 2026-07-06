//! per-user logon autostart for the windows daemon. a value under
//! `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` launches the daemon
//! at logon; no admin, no service. the launched instance passes `--hidden`
//! so it doesn't leave a console window open

use anyhow::{Context, Result, bail};
use std::os::windows::process::CommandExt;
use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
use windows::Win32::System::Console::GetConsoleWindow;
use windows::Win32::System::Registry::{
    HKEY_CURRENT_USER, REG_SZ, RegDeleteKeyValueW, RegSetKeyValueW,
};
use windows::Win32::UI::WindowsAndMessaging::{SW_HIDE, ShowWindow};
use windows::core::{PCWSTR, w};

/// the Run key the value lives under. explorer runs each value here at logon
const RUN_KEY: PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");

/// spawn the daemon with no console window, for the immediate start on
/// install. the logon path can't pass this (the Run key just runs a command
/// line), so it relies on `--hidden` instead
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// register the daemon to start at logon and, unless one is already running,
/// start it now
pub fn install() -> Result<()> {
    let exe = std::env::current_exe().context("locate the yip executable")?;
    // the logon entry runs the server loop directly; explorer can't pass
    // CREATE_NO_WINDOW, so --hidden hides the console it gets
    let command = format!("\"{}\" daemon serve --hidden", exe.display());
    let wide: Vec<u16> = command.encode_utf16().chain(std::iter::once(0)).collect();
    let name = value_name();

    // SAFETY: RUN_KEY and name are valid null-terminated wide strings; wide
    // is a REG_SZ payload of cbdata bytes including its null terminator
    let status = unsafe {
        RegSetKeyValueW(
            HKEY_CURRENT_USER,
            RUN_KEY,
            PCWSTR(name.as_ptr()),
            REG_SZ.0,
            Some(wide.as_ptr().cast()),
            (wide.len() * 2) as u32,
        )
    };
    if status != ERROR_SUCCESS {
        bail!("write autostart registry value (error {})", status.0);
    }

    let started = super::transport::connect().is_err();
    if started {
        spawn_daemon()?;
    }

    println!(
        "autostart enabled: yip daemon will start at logon{}",
        if started {
            " (started now)"
        } else {
            " (already running)"
        }
    );
    Ok(())
}

/// spawn the daemon server as a hidden background process (no console
/// window). shared by `yip daemon start` and `install`
pub(super) fn spawn_daemon() -> Result<()> {
    let exe = std::env::current_exe().context("locate the yip executable")?;
    // SAFETY of the flag: CREATE_NO_WINDOW is a documented creation flag
    std::process::Command::new(&exe)
        .arg("daemon")
        .arg("serve")
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .context("start the daemon")?;
    Ok(())
}

/// remove the logon autostart value. a daemon already running is left alone;
/// it just won't come back at the next logon
pub fn uninstall() -> Result<()> {
    let name = value_name();
    // SAFETY: RUN_KEY and name are valid null-terminated wide strings
    let status = unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, RUN_KEY, PCWSTR(name.as_ptr())) };
    // absent value: already uninstalled, treat as success
    if status != ERROR_SUCCESS && status != ERROR_FILE_NOT_FOUND {
        bail!("remove autostart registry value (error {})", status.0);
    }
    println!(
        "autostart disabled. a running daemon keeps running; `{} daemon stop` \
         ends it, otherwise it just won't return at the next logon",
        crate::NAME
    );
    Ok(())
}

/// hide this process's console window. the logon-launched daemon gets a
/// console from explorer that it doesn't want; `--hidden` calls this at
/// startup. a no-op when there's no console (e.g. the CREATE_NO_WINDOW start)
pub(crate) fn hide_console() {
    // SAFETY: returns a null handle when the process has no console
    let hwnd = unsafe { GetConsoleWindow() };
    if !hwnd.is_invalid() {
        // SAFETY: hwnd is this process's own console window
        let _ = unsafe { ShowWindow(hwnd, SW_HIDE) };
    }
}

/// the Run value name (the crate name), as a null-terminated wide string
fn value_name() -> Vec<u16> {
    crate::NAME
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect()
}
