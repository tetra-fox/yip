//! unix-socket transport for the daemon
//!
//! the socket lives at `$XDG_RUNTIME_DIR/<name>.sock`, a directory the XDG
//! spec makes private to the user (0700), so no other user can reach or
//! squat the socket. the wayland connection needs the variable too, so the
//! daemon can't run without it. an flock on the sibling `<name>.lock`
//! allows one daemon per user

use std::fs::{File, TryLockError};
use std::io;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};

use yip_capture::NAME;

pub(crate) type Stream = UnixStream;

/// bound daemon socket
pub(crate) struct Listener(UnixListener);

/// how long a connected client gets to send its request
///
/// a client sends it right after connecting. one that never does would
/// otherwise hold its thread for the daemon's lifetime
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

impl Listener {
  /// returns an infinite iterator of accepted connections
  ///
  /// a read on each fails after [`REQUEST_TIMEOUT`] without data
  pub(crate) fn incoming(&self) -> impl Iterator<Item = io::Result<Stream>> + '_ {
    self.0.incoming().map(|stream| {
      let stream = stream?;
      stream.set_read_timeout(Some(REQUEST_TIMEOUT))?;
      Ok(stream)
    })
  }
}

/// the lock that makes this process the only daemon, and its socket path
///
/// kept apart from the [`Listener`] so the daemon can give up the endpoint
/// while the accept thread still owns the listener. the kernel releases the
/// lock when the process exits, however it exits
pub(crate) struct Claim {
  socket: PathBuf,
  _lock: File,
}

impl Claim {
  /// unlinks the socket and drops the lock, so a new daemon can bind
  ///
  /// the lock is still held while unlinking, so the socket at the path is
  /// this daemon's
  pub(crate) fn release(self) {
    if let Err(e) = std::fs::remove_file(&self.socket) {
      tracing::warn!(error = %e, path = %self.socket.display(), "daemon socket not removed");
    }
  }
}

fn runtime_dir() -> io::Result<PathBuf> {
  dirs::runtime_dir().ok_or_else(|| {
    io::Error::new(
      io::ErrorKind::NotFound,
      "XDG_RUNTIME_DIR is unset or relative",
    )
  })
}

fn socket_path(dir: &Path) -> PathBuf {
  dir.join(format!("{NAME}.sock"))
}

fn lock_path(dir: &Path) -> PathBuf {
  dir.join(format!("{NAME}.lock"))
}

/// the socket path as `yip daemon status` and log lines show it
pub(crate) fn endpoint_display() -> String {
  runtime_dir().map_or_else(
    |_| format!("$XDG_RUNTIME_DIR/{NAME}.sock"),
    |dir| socket_path(&dir).display().to_string(),
  )
}

/// opens a client connection to the daemon
///
/// returns the raw io error so `daemon::client::try_dispatch` can decide
/// whether to fall back to in-process
pub(crate) fn connect() -> io::Result<Stream> {
  UnixStream::connect(socket_path(&runtime_dir()?))
}

/// binds the daemon listener, failing when another daemon holds the lock
pub(crate) fn listen() -> Result<(Claim, Listener)> {
  bind(&runtime_dir().context("finding the daemon socket directory")?)
}

pub(crate) fn bind(dir: &Path) -> Result<(Claim, Listener)> {
  let lock_path = lock_path(dir);
  let lock = File::options()
    .create(true)
    .write(true)
    .truncate(false)
    .open(&lock_path)
    .with_context(|| format!("opening {}", lock_path.display()))?;
  match lock.try_lock() {
    Ok(()) => {}
    Err(TryLockError::WouldBlock) => bail!("a daemon is already running"),
    Err(TryLockError::Error(e)) => {
      return Err(e).with_context(|| format!("locking {}", lock_path.display()));
    }
  }
  // with the lock held, a socket at the path is left over from a daemon
  // that died before its cleanup
  let path = socket_path(dir);
  match std::fs::remove_file(&path) {
    Ok(()) => tracing::debug!(path = %path.display(), "removed a stale daemon socket"),
    Err(e) if e.kind() != io::ErrorKind::NotFound => {
      return Err(e).with_context(|| format!("removing stale {}", path.display()));
    }
    Err(_) => {}
  }
  let socket = UnixListener::bind(&path).with_context(|| format!("binding {}", path.display()))?;
  Ok((
    Claim {
      socket: path,
      _lock: lock,
    },
    Listener(socket),
  ))
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn second_daemon_is_refused_and_stale_socket_replaced() {
    let _forks = crate::fork_guard();
    let dir = std::env::temp_dir().join(format!("yip-transport-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let first = bind(&dir).unwrap();
    let second = bind(&dir).map(drop);
    // a killed daemon leaves its socket file behind and its lock released
    drop(first);
    let stale_left = socket_path(&dir).exists();
    let after_stale = bind(&dir).map(drop);
    std::fs::remove_dir_all(&dir).unwrap();
    let err = second.unwrap_err().to_string();
    assert!(err.contains("already running"), "got: {err}");
    assert!(stale_left);
    after_stale.unwrap();
  }
}
