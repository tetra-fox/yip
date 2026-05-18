//! Cross-platform IPC transport. Linux: unix socket at
//! `$XDG_RUNTIME_DIR/<name>.sock`. Future Windows: named pipe at
//! `\\.\pipe\<name>`.

#[cfg(unix)]
mod unix;

#[cfg(unix)]
pub(super) use unix::{Stream, cleanup, connect, endpoint_display, listen};
