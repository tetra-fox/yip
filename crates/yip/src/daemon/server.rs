use std::io::Write;
use std::sync::mpsc::{Sender, SyncSender, channel, sync_channel};
use std::thread;

use anyhow::Result;

use crate::cli::Cli;
use yip_capture::{Capturer, OutputInfo, Picture};
use yip_render::gpu::{Prewarmed, start_prewarm};
use yip_render::output::{Destination, output_summary, write_outputs};

use super::transport;

use super::{ClientMessage, Incoming, Response, other_build_message, read_request, write_response};

/// cross-thread messages into the daemon main loop
enum DaemonMsg {
  Request {
    cli: Cli,
    respond: SyncSender<Response>,
  },
  /// request fired by a global hotkey, with no client waiting
  ///
  /// the response is dropped. the clipboard and file side effects happen
  /// inside `handle_request`
  Fire(Cli),
  /// request to stop the daemon
  ///
  /// from `yip daemon stop`, SIGINT or SIGTERM, or a windows console event.
  /// a stop client's stream rides along, and it gets its ack after the
  /// daemon's state has dropped
  ///
  /// breaks the main loop so `DaemonApp` and its wgpu state drop in order
  /// before exit
  Shutdown { ack: Option<transport::Stream> },
}

/// the pause before accepting again after an accept failed
const ACCEPT_RETRY: std::time::Duration = std::time::Duration::from_secs(1);

struct DaemonApp {
  capturer: Box<dyn Capturer>,
  warmed: Prewarmed,
}

impl DaemonApp {
  /// lists the outputs, reconnecting once if the backend lost the compositor
  ///
  /// a compositor restart leaves the daemon's connection dead. the next
  /// request then gets a new backend instead of the same error forever
  fn ready_outputs(&mut self) -> Result<Vec<OutputInfo>> {
    let lost = match self.capturer.ready_outputs() {
      Ok(outputs) => return Ok(outputs),
      Err(e) => e,
    };
    tracing::warn!("reconnecting the capture backend: {lost:#}");
    self.capturer = yip_capture::new_for_platform()?;
    self.capturer.ready_outputs()
  }

  #[tracing::instrument(level = "debug", name = "request", skip_all)]
  fn handle_request(&mut self, mut cli: Cli) -> Response {
    // a device that faulted (lost on a driver reset, or a rejected request)
    // is replaced before it serves another
    if self.warmed.check().is_err() {
      tracing::warn!("rebuilding the gpu device after a fault");
      match start_prewarm(true).wait() {
        Ok(warmed) => self.warmed = warmed,
        Err(e) => return Response::err(format!("rebuilding the gpu device: {e:#}")),
      }
    }
    // the phase spans' close events carry their timings, printed at -vv
    let outputs = tracing::debug_span!("outputs").in_scope(|| self.ready_outputs());
    let outputs = match outputs {
      Ok(outputs) => outputs,
      Err(e) => return Response::err(format!("{e:#}")),
    };
    let plan = tracing::debug_span!("plan").in_scope(|| {
      crate::plan::normalize(&mut cli, &outputs)?;
      crate::plan::plan(&cli, &outputs)
    });
    let plan = match plan {
      Ok(p) => p,
      Err(e) => return Response::err(format!("{e:#}")),
    };
    // the daemon always buffers: it encodes into the IPC stdout payload
    // (a Vec<u8>), so the streaming PNG sink would have nowhere to stream
    let cap = tracing::debug_span!("capture").in_scope(|| {
      crate::pipeline::produce(
        &cli,
        self.capturer.as_mut(),
        Some(&self.warmed),
        &outputs,
        plan,
        crate::pipeline::BufferSink,
      )
    });
    let resp = tracing::debug_span!("encode").in_scope(|| match cap {
      Ok(Some(pic)) => write_picture(
        &pic,
        cli.destination().as_ref(),
        cli.compression,
        cli.clipboard,
      ),
      // picker cancellation: exit code 1, matching the one-shot path
      Ok(None) => Response {
        exit_code: 1,
        stdout: Vec::new(),
        stderr: String::new(),
      },
      Err(e) => Response::err(format!("{e:#}")),
    });
    // the client prints the error. this keeps it in the daemon's log too
    tracing::debug!(
      exit_code = resp.exit_code,
      stderr = resp.stderr.trim_end(),
      "request served",
    );
    resp
  }
}

