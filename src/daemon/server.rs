use std::sync::mpsc::{Sender, SyncSender, channel, sync_channel};
use std::thread;

use anyhow::Result;

use crate::NAME;
use crate::capture::{Capturer, OutputInfo};
use crate::image::{Destination, Picture, output_summary, write_outputs};
use crate::picker::{OutputCapture, Prewarmed, prewarm};

use super::transport;

use super::{Request, Response, read_msg, write_msg};

/// Cross-thread messages: socket worker → daemon main loop.
enum DaemonMsg {
    /// Sent immediately on socket accept, before the worker reads the request.
    /// Lets the daemon kick off `capture_outputs` in parallel with the
    /// worker's read+parse, so the actual Request handler can consume a cached
    /// frame instead of waiting for the compositor's per-monitor copy
    /// (~50-200ms typical, depending on backend + display count).
    Hint,
    /// The parsed request. `respond` carries the response back to the worker.
    Request {
        req: Request,
        respond: SyncSender<Response>,
    },
}

struct DaemonApp {
    /// Platform-abstract capture backend. Owns all wayland (or future
    /// Windows) plumbing internally — daemon code only talks to it via
    /// the [`Capturer`] trait.
    capturer: Box<dyn Capturer>,
    // wgpu resources kept across requests; create_picker_state clones handles
    warmed: Prewarmed,
    // pre-captured frames keyed by the output id list at capture time. The
    // worker thread sends a Hint on accept so this fills while the worker is
    // still reading the request; if the output set changes between Hint and
    // Request (hot-plug), the snapshot mismatch invalidates the cache.
    cached: Option<CachedCapture>,
}

struct CachedCapture {
    outputs: Vec<OutputInfo>,
    /// Per-output captures. May be `OutputSource::Dmabuf` (the common case,
    /// zero-copy) or `OutputSource::Shm` (fallback on dmabuf-less
    /// compositors). The picker / capture_full / capture_region paths accept
    /// both; the single-display `-d X` path only accepts Shm and drops the
    /// cache on miss.
    captures: Vec<OutputCapture>,
}

impl DaemonApp {
    /// Speculative pre-capture: triggered by the worker thread immediately on
    /// socket accept. Captures all current outputs (dmabuf-preferred) so the
    /// actual Request can consume a cached frame instead of paying the
    /// compositor's copy cost.
    fn handle_hint(&mut self) {
        if self.cached.is_some() {
            return;
        }
        let outputs = self.capturer.ready_outputs();
        if outputs.is_empty() {
            return;
        }
        match self.capturer.capture_all(&outputs, &self.warmed) {
            Ok(captures) => self.cached = Some(CachedCapture { outputs, captures }),
            Err(_) => {
                // silently drop; the actual Request will retry serially with
                // a real error path
            }
        }
    }

    /// Take cached frames if they were captured against the current output
    /// set. A hot-plug between Hint and Request invalidates the cache.
    fn take_consistent_cache(&mut self) -> Option<CachedCapture> {
        let current = self.capturer.ready_outputs();
        let cached = self.cached.take()?;
        let same = cached.outputs.len() == current.len()
            && cached
                .outputs
                .iter()
                .zip(&current)
                .all(|(a, b)| a.id == b.id);
        if same { Some(cached) } else { None }
    }

    fn handle_request(&mut self, req: Request) -> Response {
        // Cache might be from before a hot-plug; outputs reflects either the
        // cached snapshot or the live registry. Same shape either way — the
        // picker pipeline is happy with either.
        let cache = self.take_consistent_cache();
        let outputs = match &cache {
            Some(c) => c.outputs.clone(),
            None => self.capturer.ready_outputs(),
        };
        match crate::picker::produce_picture(
            &req.cli,
            self.capturer.as_mut(),
            Some(&self.warmed),
            &outputs,
            cache.map(|c| c.captures),
        ) {
            Ok(Some(pic)) => write_picture(
                &pic,
                Destination::from_cli(&req.cli).as_ref(),
                req.cli.clipboard,
            ),
            // picker cancellation — same exit code (1) as the one-shot path
            Ok(None) => Response {
                exit_code: 1,
                stdout: Vec::new(),
                stderr: String::new(),
            },
            Err(e) => Response::err(format!("{e}")),
        }
    }
}

/// Wrap [`write_outputs`] into a [`Response`]: buffer any stdout PNG bytes
/// into the response payload (the client proxy dumps them to its real
/// stdout) and put the summary on stderr.
fn write_picture(picture: &Picture, dest: Option<&Destination>, clipboard: bool) -> Response {
    let mut stdout_bytes: Vec<u8> = Vec::new();
    match write_outputs(picture, dest, clipboard, &mut stdout_bytes) {
        Ok(()) => Response {
            exit_code: 0,
            stdout: stdout_bytes,
            stderr: format!("{}\n", output_summary(picture, dest, clipboard)),
        },
        Err(e) => Response::err(format!("{e}")),
    }
}

pub fn run() -> Result<()> {
    // The capture backend re-reads its output list on every request, so
    // hot-plug events propagate without extra plumbing here.
    let capturer = crate::capture::new_for_platform()?;
    let warmed = prewarm()?;

    let (tx, rx) = channel::<DaemonMsg>();

    let listener = transport::listen()?;
    eprintln!("{NAME}-daemon: listening on {}", transport::endpoint_display());

    let accept_tx = tx.clone();
    thread::spawn(move || {
        for stream in listener.incoming() {
            match stream {
                Ok(stream) => {
                    let tx = accept_tx.clone();
                    thread::spawn(move || handle_connection(stream, tx));
                }
                Err(e) => eprintln!("{NAME}-daemon: accept failed: {e}"),
            }
        }
    });

    let mut app = DaemonApp {
        capturer,
        warmed,
        cached: None,
    };

    // main loop: serialize all capture/wgpu work on this thread. socket
    // workers send requests via mpsc; the picker (when invoked) runs to
    // completion before we service the next request.
    while let Ok(msg) = rx.recv() {
        match msg {
            DaemonMsg::Hint => app.handle_hint(),
            DaemonMsg::Request { req, respond } => {
                let resp = app.handle_request(req);
                let _ = respond.send(resp);
            }
        }
    }
    transport::cleanup();
    Ok(())
}

fn handle_connection(mut stream: transport::Stream, tx: Sender<DaemonMsg>) {
    // tell the daemon to start capturing now, in parallel with our read+parse
    // below. delivered FIFO before the Request below, so when the daemon's
    // main loop sees the Request the cache should already be populated.
    // errors here just degrade to the slow path (no cache).
    let _ = tx.send(DaemonMsg::Hint);

    let req: Request = match read_msg(&mut stream) {
        Ok(r) => r,
        Err(e) => {
            let _ = write_msg(&mut stream, &Response::err(format!("read request: {e}")));
            return;
        }
    };
    let (resp_tx, resp_rx) = sync_channel::<Response>(1);
    if tx
        .send(DaemonMsg::Request {
            req,
            respond: resp_tx,
        })
        .is_err()
    {
        let _ = write_msg(&mut stream, &Response::err("daemon shutting down"));
        return;
    }
    let resp = resp_rx
        .recv()
        .unwrap_or_else(|_| Response::err("daemon dropped response"));
    let _ = write_msg(&mut stream, &resp);
}
