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
    /// SIGINT / SIGTERM was caught by the signal-forwarder thread.
    /// tells the main loop to break so `DaemonApp` and its wgpu state
    /// drop in declared order before the process exits
    Shutdown,
}

struct DaemonApp {
    capturer: Box<dyn Capturer>,
    warmed: Prewarmed,
    /// warmed `arboard::Clipboard`. one-time wayland probe at daemon
    /// startup so per-request clipboard sets skip the ~10-50 ms cost of
    /// `Clipboard::new()`. `None` if startup probe failed; clipboard
    /// requests then fall back to per-request init
    clipboard: Option<arboard::Clipboard>,
}

impl DaemonApp {
    fn handle_request(&mut self, mut req: Request) -> Response {
        #[cfg(yip_prof)]
        let t0 = std::time::Instant::now();
        let outputs = self.capturer.ready_outputs();
        #[cfg(yip_prof)]
        let t1 = std::time::Instant::now();
        // fold -r (logical) / -R (physical) into a single physical-space
        // region on req.cli.region. mirrors what main() does for one-shot
        if let Err(e) = crate::pipeline::normalize_region(&mut req.cli, &outputs) {
            return Response::err(e.to_string());
        }
        let cap = crate::pipeline::produce_picture(
            &req.cli,
            self.capturer.as_mut(),
            Some(&self.warmed),
            &outputs,
            None,
        );
        #[cfg(yip_prof)]
        let t2 = std::time::Instant::now();
        let resp = match cap {
            Ok(Some(pic)) => self.write_picture(
                &pic,
                Destination::from_cli(&req.cli).as_ref(),
                EncodeSettings::from_cli(&req.cli),
                req.cli.clipboard,
            ),
            // picker cancellation -- exit code 1, matching the one-shot path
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
    /// uses the warmed `arboard::Clipboard` when available so per-request
    /// clipboard sets skip the wayland-probe cost of `Clipboard::new()`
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

/// raise the malloc->mmap cutoff so the daemon's repeating ~96 MB
/// output buffer allocation lands in the sbrk heap instead of getting
/// fresh-mmap'd every request. without this, glibc's default mmap
/// threshold (~32 MB ceiling) forces every freed output Vec to
/// munmap and the next one to mmap, costing ~12 ms per request that
/// shows up as `<std::alloc::System as GlobalAlloc>::dealloc` -> munmap
/// in the bare full-desktop profile. matching M_TRIM_THRESHOLD keeps
/// glibc from giving the page range back to the OS via brk between
/// requests. this is process-wide; the daemon's allocation shape
/// (one big buffer alloc/free in lockstep, no concurrent giant
/// allocations) doesn't fragment under the tuned thresholds.
/// libc-musl exposes `mallopt` as a no-op stub, so this is safe to
/// call unconditionally on linux
#[cfg(target_os = "linux")]
fn tune_allocator_for_repeating_large_buffers() {
    // glibc-specific tunables. M_MMAP_THRESHOLD = -3, M_TRIM_THRESHOLD = -1
    const M_TRIM_THRESHOLD: libc::c_int = -1;
    const M_MMAP_THRESHOLD: libc::c_int = -3;
    unsafe extern "C" {
        fn mallopt(param: libc::c_int, value: libc::c_int) -> libc::c_int;
    }
    // 200 MiB ceiling: comfortably above our 96 MB output buffer and
    // any plausible single allocation in mtpng / wgpu / arboard, but
    // well below i32::MAX (mallopt's value arg is c_int)
    unsafe {
        mallopt(M_MMAP_THRESHOLD, 200 * 1024 * 1024);
        mallopt(M_TRIM_THRESHOLD, 200 * 1024 * 1024);
    }
}
#[cfg(not(target_os = "linux"))]
fn tune_allocator_for_repeating_large_buffers() {}

/// write fd of the self-pipe used by the signal handler. installed
/// once in [`install_shutdown_signals`] and read by the forwarder
/// thread that converts a signal write into a `Shutdown` message
static SIGNAL_WRITE_FD: AtomicI32 = AtomicI32::new(-1);

/// async-signal-safe handler: writes one byte to the self-pipe. the
/// forwarder thread reads it and posts `Shutdown` on the main loop's
/// channel. doing the channel send here is *not* safe (mpsc takes
/// locks); `write(2)` is async-signal-safe per POSIX
#[cfg(unix)]
extern "C" fn shutdown_signal_handler(_: libc::c_int) {
    let fd = SIGNAL_WRITE_FD.load(Ordering::Acquire);
    if fd >= 0 {
        let byte: u8 = b's';
        // SAFETY: write to a valid open fd; one-byte writes to a pipe
        // are atomic; errors (EINTR, EPIPE) are ignored on purpose --
        // the worst case is the daemon ignores the signal
        unsafe {
            libc::write(fd, &byte as *const u8 as *const libc::c_void, 1);
        }
    }
}

/// install SIGINT/SIGTERM handlers that route through a self-pipe so the
/// main loop's `rx.recv()` wakes via a normal `Shutdown` message and
/// `DaemonApp` drops in declared order. without this, default `Term`
/// disposition runs the gpu driver's atexit cleanup with rust drop
/// chains skipped, which on NVIDIA deadlocks on the driver's worker
/// pool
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
                // one Shutdown is enough -- main loop breaks on first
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
            // n == 0 -> writer end closed, daemon is going down anyway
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
    // daemon has no -v on its own argv (clients pass -v on the request
    // side and read their own client-local tracing). 0 keeps the daemon
    // quiet by default; `RUST_LOG=yip=debug yip daemon` overrides for
    // operators tailing the daemon's terminal
    crate::log::init(0);

    // tune glibc's mmap/trim thresholds so the repeating ~96 MB output
    // buffer recycles through the sbrk heap instead of mmap/munmap
    // (see comment on the helper)
    tune_allocator_for_repeating_large_buffers();

    // bind the listener and start accepting connections BEFORE doing the
    // slow startup work. clients that fire a hotkey during the daemon's
    // first ~50-100ms of warmup queue up via mpsc and get served as soon
    // as the main loop kicks off, instead of seeing "no daemon" and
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

    // run the three slow startups in parallel: wgpu prewarm (~30-80 ms),
    // wayland capture-backend connect (~10-30 ms), and arboard wayland
    // probe (~10-50 ms). first request can be served as soon as the
    // slowest finishes, not the sum
    let prewarm_h = start_prewarm();
    let clipboard_h = thread::spawn(arboard::Clipboard::new);

    // the capture backend re-reads its output list on every request, so
    // hot-plug events just work here without any extra wiring
    let capturer = crate::capture::new_for_platform()?;
    let warmed = prewarm_h.wait()?;

    // warmed clipboard handle lets per-request `-c` paths skip the
    // ~10-50 ms wayland-probe in `Clipboard::new()`. failure here is
    // non-fatal: the daemon still serves non-clipboard requests, and
    // clipboard requests re-try `Clipboard::new()` per call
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

    // main loop: serialize all capture/wgpu work on this thread. socket
    // workers send requests via mpsc. the picker (when invoked) runs to
    // completion before we service the next request. Shutdown breaks
    // out so `app` drops (and with it the wgpu device + instance) in
    // declared order BEFORE process exit, which keeps the gpu driver's
    // atexit cleanup from deadlocking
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
