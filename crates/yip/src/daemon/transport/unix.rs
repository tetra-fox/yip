//! unix-socket transport for the daemon. the socket lives in
//! `$XDG_RUNTIME_DIR/<name>.sock` (or `/tmp/<name>-<uid>.sock` as
//! fallback), user-only permissions (0600)

use std::io;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;

use anyhow::{Context, Result};

use yip_capture::NAME;

pub(crate) type Stream = UnixStream;
pub(crate) type Listener = UnixListener;

/// concrete socket path used by both ends of the IPC
fn endpoint_path() -> PathBuf {
  if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR") {
    return PathBuf::from(dir).join(format!("{NAME}.sock"));
  }
  // SAFETY: getuid takes no arguments and always succeeds
  let uid = unsafe { libc::getuid() };
  PathBuf::from(format!("/tmp/{NAME}-{uid}.sock"))
}

/// human-readable endpoint identifier for log lines
pub(crate) fn endpoint_display() -> String {
  endpoint_path().display().to_string()
}

/// open a client connection to the daemon. returns the raw io error so
/// `daemon::client::try_dispatch` can decide whether to fall back to
/// in-process
pub(crate) fn connect() -> io::Result<Stream> {
  UnixStream::connect(endpoint_path())
}

/// bind the daemon listener, unlinking any stale socket and locking to
/// user-only perms. two concurrent daemons aren't guarded against: last
/// writer wins, orphaning the earlier socket while its process runs on
pub(crate) fn listen() -> Result<Listener> {
  let path = endpoint_path();
  let _ = std::fs::remove_file(&path);
  let listener = UnixListener::bind(&path).with_context(|| format!("bind {}", path.display()))?;
  std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
  Ok(listener)
}

/// best-effort post-exit cleanup. errors are ignored: the next daemon
/// start unlinks a stale socket anyway
pub(crate) fn cleanup() {
  let _ = std::fs::remove_file(endpoint_path());
}
