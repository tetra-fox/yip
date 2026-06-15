use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::mpsc::{Sender, SyncSender, channel, sync_channel};
use std::thread;

use anyhow::Result;

use crate::capture::Capturer;
use crate::gpu::{Prewarmed, start_prewarm};
use crate::image::{
    Destination, EncodeSettings, Picture, copy_to_clipboard, output_summary, set_clipboard_image,
    write_outputs,
};

use super::transport;

use super::{Request, Response, read_msg, write_response};

/// cross-thread messages into the daemon main loop
enum DaemonMsg {
    Request {
        req: Request,
        respond: SyncSender<Response>,
    },
    /// SIGINT / SIGTERM caught by the forwarder thread. breaks the main
    /// loop so `DaemonApp` and its wgpu state drop in order before exit
    Shutdown,
}

struct DaemonApp {
    capturer: Box<dyn Capturer>,
    warmed: Prewarmed,
    /// warmed `arboard::Clipboard` from a one-time startup wayland probe,
    /// so per-request clipboard sets skip the `Clipboard::new()` cost.
    /// `None` if the startup probe failed (requests fall back to per-
    /// request init)
    clipboard: Option<arboard::Clipboard>,
}

impl DaemonApp {
    fn handle_request(&mut self, mut req: Request) -> Response {
        #[cfg(yip_prof)]
        let t0 = std::time::Instant::now();
        let outputs = self.capturer.ready_outputs();
        #[cfg(yip_prof)]
        let t1 = std::time::Instant::now();
        if let Err(e) = crate::plan::normalize(&mut req.cli, &outputs) {
            return Response::err(e.to_string());
        }
        let plan = match crate::plan::plan(&req.cli, &outputs) {
            Ok(p) => p,
            Err(e) => return Response::err(e.to_string()),
        };
        // the daemon always buffers: it encodes into the IPC stdout payload
        // (a Vec<u8>), so the streaming PNG sink would have nowhere to stream
        let cap = crate::pipeline::produce(
            &req.cli,
            self.capturer.as_mut(),
            Some(&self.warmed),
            &outputs,
            plan,
            crate::pipeline::OutputSink::<std::io::Sink>::Buffer,
        );
        #[cfg(yip_prof)]
        let t2 = std::time::Instant::now();
        let resp = match cap {
            Ok(Some(crate::pipeline::Produced::Picture(pic))) => self.write_picture(
                &pic,
                Destination::from_cli(&req.cli).as_ref(),
                EncodeSettings::from_cli(&req.cli),
                req.cli.clipboard,
            ),
            // the Buffer sink only ever yields Produced::Picture
            Ok(Some(crate::pipeline::Produced::Streamed { .. })) => {
                Response::err("internal: buffer sink produced a streamed result")
            }
            // picker cancellation: exit code 1, matching the one-shot path
            Ok(None) => Response {
                exit_code: 1,
                stdout: Vec::new(),
                stderr: String::new(),
            },
            Err(e) => Response::err(e.to_string()),
        };
        #[cfg(yip_prof)]
        {
            let t3 = std::time::Instant::now();
            use crate::prof::ms;
            eprintln!(
                "[prof] path=daemon outputs={:.2} capture={:.2} encode={:.2} total={:.2}",
                ms(t0, t1),
                ms(t1, t2),
                ms(t2, t3),
                ms(t0, t3),
            );
        }
        resp
    }

