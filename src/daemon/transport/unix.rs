//! unix-socket transport for the daemon. the socket lives in
//! `$XDG_RUNTIME_DIR/<name>.sock` (or `/tmp/<name>-<uid>.sock` as
//! fallback), user-only permissions (0600)

use std::io;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;

use anyhow::{Context, Result};

use crate::NAME;

pub(crate) type Stream = UnixStream;
pub(crate) type Listener = UnixListener;

/// concrete socket path used by both ends of the IPC
fn endpoint_path() -> PathBuf {
    if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR") {
        return PathBuf::from(dir).join(format!("{NAME}.sock"));
    }
    let uid = unsafe { libc::getuid() };
    PathBuf::from(format!("/tmp/{NAME}-{uid}.sock"))
}

/// human-readable endpoint identifier, for log lines like
/// `awrf-daemon: listening on /run/user/1000/awrf.sock`
pub(crate) fn endpoint_display() -> String {
    endpoint_path().display().to_string()
}

/// open a client connection to the daemon. returns the raw
/// `io::ErrorKind::NotFound` / `ConnectionRefused` etc. so the caller
/// (`daemon::client::try_dispatch`) can decide whether to fall back to
/// the in-process path
pub(crate) fn connect() -> io::Result<Stream> {
    UnixStream::connect(endpoint_path())
}

/// bind the daemon listener. unlinks any stale socket file from a prior
/// run, locks down to user-only perms. does not protect against two
/// concurrent daemons starting -- last writer wins. the earlier daemon's
/// socket becomes orphaned but its process keeps running
pub(crate) fn listen() -> Result<Listener> {
    let path = endpoint_path();
    let _ = std::fs::remove_file(&path);
    let listener =
        UnixListener::bind(&path).with_context(|| format!("bind {}", path.display()))?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}

/// best-effort post-exit cleanup. errors are ignored -- the socket file
/// will be cleaned up on the next daemon start either way
pub(crate) fn cleanup() {
    let _ = std::fs::remove_file(endpoint_path());
}
