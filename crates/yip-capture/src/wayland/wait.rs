//! bounded waits on a wayland event queue
//!
//! every wait on the compositor goes through here, so a compositor that
//! never answers ends a request with an error instead of wedging the daemon

use std::os::fd::{AsRawFd, OwnedFd};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use wayland_client::backend::{Backend, ObjectData, ObjectId, WaylandError, protocol::Message};
use wayland_client::protocol::wl_display;
use wayland_client::{Connection, EventQueue};

/// how long a compositor or session service gets to answer one request
pub const COMPOSITOR_TIMEOUT: Duration = Duration::from_secs(5);

/// dispatches events until `done` holds or `deadline` passes
///
/// returns whether `done` held. the socket is drained once without blocking
/// even when the deadline has already passed, so a caller running behind its
/// deadlines still sees what the compositor sent
pub fn dispatch_until<D>(
  event_queue: &mut EventQueue<D>,
  state: &mut D,
  deadline: Instant,
  mut done: impl FnMut(&D) -> bool,
) -> Result<bool> {
  let mut final_pass = false;
  loop {
    event_queue.dispatch_pending(state)?;
    if done(state) {
      return Ok(true);
    }
    if final_pass {
      return Ok(false);
    }
    event_queue.flush()?;
    let remaining = deadline.saturating_duration_since(Instant::now());
    final_pass = remaining.is_zero();
    let Some(guard) = event_queue.prepare_read() else {
      // events already queued, dispatch them before deciding
      continue;
    };
    let timeout_ms = remaining.as_millis().min(i32::MAX as u128) as i32;
    let mut pfd = libc::pollfd {
      fd: guard.connection_fd().as_raw_fd(),
      events: libc::POLLIN,
      revents: 0,
    };
    // SAFETY: one valid pollfd, timeout in ms
    let n = unsafe { libc::poll(&raw mut pfd, 1, timeout_ms) };
    if n < 0 {
      let err = std::io::Error::last_os_error();
      // a signal cut the wait short, the loop polls again
      if err.kind() == std::io::ErrorKind::Interrupted {
        final_pass = false;
        continue;
      }
      return Err(err).context("polling the wayland socket");
    }
    if n > 0 {
      // WouldBlock means POLLIN left nothing to read. every other read
      // error is real
      if let Err(e) = guard.read()
        && !matches!(e, WaylandError::Io(ref io) if io.kind() == std::io::ErrorKind::WouldBlock)
      {
        return Err(anyhow!("wayland read: {e}"));
      }
    }
    // n == 0 is the timeout. the next pass dispatches whatever arrived
  }
}

/// dispatches until `done` holds, for at most [`COMPOSITOR_TIMEOUT`]
///
/// `what` finishes the sentence "the compositor did not ..." in the error
pub fn wait_for<D>(
  event_queue: &mut EventQueue<D>,
  state: &mut D,
  what: &str,
  done: impl FnMut(&D) -> bool,
) -> Result<()> {
  let deadline = Instant::now() + COMPOSITOR_TIMEOUT;
  if !dispatch_until(event_queue, state, deadline, done)? {
    bail!(
      "the compositor did not {what} within {}s",
      COMPOSITOR_TIMEOUT.as_secs()
    );
  }
  Ok(())
}

/// a `wl_display.sync` round trip, for at most [`COMPOSITOR_TIMEOUT`]
///
/// every event the compositor sent before answering the sync is dispatched
/// by the time this returns
pub fn roundtrip<D>(
  conn: &Connection,
  event_queue: &mut EventQueue<D>,
  state: &mut D,
) -> Result<()> {
  let synced = Arc::new(Synced(AtomicBool::new(false)));
  conn
    .send_request(
      &conn.display(),
      wl_display::Request::Sync {},
      Some(synced.clone()),
    )
    .context("the wayland connection is closed")?;
  wait_for(event_queue, state, "answer a sync", |_| {
    synced.0.load(Ordering::Relaxed)
  })
}

/// set once the compositor answers the sync it is attached to
struct Synced(AtomicBool);

impl ObjectData for Synced {
  fn event(
    self: Arc<Self>,
    _: &Backend,
    _: Message<ObjectId, OwnedFd>,
  ) -> Option<Arc<dyn ObjectData>> {
    self.0.store(true, Ordering::Relaxed);
    None
  }

  fn destroyed(&self, _: ObjectId) {}
}
