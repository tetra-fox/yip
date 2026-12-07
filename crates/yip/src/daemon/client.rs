use std::io::Write;

use anyhow::Result;

use crate::cli::Cli;

use super::transport;
use super::{ClientMessage, read_response, write_request};

/// dispatches `cli` through a running daemon, if one is reachable
///
/// `Ok(Some(exit_code))` if the daemon handled it, `Ok(None)` if no daemon
/// is reachable (caller falls back to in-process), `Err` on
/// protocol/transport failure after a connection was established
pub(crate) fn try_dispatch(cli: &Cli) -> Result<Option<i32>> {
  let mut stream = match transport::connect() {
    Ok(stream) => stream,
    // a daemon endpoint this user can't use is a setup problem, unlike the
    // usual no-daemon case
    Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
      tracing::warn!(error = %e, "daemon endpoint refused, capturing in-process");
      return Ok(None);
    }
    Err(e) => {
      tracing::debug!(error = %e, "no daemon reachable, capturing in-process");
      return Ok(None);
    }
  };

  write_request(&mut stream, &ClientMessage::Screenshot(cli.clone()))?;

  // stream the response straight to stdout so the daemon's large PNG
  // payload (`-o -`) never sits in client memory
  let stdout = std::io::stdout();
  let mut stdout = stdout.lock();
  let resp = read_response(&mut stream, &mut stdout)?;
  tracing::debug!(exit_code = resp.exit_code, "daemon served the request");
  if !resp.stderr.is_empty() {
    // a failed stderr write has no other stream left to report on
    let _ = std::io::stderr().write_all(resp.stderr.as_bytes());
  }
  Ok(Some(resp.exit_code))
}

/// prints and returns whether a daemon accepts a connection
///
/// backs `yip daemon status`. the connection is tried at the transport
/// endpoint
pub(crate) fn status() -> bool {
  let endpoint = transport::endpoint_display();
  match transport::connect() {
    Ok(_) => {
      println!("running at {endpoint}");
      true
    }
    Err(e) => {
      println!("not running ({endpoint}: {e})");
      false
    }
  }
}

/// asks a running daemon to shut down (`yip daemon stop`)
///
/// a no-op with a note when nothing is running, so it's safe to call
/// unconditionally
pub(crate) fn stop() -> Result<()> {
  let Ok(mut stream) = transport::connect() else {
    eprintln!("{}: no daemon running", yip_capture::NAME);
    return Ok(());
  };
  write_request(&mut stream, &ClientMessage::Shutdown)?;
  let stdout = std::io::stdout();
  let resp = read_response(&mut stream, &mut stdout.lock())?;
  if !resp.stderr.is_empty() {
    // a failed stderr write has no other stream left to report on
    let _ = std::io::stderr().write_all(resp.stderr.as_bytes());
  }
  Ok(())
}