/// encode write + optional clipboard handoff, building the IPC response
fn write_picture(
  picture: &Picture,
  dest: Option<&Destination>,
  compression: yip_render::png::Compression,
  clipboard: bool,
) -> Response {
  let mut stdout_bytes: Vec<u8> = Vec::new();
  if let Err(e) = write_outputs(picture, dest, compression, &mut stdout_bytes) {
    return Response::err(format!("{e:#}"));
  }
  if clipboard && let Err(e) = crate::clipboard::copy(picture) {
    return Response::err(format!("{e:#}"));
  }
  Response {
    exit_code: 0,
    stdout: stdout_bytes,
    stderr: format!(
      "{}\n",
      output_summary(picture.width, picture.height, dest, clipboard)
    ),
  }
}

/// raises glibc's mmap and trim thresholds for the output buffer
///
/// the daemon's repeating ~96 MB output buffer is then reused from the heap
/// and stays mapped between requests. otherwise each request munmaps and
/// re-mmaps it, about 80 ms per bare full-desktop request. one big alloc
/// and free per request doesn't fragment under these thresholds. other
/// libcs (musl) have no such tunables, so it's a no-op there
#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn tune_allocator_for_repeating_large_buffers() {
  use libc::{M_MMAP_THRESHOLD, M_TRIM_THRESHOLD, mallopt};
  // 200 MiB: above the 96 MB output buffer and any plausible single
  // mtpng / wgpu / arboard alloc, below i32::MAX (mallopt takes c_int)
  // SAFETY: mallopt only adjusts glibc's allocator tunables. it runs at
  // daemon startup before any other thread exists, and both params are
  // valid for it
  unsafe {
    mallopt(M_MMAP_THRESHOLD, 200 * 1024 * 1024);
    mallopt(M_TRIM_THRESHOLD, 200 * 1024 * 1024);
  }
}
#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
const fn tune_allocator_for_repeating_large_buffers() {}

/// installs SIGINT and SIGTERM handlers that post `Shutdown`
///
/// a waiter thread turns the first signal into a `Shutdown` message so the
/// main loop breaks and `DaemonApp` drops in order. the default `Term`
/// disposition would skip rust drops and run the gpu driver's atexit
/// cleanup, which deadlocks on NVIDIA unless the wgpu device and instance
/// were dropped first
#[cfg(unix)]
fn install_shutdown_signals(tx: Sender<DaemonMsg>) -> Result<()> {
  use anyhow::Context;
  use signal_hook::consts::{SIGINT, SIGTERM};
  let mut signals = signal_hook::iterator::Signals::new([SIGINT, SIGTERM])
    .context("registering the shutdown signal handlers")?;
  thread::spawn(move || {
    // one Shutdown is enough, the main loop breaks on the first
    if let Some(signal) = signals.forever().next() {
      tracing::debug!(signal, "shutdown signal received");
      // a closed channel means the main loop already exited
      let _ = tx.send(DaemonMsg::Shutdown { ack: None });
    }
  });
  Ok(())
}
/// sender the console control handler posts `Shutdown` through
///
/// set once in [`install_shutdown_signals`] before the handler is
/// registered
#[cfg(windows)]
static SHUTDOWN_TX: std::sync::Mutex<Option<Sender<DaemonMsg>>> = std::sync::Mutex::new(None);

/// posts `Shutdown` for a console control event
///
/// runs on a windows-injected thread (not a signal context), so it can send
/// on the mpsc directly. for Ctrl-C and Ctrl-Break, returning TRUE keeps the
/// process alive, so the main loop breaks and drops `DaemonApp` in order.
/// the ordered drop keeps the gpu driver's atexit cleanup from running
/// against a live device, which deadlocks on NVIDIA. on console close,
/// logoff and shutdown, windows ends the process as soon as the handler
/// returns
#[cfg(windows)]
unsafe extern "system" fn console_ctrl_handler(_ctrl_type: u32) -> windows::core::BOOL {
  if let Ok(guard) = SHUTDOWN_TX.lock()
    && let Some(tx) = guard.as_ref()
  {
    // a closed channel means the main loop already exited
    let _ = tx.send(DaemonMsg::Shutdown { ack: None });
  }
  windows::core::BOOL(1)
}

// returns Result to match the unix version at the shared `?` call site.
// registering the handler is best-effort
#[cfg(windows)]
#[allow(clippy::unnecessary_wraps)]
fn install_shutdown_signals(tx: Sender<DaemonMsg>) -> Result<()> {
  use windows::Win32::System::Console::SetConsoleCtrlHandler;
  *SHUTDOWN_TX.lock().expect("shutdown tx mutex poisoned") = Some(tx);
  // best-effort: the handler only enables graceful Ctrl-C shutdown, which a
  // console-less daemon (the hidden autostart) can't receive anyway. serving
  // captures doesn't depend on it, so a failure warns rather than aborts
  // SAFETY: console_ctrl_handler is a valid extern "system" fn. it only
  // sends on an mpsc, safe from the handler thread
  if let Err(e) = unsafe { SetConsoleCtrlHandler(Some(console_ctrl_handler), true) } {
    tracing::warn!(error = %e, "console ctrl handler not installed");
  }
  Ok(())
}

