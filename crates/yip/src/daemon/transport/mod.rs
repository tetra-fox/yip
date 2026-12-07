//! cross-platform ipc transport for the daemon
//!
//! unix: unix socket at `$XDG_RUNTIME_DIR/<name>.sock`. windows: named
//! pipe at `\\.\pipe\<name>.<user SID>`

#[cfg(unix)]
mod unix;

#[cfg(unix)]
pub(super) use unix::{Stream, cleanup, connect, endpoint_display, listen};

#[cfg(windows)]
mod windows;

#[cfg(windows)]
pub(super) use windows::{Stream, cleanup, connect, endpoint_display, listen};
