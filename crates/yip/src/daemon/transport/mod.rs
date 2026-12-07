//! cross-platform ipc transport for the daemon
//!
//! unix: unix socket at `$XDG_RUNTIME_DIR/<name>.sock`. windows: named
//! pipe at `\\.\pipe\<name>.<user SID>`

#[cfg(unix)]
mod unix;

#[cfg(all(unix, test))]
pub(super) use unix::bind;
#[cfg(unix)]
pub(super) use unix::{Claim, Stream, connect, endpoint_display, listen};

#[cfg(windows)]
mod windows;

#[cfg(windows)]
pub(super) use windows::{Claim, DaemonProcess, Stream, connect, endpoint_display, listen};
