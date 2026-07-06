#[cfg(unix)]
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::mpsc::{Sender, SyncSender, channel, sync_channel};
use std::thread;

use anyhow::Result;

use crate::capture::Capturer;
use crate::gpu::{Prewarmed, start_prewarm};
use crate::image::{Destination, Picture, output_summary, write_outputs};

use super::transport;

use super::{ClientMessage, Request, Response, read_msg, write_response};

/// cross-thread messages into the daemon main loop
enum DaemonMsg {
    Request {
        req: Request,
        respond: SyncSender<Response>,
    },
    /// a request fired by a global hotkey. no client is waiting, so the
    /// response is dropped; the clipboard/file side effects happen inside
    /// `handle_request`
    Fire(Request),
    /// SIGINT / SIGTERM caught by the forwarder thread. breaks the main
    /// loop so `DaemonApp` and its wgpu state drop in order before exit
    Shutdown,
}

struct DaemonApp {
    capturer: Box<dyn Capturer>,
    warmed: Prewarmed,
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
            Ok(Some(crate::pipeline::Produced::Picture(pic))) => write_picture(
                &pic,
                Destination::from_cli(&req.cli).as_ref(),
                req.cli.compression,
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
}

/// encode write + optional clipboard handoff, building the IPC response
fn write_picture(
    picture: &Picture,
    dest: Option<&Destination>,
    compression: crate::cli::Compression,
    clipboard: bool,
) -> Response {
    let mut stdout_bytes: Vec<u8> = Vec::new();
    if let Err(e) = write_outputs(picture, dest, compression, &mut stdout_bytes) {
        return Response::err(e.to_string());
    }
    if clipboard && let Err(e) = crate::clipboard::copy(picture) {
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

/// raise the malloc->mmap cutoff so the daemon's repeating ~96 MB output
/// buffer recycles through the sbrk heap. without this, glibc's default
/// mmap threshold munmaps each freed output Vec and mmaps the next,
/// costing ~80 ms per bare full-desktop request (measured 2026-07-02,
/// 171 -> 88 ms). raising M_TRIM_THRESHOLD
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
#[cfg(unix)]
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
/// sender the console control handler posts `Shutdown` through. set once in
/// [`install_shutdown_signals`] before the handler is registered
#[cfg(windows)]
static SHUTDOWN_TX: std::sync::Mutex<Option<Sender<DaemonMsg>>> = std::sync::Mutex::new(None);

/// console control handler for Ctrl-C / console-close. runs on a
/// windows-injected thread (not a signal context), so it can send on the
/// mpsc directly. posts `Shutdown` so the main loop breaks and `DaemonApp`
/// drops in order before exit; returning TRUE tells windows we handled it,
/// so it doesn't terminate us mid-drop. the ordered drop keeps the gpu
/// driver's atexit cleanup from running against a live device, which
/// deadlocks on NVIDIA. see [[nvidia-prewarm-hang]]
#[cfg(windows)]
unsafe extern "system" fn console_ctrl_handler(_ctrl_type: u32) -> windows::core::BOOL {
    if let Ok(guard) = SHUTDOWN_TX.lock()
        && let Some(tx) = guard.as_ref()
    {
        let _ = tx.send(DaemonMsg::Shutdown);
    }
    windows::core::BOOL(1)
}

// returns Result to match the unix version's signature at the shared `?`
// call site, even though registering the handler is now best-effort
#[cfg(windows)]
#[allow(clippy::unnecessary_wraps)]
fn install_shutdown_signals(tx: Sender<DaemonMsg>) -> Result<()> {
    use windows::Win32::System::Console::SetConsoleCtrlHandler;
    *SHUTDOWN_TX.lock().expect("shutdown tx mutex poisoned") = Some(tx);
    // best-effort: the handler only enables graceful Ctrl-C shutdown, which a
    // console-less daemon (the hidden autostart) can't receive anyway. serving
    // captures doesn't depend on it, so a failure warns rather than aborts
    // SAFETY: console_ctrl_handler is a valid extern "system" fn; it only
    // sends on an mpsc, safe from the handler thread
    if let Err(e) = unsafe { SetConsoleCtrlHandler(Some(console_ctrl_handler), true) } {
        tracing::warn!("console ctrl handler not installed: {e}");
    }
    Ok(())
}

#[cfg(not(any(unix, windows)))]
fn install_shutdown_signals(_tx: Sender<DaemonMsg>) -> Result<()> {
    Ok(())
}

pub fn run(verbose: u8) -> Result<()> {
    // clients pass their own -v per request; this only controls the
    // daemon's logs. `RUST_LOG` overrides when set
    crate::log::init(verbose);

    tune_allocator_for_repeating_large_buffers();

    // bind the listener and start accepting before the slow startup work,
    // so clients firing a hotkey during warmup queue up via mpsc and get
    // served once the main loop starts, instead of seeing "no daemon" and
    // falling back to the cold one-shot path
    let (tx, rx) = channel::<DaemonMsg>();
    install_shutdown_signals(tx.clone())?;
    let listener = transport::listen()?;
    tracing::info!("daemon listening on {}", transport::endpoint_display());

    // register global hotkeys where the platform supports them. a press
    // injects a request into the same mpsc the pipe feeds, so it serializes
    // with client requests. None on wayland (no client-side global key), where
    // the user binds `yip` in their compositor instead
    if let Some(backend) = crate::hotkey::for_platform() {
        let hk_tx = tx.clone();
        let sink: crate::hotkey::ActionSink = Box::new(move |action| match action {
            crate::hotkey::Action::Screenshot(cli) => {
                let _ = hk_tx.send(DaemonMsg::Fire(Request { cli: cli.clone() }));
            }
        });
        let bindings = crate::hotkey::default_bindings();
        thread::spawn(move || {
            if let Err(e) = backend.run(bindings, sink) {
                tracing::warn!("global hotkeys unavailable: {e}");
            }
        });
    }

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

    // run the two slow startups in parallel: wgpu prewarm and the wayland
    // capture-backend connect. the first request waits on the slower one,
    // not the sum. the daemon serves any request, so build the picker
    // pipeline up front
    let prewarm_h = start_prewarm(true);

    // the capture backend re-reads its output list per request, so
    // hot-plug just works without extra wiring
    let capturer = crate::capture::new_for_platform()?;
    let warmed = prewarm_h.wait()?;

    let mut app = DaemonApp { capturer, warmed };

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
            DaemonMsg::Fire(req) => {
                // hotkey-fired: run it, drop the response (no client)
                let _ = app.handle_request(req);
            }
            DaemonMsg::Shutdown => break,
        }
    }
    drop(app);
    transport::cleanup();
    Ok(())
}

fn handle_connection(mut stream: transport::Stream, tx: Sender<DaemonMsg>) {
    let msg: ClientMessage = match read_msg(&mut stream) {
        Ok(m) => m,
        Err(e) => {
            let _ = write_response(&mut stream, &Response::err(format!("read request: {e}")));
            return;
        }
    };
    match msg {
        // `yip daemon stop`: wake the main loop so it drops the app in order
        // and exits, and ack the client so it knows the daemon is going down
        ClientMessage::Shutdown => {
            let _ = tx.send(DaemonMsg::Shutdown);
            let _ = write_response(
                &mut stream,
                &Response {
                    exit_code: 0,
                    stdout: Vec::new(),
                    stderr: format!("{}: daemon stopped\n", crate::NAME),
                },
            );
        }
        ClientMessage::Screenshot(cli) => {
            let (resp_tx, resp_rx) = sync_channel::<Response>(1);
            if tx
                .send(DaemonMsg::Request {
                    req: Request { cli },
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
    }
}
