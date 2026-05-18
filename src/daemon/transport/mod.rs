//! Cross-platform IPC transport for the tinysnap daemon. The rest of the
//! daemon (server + client + length-prefixed message codec) talks to the
//! [`Stream`] / [`Listener`] type aliases and the free helpers
//! ([`connect`], [`listen`], [`endpoint_display`], [`cleanup`]) here, never
//! to `os::unix::net::*` or `windows::Win32::System::Pipes::*` directly.
//!
//! Linux today uses unix sockets at `$XDG_RUNTIME_DIR/<name>.sock`; a
//! future Windows backend would use named pipes at `\\.\pipe\<name>` and
//! [`endpoint_display`] would return that path.
//!
//! See memory:feedback-cross-platform-parity for the design rule that
//! drives this layout.

#[cfg(unix)]
mod unix;

// `Listener` isn't re-exported because no caller names the type — they
// just call `listen()` and use the returned value through `incoming()`.
// Add it back to this list if/when a caller needs to name the type.
#[cfg(unix)]
pub(super) use unix::{Stream, cleanup, connect, endpoint_display, listen};