    /// encode write + optional clipboard set, building the IPC response.
    /// uses the warmed clipboard handle when available
    fn write_picture(
        &mut self,
        picture: &Picture,
        dest: Option<&Destination>,
        settings: EncodeSettings,
        clipboard: bool,
    ) -> Response {
        let mut stdout_bytes: Vec<u8> = Vec::new();
        if let Err(e) = write_outputs(picture, dest, settings, &mut stdout_bytes) {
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

/// raise the malloc->mmap cutoff so the daemon's repeating ~96 MB output
/// buffer recycles through the sbrk heap. without this, glibc's default
/// mmap threshold munmaps each freed output Vec and mmaps the next,
/// costing ~12 ms per bare full-desktop request. raising M_TRIM_THRESHOLD
/// too keeps glibc from returning the pages to the OS between requests.
/// the daemon's one-big-buffer alloc/free shape doesn't fragment under
/// the tuned thresholds. musl exposes `mallopt` as a no-op, so this is
/// safe to call unconditionally on linux
#[cfg(target_os = "linux")]
fn tune_allocator_for_repeating_large_buffers() {
    const M_TRIM_THRESHOLD: libc::c_int = -1;
    const M_MMAP_THRESHOLD: libc::c_int = -3;
    unsafe extern "C" {
        fn mallopt(param: libc::c_int, value: libc::c_int) -> libc::c_int;
    }
    // 200 MiB: above the 96 MB output buffer and any plausible single
    // mtpng / wgpu / arboard alloc, below i32::MAX (mallopt takes c_int)
    unsafe {
        mallopt(M_MMAP_THRESHOLD, 200 * 1024 * 1024);
        mallopt(M_TRIM_THRESHOLD, 200 * 1024 * 1024);
    }
}
#[cfg(not(target_os = "linux"))]
fn tune_allocator_for_repeating_large_buffers() {}

/// write fd of the signal handler's self-pipe, installed once in
/// [`install_shutdown_signals`] and read by the forwarder thread
static SIGNAL_WRITE_FD: AtomicI32 = AtomicI32::new(-1);

/// async-signal-safe handler: writes one byte to the self-pipe. the
/// forwarder thread reads it and posts `Shutdown`. sending on the channel
/// here would not be safe (mpsc locks); `write(2)` is async-signal-safe
#[cfg(unix)]
extern "C" fn shutdown_signal_handler(_: libc::c_int) {
    let fd = SIGNAL_WRITE_FD.load(Ordering::Acquire);
    if fd >= 0 {
        let byte: u8 = b's';
        // SAFETY: write to a valid open fd; one-byte writes to a pipe
        // are atomic; errors (EINTR, EPIPE) are ignored on purpose --
        // the worst case is the daemon ignores the signal
        unsafe {
            libc::write(fd, std::ptr::from_ref(&byte).cast::<libc::c_void>(), 1);
        }
    }
}

/// install SIGINT/SIGTERM handlers routed through a self-pipe so the main
/// loop wakes via a `Shutdown` message and `DaemonApp` drops in order.
/// the default `Term` disposition would skip rust drops and run the gpu
/// driver's atexit cleanup, which deadlocks on NVIDIA. see
/// [[nvidia-prewarm-hang]]
#[cfg(unix)]
fn install_shutdown_signals(tx: Sender<DaemonMsg>) -> Result<()> {
    use anyhow::anyhow;
    let mut fds = [0i32; 2];
    // SAFETY: `pipe2` with a valid array pointer
    let r = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) };
    if r != 0 {
        return Err(anyhow!(
            "pipe2 for shutdown signal: {}",
            std::io::Error::last_os_error()
        ));
    }
    let [read_fd, write_fd] = fds;
    SIGNAL_WRITE_FD.store(write_fd, Ordering::Release);

    // SAFETY: `signal(2)` is safe to call; handler only does write+load.
    // the `as *const ()` step satisfies the strict-provenance pointer
    // cast lint (sighandler_t is `usize` on this glibc)
    let handler_ptr = shutdown_signal_handler as *const () as libc::sighandler_t;
    unsafe {
        libc::signal(libc::SIGINT, handler_ptr);
        libc::signal(libc::SIGTERM, handler_ptr);
    }

    // forwarder thread: blocks on the pipe, fans signals into Shutdown
    thread::spawn(move || {
        let mut buf = [0u8; 8];
        loop {
            // SAFETY: read from a valid open fd; buf is valid for writes
            let n =
                unsafe { libc::read(read_fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
            if n > 0 {
                // one Shutdown is enough; the main loop breaks on the first
                let _ = tx.send(DaemonMsg::Shutdown);
                return;
            }
            if n < 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return;
            }
            // n == 0: writer end closed, daemon is going down anyway
            return;
        }
    });
    Ok(())
}
#[cfg(not(unix))]
fn install_shutdown_signals(_tx: Sender<DaemonMsg>) -> Result<()> {
    Ok(())
}

pub fn run() -> Result<()> {
    // the daemon has no -v on its own argv; clients pass -v per request.
    // 0 keeps it quiet by default, `RUST_LOG=yip=debug yip daemon`
    // overrides for operators tailing the terminal
    crate::log::init(0);

    tune_allocator_for_repeating_large_buffers();

    // bind the listener and start accepting before the slow startup work,
    // so clients firing a hotkey during warmup queue up via mpsc and get
    // served once the main loop starts, instead of seeing "no daemon" and
    // falling back to the cold one-shot path
    let (tx, rx) = channel::<DaemonMsg>();
    install_shutdown_signals(tx.clone())?;
    let listener = transport::listen()?;
    tracing::info!("daemon listening on {}", transport::endpoint_display());
    thread::spawn(move || {
        for stream in listener.incoming() {
            match stream {
                Ok(stream) => {
                    let tx = tx.clone();
                    thread::spawn(move || handle_connection(stream, tx));
                }
                Err(e) => tracing::error!("accept failed: {e}"),
            }
        }
    });

    // run the three slow startups in parallel: wgpu prewarm, wayland
    // capture-backend connect, and the arboard wayland probe. the first
    // request waits on the slowest, not the sum
    let prewarm_h = start_prewarm();
    let clipboard_h = thread::spawn(arboard::Clipboard::new);

    // the capture backend re-reads its output list per request, so
    // hot-plug just works without extra wiring
    let capturer = crate::capture::new_for_platform()?;
    let warmed = prewarm_h.wait()?;

    // a failed clipboard probe is non-fatal: the daemon still serves
    // non-clipboard requests, and clipboard requests retry
    // `Clipboard::new()` per call
    let clipboard = match clipboard_h.join() {
        Ok(Ok(cb)) => Some(cb),
        Ok(Err(e)) => {
            tracing::warn!("clipboard prewarm failed: {e}; will retry per-request");
            None
        }
        Err(_) => {
            tracing::warn!("clipboard prewarm thread panicked; will retry per-request");
            None
        }
    };

    let mut app = DaemonApp {
        capturer,
        warmed,
        clipboard,
    };

    // main loop: serialize all capture/wgpu work on this thread (socket
    // workers send requests via mpsc; the picker runs to completion before
    // the next request). Shutdown breaks out so `app` drops in order
    // before exit, keeping the gpu driver's atexit cleanup from
    // deadlocking. see [[nvidia-prewarm-hang]]
    while let Ok(msg) = rx.recv() {
        match msg {
            DaemonMsg::Request { req, respond } => {
                let resp = app.handle_request(req);
                let _ = respond.send(resp);
            }
            DaemonMsg::Shutdown => break,
        }
    }
    drop(app);
    transport::cleanup();
    Ok(())
}

fn handle_connection(mut stream: transport::Stream, tx: Sender<DaemonMsg>) {
    let req: Request = match read_msg(&mut stream) {
        Ok(r) => r,
        Err(e) => {
            let _ = write_response(&mut stream, &Response::err(format!("read request: {e}")));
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
        let _ = write_response(&mut stream, &Response::err("daemon shutting down"));
        return;
    }
    let resp = resp_rx
        .recv()
        .unwrap_or_else(|_| Response::err("daemon dropped response"));
    let _ = write_response(&mut stream, &resp);
}
