use std::sync::mpsc::{Sender, SyncSender, channel, sync_channel};
use std::thread;

use anyhow::Result;

use crate::NAME;
use crate::capture::{Capturer, OutputCapture, OutputInfo};
use crate::gpu::{Prewarmed, dmabuf_modifier_query, prewarm};
use crate::image::{
    Destination, Picture, copy_to_clipboard, output_summary, set_clipboard_image, write_outputs,
};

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
    /// warmed `arboard::Clipboard`. one-time wayland probe at daemon
    /// startup so per-request clipboard sets skip the ~10-50 ms cost of
    /// `Clipboard::new()`. `None` if startup probe failed; clipboard
    /// requests then fall back to per-request init
    clipboard: Option<arboard::Clipboard>,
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
        let modifier_query = dmabuf_modifier_query(&self.warmed);
        match self.capturer.capture_all(&outputs, &modifier_query, false) {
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
        match crate::pipeline::produce_picture(
            &req.cli,
            self.capturer.as_mut(),
            Some(&self.warmed),
            &outputs,
            cache.map(|c| c.captures),
        ) {
            Ok(Some(pic)) => self.write_picture(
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
            Err(e) => Response::err(e.to_string()),
        }
    }

    /// PNG write + optional clipboard set, building the IPC response. uses
    /// the warmed `arboard::Clipboard` when available so per-request
    /// clipboard sets skip the wayland-probe cost of `Clipboard::new()`
    fn write_picture(
        &mut self,
        picture: &Picture,
        dest: Option<&Destination>,
        clipboard: bool,
    ) -> Response {
        let mut stdout_bytes: Vec<u8> = Vec::new();
        if let Err(e) = write_outputs(picture, dest, &mut stdout_bytes) {
            return Response::err(e.to_string());
        }
        if clipboard && let Err(e) = self.set_clipboard(picture) {
            return Response::err(e.to_string());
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

    fn set_clipboard(&mut self, picture: &Picture) -> Result<()> {
        match self.clipboard.as_mut() {
            Some(cb) => set_clipboard_image(cb, picture),
            None => copy_to_clipboard(picture),
        }
    }
}

pub fn run() -> Result<()> {
    // the capture backend re-reads its output list on every request, so
    // hot-plug events just work here without any extra wiring
    let capturer = crate::capture::new_for_platform()?;
    let warmed = prewarm()?;

    // warm arboard once so per-request `-c` paths skip the ~10-50 ms
    // wayland-probe in `Clipboard::new()`. failure here is non-fatal: the
    // daemon still serves non-clipboard requests, and clipboard requests
    // re-try `Clipboard::new()` per call
    let clipboard = match arboard::Clipboard::new() {
        Ok(cb) => Some(cb),
        Err(e) => {
            eprintln!("{NAME}-daemon: clipboard prewarm failed: {e}; will retry per-request");
            None
        }
    };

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
        clipboard,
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