pub(crate) fn run() -> Result<()> {
  tune_allocator_for_repeating_large_buffers();

  // bind the listener and start accepting before the slow startup work,
  // so clients firing a hotkey during warmup queue up via mpsc and get
  // served once the main loop starts, instead of seeing "no daemon" and
  // falling back to the cold one-shot path
  let (tx, rx) = channel::<DaemonMsg>();
  install_shutdown_signals(tx.clone())?;
  let (claim, listener) = transport::listen()?;
  tracing::info!(endpoint = %transport::endpoint_display(), "daemon listening");

  // register global hotkeys where the platform supports them. a press
  // injects a request into the same mpsc the pipe feeds, so it serializes
  // with client requests. None on wayland (no client-side global key), where
  // the user binds `yip` in their compositor instead
  if let Some(backend) = crate::hotkey::for_platform() {
    let hk_tx = tx.clone();
    let sink: crate::hotkey::ActionSink = Box::new(move |action| match action {
      crate::hotkey::Action::Screenshot(cli) => {
        // a closed channel means the main loop exited and the daemon is
        // going down
        let _ = hk_tx.send(DaemonMsg::Fire(cli.clone()));
      }
    });
    let bindings = crate::hotkey::default_bindings();
    thread::spawn(move || {
      if let Err(e) = backend.run(bindings, sink) {
        tracing::warn!(error = %e, "global hotkeys unavailable");
      }
    });
  }

  thread::spawn(move || {
    for stream in listener.incoming() {
      match stream {
        Ok(stream) => {
          let tx = tx.clone();
          thread::spawn(move || {
            // a client that hangs up mid-request is its own problem, so
            // this stays out of the daemon's default warn log
            if let Err(e) = handle_connection(stream, tx) {
              tracing::debug!(error = %format_args!("{e:#}"), "client connection dropped");
            }
          });
        }
        Err(e) => {
          tracing::error!(error = %e, "accepting a client failed");
          // what fails an accept (no fds left, no pipe instance) lasts, and
          // retrying at once would spin on it
          thread::sleep(ACCEPT_RETRY);
        }
      }
    }
  });

  // run the two slow startups in parallel: wgpu prewarm and the capture
  // backend connect. the first request waits on the slower one. the daemon
  // serves any request, so build the picker pipeline up front
  let (capturer, warmed) = tracing::debug_span!("startup").in_scope(|| -> Result<_> {
    let prewarm_h = start_prewarm(true);
    // the capture backend re-reads its output list per request, so
    // hot-plug just works without extra wiring
    let capturer = yip_capture::new_for_platform();
    // joined before either error returns. a prewarm thread still
    // initializing the driver at exit hangs the process on NVIDIA
    let warmed = prewarm_h.wait();
    Ok((capturer?, warmed?))
  })?;
  tracing::info!("daemon ready");

  let mut app = DaemonApp { capturer, warmed };

  // serialize all capture and wgpu work on this thread. socket workers
  // send requests via mpsc, and the picker runs to completion before the
  // next request
  let mut stopper = None;
  while let Ok(msg) = rx.recv() {
    match msg {
      DaemonMsg::Request { cli, respond } => {
        let resp = app.handle_request(cli);
        // the worker drops its receiver only when its thread died, and
        // then nobody is left to answer
        let _ = respond.send(resp);
      }
      DaemonMsg::Fire(cli) => {
        tracing::debug!("hotkey request received");
        // no client waits on a hotkey, so the log is the only place a
        // failure can show. a cancelled picker exits 1 with no message
        let resp = app.handle_request(cli);
        if resp.exit_code != 0 && !resp.stderr.is_empty() {
          tracing::warn!(error = resp.stderr.trim_end(), "hotkey request failed");
        }
      }
      DaemonMsg::Shutdown { ack } => {
        stopper = ack;
        break;
      }
    }
  }
  tracing::info!("daemon stopping");
  drop(app);
  // stop clients that queued behind the first are acked too. queued
  // captures drop their responders and fail with "daemon dropped response"
  let others = rx.try_iter().filter_map(|msg| match msg {
    DaemonMsg::Shutdown { ack } => ack,
    DaemonMsg::Request { .. } | DaemonMsg::Fire(_) => None,
  });
  release_then_ack(claim, stopper.into_iter().chain(others));
  Ok(())
}

