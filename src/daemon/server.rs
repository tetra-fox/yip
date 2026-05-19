use std::sync::mpsc::{Sender, SyncSender, channel, sync_channel};
use std::thread;

use anyhow::Result;

use crate::NAME;
use crate::capture::{Capturer, OutputInfo};
use crate::image::{Destination, Picture, output_summary, write_outputs};
use crate::picker::{OutputCapture, Prewarmed, prewarm};

use super::transport;

use super::{Request, Response, read_msg, write_msg};

/// cross-thread messages: socket worker -> daemon main loop
enum DaemonMsg {
    /// sent on socket accept (before reading the request) so the daemon
    /// can pre-capture in parallel with the worker's read+parse
    Hint,
    Request {
        req: Request,
        respond: SyncSender<Response>,
    },
}

struct DaemonApp {
    capturer: Box<dyn Capturer>,
    warmed: Prewarmed,
    /// hint-driven pre-capture. invalidated if the output set changes
    /// between Hint and Request (hot-plug)
    cached: Option<CachedCapture>,
}

struct CachedCapture {
    outputs: Vec<OutputInfo>,
    /// mixed Shm + Dmabuf. the stitch path accepts both. the `-d X` path
    /// only consumes Shm entries and falls back to a fresh capture otherwise
    captures: Vec<OutputCapture>,
    /// cursor mode the cache was captured with. mismatched requests
    /// (`--include-cursor` after a cursor-less hint, or vice versa) drop
    /// the cache and capture fresh
    include_cursor: bool,
}

impl DaemonApp {
    /// speculative pre-capture on socket accept. subsequent Request
    /// consumes the cached frame instead of paying the compositor copy.
    /// the hint path doesn't know yet whether the request will want
    /// `--include-cursor`, so it speculates without; cursor-on requests
    /// drop the cache and capture fresh
    fn handle_hint(&mut self) {
        if self.cached.is_some() {
            return;
        }
        let outputs = self.capturer.ready_outputs();
        if outputs.is_empty() {
            return;
        }
        match self.capturer.capture_all(&outputs, &self.warmed, false) {
            Ok(captures) => {
                self.cached = Some(CachedCapture {
                    outputs,
                    captures,
                    include_cursor: false,
                });
            }
            Err(_) => {
                // silently drop; the actual Request will retry serially with
                // a real error path
            }
        }
    }

    /// take cached frames if they were captured against the current output
    /// set and match the request's cursor mode. a hot-plug between Hint
    /// and Request, or a cursor-mode mismatch, invalidates the cache
    fn take_consistent_cache(&mut self, want_cursor: bool) -> Option<CachedCapture> {
        let current = self.capturer.ready_outputs();
        let cached = self.cached.take()?;
        if cached.include_cursor != want_cursor {
            return None;
        }
        let same = cached.outputs.len() == current.len()
            && cached
                .outputs
                .iter()
                .zip(&current)
                .all(|(a, b)| a.id == b.id);
        if same { Some(cached) } else { None }
    }

    fn handle_request(&mut self, req: Request) -> Response {
        let cache = self.take_consistent_cache(req.cli.include_cursor);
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
            // picker cancellation -- exit code 1, matching the one-shot path
            Ok(None) => Response {
                exit_code: 1,
                stdout: Vec::new(),
                stderr: String::new(),
            },
            Err(e) => Response::err(format!("{e}")),
        }
    }
}

/// daemon-side [`write_outputs`]: buffer stdout PNG bytes into the
/// response payload (the client proxy dumps them on its real stdout)
fn write_picture(picture: &Picture, dest: Option<&Destination>, clipboard: bool) -> Response {
    let mut stdout_bytes: Vec<u8> = Vec::new();
    match write_outputs(picture, dest, clipboard, &mut stdout_bytes) {
        Ok(()) => Response {
            exit_code: 0,
            stdout: stdout_bytes,
            stderr: format!("{}\n", output_summary(picture.width, picture.height, dest, clipboard)),
        },
        Err(e) => Response::err(format!("{e}")),
    }
}

pub fn run() -> Result<()> {
    // the capture backend re-reads its output list on every request, so
    // hot-plug events just work here without any extra wiring
    let capturer = crate::capture::new_for_platform()?;
    let warmed = prewarm()?;

    let (tx, rx) = channel::<DaemonMsg>();

    let listener = transport::listen()?;
    eprintln!(
        "{NAME}-daemon: listening on {}",
        transport::endpoint_display()
    );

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
    // workers send requests via mpsc. the picker (when invoked) runs to
    // completion before we service the next request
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
    // errors here just degrade to the slow path (no cache)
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
