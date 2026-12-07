use std::sync::mpsc::{Sender, SyncSender, channel, sync_channel};
use std::thread;

use anyhow::Result;

use crate::cli::Cli;
use yip_capture::Capturer;
use yip_capture::Picture;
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
  /// from `yip daemon stop`, SIGINT or SIGTERM, or a windows console event
  ///
  /// breaks the main loop so `DaemonApp` and its wgpu state drop in order
  /// before exit
  Shutdown,
}

struct DaemonApp {
  capturer: Box<dyn Capturer>,
  warmed: Prewarmed,
}

impl DaemonApp {
  #[tracing::instrument(level = "debug", name = "request", skip_all)]
  fn handle_request(&mut self, mut cli: Cli) -> Response {
    // the phase spans' close events carry their timings, printed at -vv
    let outputs = tracing::debug_span!("outputs").in_scope(|| self.capturer.ready_outputs());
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
      let _ = tx.send(DaemonMsg::Shutdown);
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
    let _ = tx.send(DaemonMsg::Shutdown);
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
  let listener = transport::listen()?;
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
        Err(e) => tracing::error!(error = %e, "accepting a client failed"),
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
      DaemonMsg::Shutdown => break,
    }
  }
  tracing::info!("daemon stopping");
  drop(app);
  transport::cleanup();
  Ok(())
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
      return write_response(&mut stream, &Response::err(format!("read request: {e:#}")));
    }
  };
  match msg {
    // `yip daemon stop`: ack the client, then wake the main loop so it drops
    // the app in order and exits. the ack goes first because the main loop's
    // exit ends this thread wherever it is
    ClientMessage::Shutdown => {
      tracing::debug!("stop requested by a client");
      let acked = write_response(
        &mut stream,
        &Response {
          exit_code: 0,
          stdout: Vec::new(),
          stderr: format!("{}: daemon stopped\n", yip_capture::NAME),
        },
      );
      // a closed channel means the main loop already exited
      let _ = tx.send(DaemonMsg::Shutdown);
      acked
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
  fn stop_acks_before_the_main_loop_hears_of_it() {
    // the main loop's exit ends the connection thread, so an ack written
    // after Shutdown is posted can be cut off
    let (mut client, server) = UnixStream::pair().expect("socket pair");
    write_request(&mut client, &ClientMessage::Shutdown).expect("write the stop request");
    let (tx, rx) = channel();
    let conn = thread::spawn(move || handle_connection(server, tx));
    assert!(matches!(rx.recv(), Ok(DaemonMsg::Shutdown)));
    client.set_nonblocking(true).expect("nonblocking client");
    let mut byte = [0u8; 1];
    assert!(
      matches!(client.read(&mut byte), Ok(1)),
      "no ack yet when Shutdown arrived"
    );
    conn
      .join()
      .expect("connection thread")
      .expect("handle the stop");
  }
}