/// gives up the daemon's claim, then tells each stop client it stopped
///
/// on unix the claim is the lock and the socket, so the ack coming last lets
/// `yip daemon stop && yip daemon start` find them free. on windows the pipe
/// closes with the process, and the stop client waits for its exit
fn release_then_ack(claim: transport::Claim, stoppers: impl IntoIterator<Item = impl Write>) {
  claim.release();
  let stopped = Response {
    exit_code: 0,
    stdout: Vec::new(),
    stderr: format!("{}: daemon stopped\n", yip_capture::NAME),
  };
  for mut stream in stoppers {
    // a stop client that already hung up has nobody left to tell
    if let Err(e) = write_response(&mut stream, &stopped) {
      tracing::debug!(error = %format_args!("{e:#}"), "stop client dropped before its ack");
    }
  }
}

fn handle_connection(mut stream: transport::Stream, tx: Sender<DaemonMsg>) -> Result<()> {
  let msg = match read_request(&mut stream) {
    Ok(Incoming::Message(m)) => m,
    Ok(Incoming::Hangup) => {
      tracing::trace!("client hung up without a request");
      return Ok(());
    }
    Ok(Incoming::OtherBuild(v)) => {
      tracing::debug!(client_version = %v, "refused a request from another build");
      return write_response(&mut stream, &Response::err(other_build_message(&v)));
    }
    Err(e) => {
      tracing::debug!(error = %format_args!("{e:#}"), "unreadable request");
      // a read that ran into the transport's timeout reports one of these
      let timed_out = e.downcast_ref::<std::io::Error>().is_some_and(|io| {
        matches!(
          io.kind(),
          std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
        )
      });
      let reason = if timed_out {
        "no request arrived in time".to_owned()
      } else {
        format!("read request: {e:#}")
      };
      return write_response(&mut stream, &Response::err(reason));
    }
  };
  match msg {
    // `yip daemon stop`: the main loop acks after its teardown, so the
    // stream goes with the message
    ClientMessage::Shutdown => {
      tracing::debug!("stop requested by a client");
      // a closed channel means run already returned and the process is
      // exiting. the client then reads an EOF from the dropped stream
      let _ = tx.send(DaemonMsg::Shutdown { ack: Some(stream) });
      Ok(())
    }
    ClientMessage::Screenshot(cli) => {
      tracing::debug!("screenshot request received");
      let (resp_tx, resp_rx) = sync_channel::<Response>(1);
      if tx
        .send(DaemonMsg::Request {
          cli,
          respond: resp_tx,
        })
        .is_err()
      {
        return write_response(&mut stream, &Response::err("daemon shutting down"));
      }
      let resp = resp_rx
        .recv()
        .unwrap_or_else(|_| Response::err("daemon dropped response"));
      write_response(&mut stream, &resp)
    }
  }
}

#[cfg(all(test, unix))]
mod tests {
  use std::io::Read;
  use std::os::unix::net::UnixStream;

  use super::*;
  use crate::daemon::write_request;

  #[test]
  fn stop_request_hands_its_stream_to_the_main_loop() {
    // the main loop acks after teardown, so the connection thread must not
    let (mut client, server) = UnixStream::pair().expect("socket pair");
    write_request(&mut client, &ClientMessage::Shutdown).expect("write the stop request");
    let (tx, rx) = channel();
    handle_connection(server, tx).expect("handle the stop");
    let Ok(DaemonMsg::Shutdown { ack: Some(_held) }) = rx.recv() else {
      panic!("no Shutdown carrying the client's stream");
    };
    client.set_nonblocking(true).expect("nonblocking client");
    let mut byte = [0u8; 1];
    let read = client.read(&mut byte).map_err(|e| e.kind());
    assert_eq!(
      read,
      Err(std::io::ErrorKind::WouldBlock),
      "acked before teardown"
    );
  }

  /// stop client that tries to bind a new daemon the moment its ack lands
  struct BindOnAck<'a> {
    dir: &'a std::path::Path,
    rebound: Option<Result<()>>,
  }

  impl Write for BindOnAck<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
      if self.rebound.is_none() {
        self.rebound = Some(transport::bind(self.dir).map(drop));
      }
      Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
      Ok(())
    }
  }

  #[test]
  fn endpoint_is_free_once_the_stop_is_acked() {
    // `yip daemon stop && yip daemon start` must not race the old daemon
    let _forks = crate::fork_guard();
    let dir = std::env::temp_dir().join(format!("yip-stop-ack-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create the runtime dir");
    let (claim, listener) = transport::bind(&dir).expect("bind the first daemon");
    let mut client = BindOnAck {
      dir: &dir,
      rebound: None,
    };
    release_then_ack(claim, [&mut client]);
    // the old accept thread keeps its listener until the process exits
    drop(listener);
    let rebound = client.rebound.expect("stop client acked");
    std::fs::remove_dir_all(&dir).expect("remove the runtime dir");
    rebound.expect("bind once the stop is acked");
  }
}
