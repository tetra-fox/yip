use std::io::Write;
use std::process::ExitCode;

use anyhow::{Context, Result};

use crate::cli::Cli;

use super::transport;
use super::{ClientMessage, Response, read_response, write_request};

/// dispatches `cli` through a running daemon, if one is reachable
///
/// `Ok(Some(exit_code))` if the daemon handled it, `Ok(None)` if no daemon
/// is reachable (caller falls back to in-process), `Err` on
/// protocol/transport failure after a connection was established
pub(crate) fn try_dispatch(cli: &Cli) -> Result<Option<ExitCode>> {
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

  // stream the response straight to stdout so the daemon's large PNG
  // payload (`-o -`) never sits in client memory
  let stdout = std::io::stdout();
  let resp = exchange(
    &mut stream,
    &ClientMessage::Screenshot(cli.clone()),
    &mut stdout.lock(),
  )?;
  tracing::debug!(exit_code = resp.exit_code, "daemon served the request");
  Ok(Some(finish(&resp)))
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
/// after the daemon acks, returns once the endpoint is free for a new
/// daemon. a refusal comes back as the daemon's failing exit code. a no-op
/// with a note when nothing is running, so it's safe to call unconditionally
pub(crate) fn stop() -> Result<ExitCode> {
  let Ok(mut stream) = transport::connect() else {
    eprintln!("{}: no daemon running", yip_capture::NAME);
    return Ok(ExitCode::SUCCESS);
  };
  // the pipe instances close only with the daemon process, after its ack
  #[cfg(windows)]
  let daemon = transport::DaemonProcess::serving(&stream).context("opening the daemon process")?;
  let stdout = std::io::stdout();
  let resp = exchange(&mut stream, &ClientMessage::Shutdown, &mut stdout.lock())?;
  // only the ack means the daemon is exiting. any other reply comes from
  // one that refused the stop and keeps running
  #[cfg(windows)]
  if resp.exit_code == 0 {
    daemon
      .wait_for_exit()
      .context("waiting for the daemon to exit")?;
  }
  Ok(finish(&resp))
}

/// prints a reply's stderr and returns its exit code for this process
fn finish(resp: &Response) -> ExitCode {
  if !resp.stderr.is_empty() {
    // a failed stderr write has no other stream left to report on
    let _ = std::io::stderr().write_all(resp.stderr.as_bytes());
  }
  // the daemon sends 0 or 1. anything else still reports failure
  u8::try_from(resp.exit_code).map_or(ExitCode::FAILURE, ExitCode::from)
}

/// sends `msg` and reads the reply, streaming its stdout into `stdout`
fn exchange(
  stream: &mut transport::Stream,
  msg: &ClientMessage,
  stdout: &mut impl Write,
) -> Result<Response> {
  write_request(stream, msg).context("sending the request to the daemon")?;
  read_response(stream, stdout)
}
