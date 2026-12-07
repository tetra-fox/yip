// idiom baseline: pedantic + nursery clippy are on, so `cargo clippy` flags
// non-idiomatic code crate-wide. the allows below are the lints whose advice
// conflicts with this codebase's deliberate style, each kept narrow with the
// reason it's off. anything not allowed here is expected to stay clean
#![warn(clippy::pedantic, clippy::nursery)]
// graphics + geometry code crosses numeric types constantly (pixel coords,
// scales, dimensions, DRM/Vulkan widths). the conversions are intentional and
// bounded; From-where-infallible and truncation/sign/precision warnings are
// pure noise here
#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    clippy::cast_lossless
)]
// protocol, format, and API names (wl_output, XRGB8888, vkAllocateMemory) are
// written as plain prose in doc comments by choice; backtick-decorating every
// one of them is churn that doesn't aid reading
#![allow(clippy::doc_markdown)]
// geometry uses short, conventional names (x, y, w, h, a, b) and paired
// bindings (corner_a/corner_b, min_x/max_x). they're clearer than verbose
// alternatives in the math they appear in
#![allow(clippy::many_single_char_names, clippy::similar_names)]
// the Cli is a flag bag and Modifiers is (shift, ctrl, alt); grouping their
// bools into sub-structs would obscure, not clarify
#![allow(clippy::struct_excessive_bools, clippy::struct_field_names)]
// setup and FFI functions (wgpu prewarm, the dmabuf->Vulkan import) are long
// because their SAFETY reasoning and resource ordering belong together;
// splitting them would scatter the invariants
#![allow(clippy::too_many_lines)]
// raw-pointer const casts and borrow-as-ptr appear in the ash/Vulkan FFI where
// they mirror the C API shape; rewriting them obscures the FFI correspondence
#![allow(clippy::ptr_as_ptr, clippy::borrow_as_ptr)]
// DmabufHandle's Debug deliberately formats fourcc/modifier as hex and omits
// the raw fd; "include all fields" would defeat the point
#![allow(clippy::missing_fields_in_debug)]
// some match arms share a body but document distinct cases (e.g. the picker's
// Escape handler, where Display-exit and idle-Drag-exit both cancel); keeping
// them separate keeps the intent visible
#![allow(clippy::match_same_arms)]
// a few helpers and consts are defined after statements in the same scope,
// next to their only use; hoisting them to the top would separate them from
// context for no real gain
#![allow(clippy::items_after_statements)]
// passing small Copy/owned values (Cli, settings) by value to functions that
// only read them matches the call sites' move semantics and the daemon's
// owned-request flow; by-ref would force borrows that don't help
#![allow(clippy::needless_pass_by_value)]
// the float == compares here are identity checks on exact, constructed values
// (tween target rects, test assertions against literal 0.0/1.0 UVs), not the
// approximate-result comparisons float_cmp guards against
#![allow(clippy::float_cmp)]
// --- nursery lints allowed below this line, same rule: narrow + reasoned ---
// the crate is all private modules, so every pub(crate) item is "inside a
// private module" by construction. pub(crate) is still the correct, intentful
// visibility marker (vs pub or bare), so this lint is pure noise here
#![allow(clippy::redundant_pub_crate)]
// mul_add is more accurate but shifts results by a ULP; the clip-space and UV
// math here gets rounded to integer pixels at monitor/tile seams, where a ULP
// shift could move a boundary pixel. the existing form is the tested one
#![allow(clippy::suboptimal_flops)]
// map_or_else over an if-let/else is often less readable when the else arm
// does real work (compute-and-cache, diverging branches); kept as if-let here
#![allow(clippy::option_if_let_else)]
// reconfigure_surface / render_window take &mut PickerState to document that
// they mutate GPU/surface state, even though wgpu's interior mutability means
// the struct itself is only read; &mut matches the event loop's ownership
#![allow(clippy::needless_pass_by_ref_mut)]

use anyhow::{Result, bail};
use clap::{Parser, Subcommand};

mod capture;
mod cli;
mod clipboard;
#[cfg(all(target_os = "linux", feature = "rec"))]
mod compositor;
// unix socket + signal shutdown on unix; named pipe + console-ctrl shutdown
// on windows
#[cfg(any(unix, windows))]
mod daemon;
mod gpu;
// global hotkeys are registered by the daemon; the module has a backend only
// where the OS allows a client to grab keys (windows), none on wayland. the
// bindings are read only by a backend, so they go unread where there is none
#[cfg(any(unix, windows))]
#[cfg_attr(not(windows), allow(dead_code))]
mod hotkey;
mod image;
mod log;
mod picker;
mod pipeline;
mod plan;
mod prof;
#[cfg(feature = "rec")]
mod rec;
mod stitch;

pub const NAME: &str = env!("CARGO_PKG_NAME");

use cli::{Cli, CompletionShell};
use image::{Destination, output_summary, write_outputs};

/// the whole grammar: bare `yip [flags]` screenshots, everything else
/// is a subcommand. screenshot flags and subcommands are mutually
/// exclusive so `yip -c rec` errors instead of silently screenshotting
#[derive(Parser)]
#[command(
    name = env!("CARGO_PKG_NAME"),
    about,
    args_conflicts_with_subcommands = true,
)]
// advertise the daemon subcommand only where a transport exists
#[cfg_attr(any(unix, windows), command(after_help = concat!(
    "Run `", env!("CARGO_PKG_NAME"),
    " daemon start` to launch a background server; subsequent invocations \
     reuse its capture-backend + warmed wgpu state for faster cold start."
)))]
struct TopCli {
    #[command(subcommand)]
    command: Option<Command>,
    #[command(flatten)]
    shot: Cli,
}

#[derive(Subcommand)]
enum Command {
    /// record a region or monitor to an H.265 MP4
    #[cfg(feature = "rec")]
    Rec(rec::RecCli),
    /// run the always-warm daemon (capture connection + wgpu state)
    #[cfg(any(unix, windows))]
    Daemon(cli::DaemonCli),
    /// list available displays (index, name, geometry, scale)
    ///
    /// the names are stable per session and what `-d` accepts. backend-
    /// neutral -- wayland reports `wl_output` names like `DP-1`, the
    /// future Windows backend would report `\\.\DISPLAY1` or similar
    Displays,
    /// print a shell completion script to stdout
    ///
    /// usage: `yip completions zsh > ~/.zfunc/_yip`, etc
    Completions {
        #[arg(value_enum)]
        shell: CompletionShell,
    },
    /// print version info
    ///
    /// tty stdout renders a figlet banner with a random italic tagline;
    /// piped/redirected prints the bare `yip <version>`
    Version,
    /// internal: serve a clipboard payload from stdin until replaced.
    /// spawned by `-c`; not for direct use
    #[cfg(target_os = "linux")]
    #[command(hide = true)]
    ClipboardServe,
}

fn emit_completions(shell: CompletionShell) {
    use clap::CommandFactory;
    use clap_complete::generate;
    let mut cmd = TopCli::command();
    let mut out = std::io::stdout();
    match shell {
        CompletionShell::Bash => {
            generate(clap_complete::shells::Bash, &mut cmd, NAME, &mut out);
        }
        CompletionShell::Elvish => {
            generate(clap_complete::shells::Elvish, &mut cmd, NAME, &mut out);
        }
        CompletionShell::Fish => {
            generate(clap_complete::shells::Fish, &mut cmd, NAME, &mut out);
        }
        CompletionShell::Nushell => {
            generate(clap_complete_nushell::Nushell, &mut cmd, NAME, &mut out);
        }
        CompletionShell::Powershell => {
            generate(clap_complete::shells::PowerShell, &mut cmd, NAME, &mut out);
        }
        CompletionShell::Zsh => {
            generate(clap_complete::shells::Zsh, &mut cmd, NAME, &mut out);
        }
    }
}

fn main() -> Result<()> {
    let top = TopCli::parse();
    let Some(command) = top.command else {
        return screenshot(top.shot);
    };
    match command {
        #[cfg(feature = "rec")]
        Command::Rec(rec_cli) => rec::run(rec_cli),
        #[cfg(any(unix, windows))]
        Command::Daemon(d) => match d.action {
            cli::DaemonAction::Start { verbose } => daemon::start(verbose),
            cli::DaemonAction::Serve {
                verbose,
                #[cfg(windows)]
                hidden,
            } => {
                #[cfg(windows)]
                if hidden {
                    daemon::autostart::hide_console();
                }
                daemon::server::run(verbose)
            }
            cli::DaemonAction::Stop => daemon::client::stop(),
            #[cfg(windows)]
            cli::DaemonAction::Install => daemon::autostart::install(),
            #[cfg(windows)]
            cli::DaemonAction::Uninstall => daemon::autostart::uninstall(),
        },
        Command::Displays => {
            log::init(0);
            let mut capturer = capture::new_for_platform()?;
            let outputs = capturer.ready_outputs();
            let stdout = std::io::stdout();
            let aligned = std::io::IsTerminal::is_terminal(&stdout);
            capture::write_display_list(&mut stdout.lock(), &outputs, aligned)?;
            Ok(())
        }
        Command::Completions { shell } => {
            emit_completions(shell);
            Ok(())
        }
        Command::Version => {
            cli::print_version();
            Ok(())
        }
        #[cfg(target_os = "linux")]
        Command::ClipboardServe => clipboard::serve(),
    }
}

fn screenshot(mut cli: Cli) -> Result<()> {
    log::init(cli.verbose);
    // require an explicit destination. a pipe/redirect on stdout counts,
    // a TTY does not. avoids dumping binary bytes into the user's prompt
    // and avoids magic-default file locations
    if cli.output.is_none()
        && !cli.clipboard
        && std::io::IsTerminal::is_terminal(&std::io::stdout())
    {
        bail!(
            "no output destination specified.\n  \
             use -o <file> to write a file, -o - to write to stdout, \
             -c to copy to the clipboard, or pipe stdout (e.g. `yip > foo.png`)."
        );
    }
    // screenshots are PNG, full stop; other formats are a pipe away
    // (`yip -o - | magick - shot.avif`). error on extensions that would
    // silently get PNG bytes under a lying name
    if let Some(p) = cli.output_file_path()
        && let Some(ext) = p.extension().and_then(|e| e.to_str())
        && !ext.eq_ignore_ascii_case("png")
    {
        bail!(
            "yip writes PNG (.{ext} would lie about its contents). \
             for another format, pipe: `yip -o - | magick - shot.{ext}`"
        );
    }
    // expand strftime (`snap-%Y%m%d-%H%M%S.png`) and resolve to absolute
    // so the daemon (different cwd) finds the file
    if let Some(p) = cli.output_file_path() {
        cli.output = Some(cli::resolve_output_path(p)?);
    }
    // forward to a running daemon if one is up, else fall through to
    // in-process capture
    #[cfg(any(unix, windows))]
    if let Some(code) = daemon::client::try_dispatch(&cli)? {
        std::process::exit(code);
    }

    #[cfg(yip_prof)]
    let t_start = std::time::Instant::now();
    let mut capturer = capture::new_for_platform()?;
    #[cfg(yip_prof)]
    let t_connect = std::time::Instant::now();
    let outputs = capturer.ready_outputs();
    #[cfg(yip_prof)]
    let t_outputs = std::time::Instant::now();

    plan::normalize(&mut cli, &outputs)?;

    if tracing::enabled!(tracing::Level::DEBUG) {
        for o in &outputs {
            tracing::debug!(
                id = o.id,
                name = ?o.name,
                logical_pos = format!("({},{})", o.logical_x, o.logical_y),
                logical_size = format!("{}x{}", o.logical_width, o.logical_height),
                "output",
            );
        }
    }

    // resolve the whole routing decision once; the plan is the single
    // source of truth for both the prewarm-skip below and produce()'s
    // dispatch. the only error source is `-d` resolution
    let plan = plan::plan(&cli, &outputs)?;

    // start wgpu prewarm only when the plan needs the stitch pipeline
    // (everything except the single-output shm fast path).
    //
    // don't kick prewarm off earlier (parallel with the capture-backend
    // connect) and drop the handle on the fast path: the prewarm thread
    // initializes the gpu driver, and on NVIDIA the driver's process-exit
    // cleanup blocks waiting for an in-flight init thread to finish,
    // hanging the process indefinitely. see [[nvidia-prewarm-hang]]
    let prewarm = plan
        .needs_wgpu()
        .then(|| gpu::start_prewarm(plan.needs_picker()));
    // prewarm runs on its own thread; overlap the capture with it. no-op on
    // wayland (its capture needs the warmed gpu), a background DDA grab on windows
    if prewarm.is_some() {
        capturer.start_background_capture(&outputs, cli.include_cursor);
    }
    let warmed = prewarm.map(gpu::Prewarm::wait).transpose()?;
    #[cfg(yip_prof)]
    let t_prewarm = std::time::Instant::now();
    let dest = Destination::from_cli(&cli);

    // streaming PNG sink when the destination is a file/stdout and no
    // clipboard: mtpng encodes one tile-row strip at a time off the gpu,
    // skipping the full-rgba allocation. the clipboard needs raw rgba,
    // so -c takes the buffering sink and encodes afterward
    let stream_png = !cli.clipboard && dest.is_some();
    // both sinks share `Box<dyn Write>` as the writer type so the buffer
    // path (which never touches the writer) still gives `produce` a concrete
    // type to monomorphize against
    let sink: pipeline::OutputSink<Box<dyn std::io::Write>> = if stream_png {
        pipeline::OutputSink::StreamPng {
            writer: dest
                .as_ref()
                .expect("stream_png implies a destination")
                .open()?,
            compression: cli.compression,
        }
    } else {
        pipeline::OutputSink::Buffer
    };
    let produced = pipeline::produce(
        &cli,
        capturer.as_mut(),
        warmed.as_ref(),
        &outputs,
        plan,
        sink,
    )?;
    // picker cancellation: exit 1, matching the daemon path
    let Some(produced) = produced else {
        std::process::exit(1);
    };
    #[cfg(yip_prof)]
    let t_capture = std::time::Instant::now();

    let (width, height) = produced.dims();
    if let pipeline::Produced::Picture(picture) = &produced {
        // buffered sink: encode now (the streaming sink already wrote PNG to
        // its writer inside produce). 256 KiB matches Destination::open;
        // mtpng's strip writes are larger than the std 8 KiB default
        let stdout = std::io::stdout();
        write_outputs(
            picture,
            dest.as_ref(),
            cli.compression,
            std::io::BufWriter::with_capacity(256 * 1024, stdout.lock()),
        )?;
        if cli.clipboard {
            clipboard::copy(picture)?;
        }
    }
    #[cfg(yip_prof)]
    {
        let t_end = std::time::Instant::now();
        eprintln!(
            "[prof] path=oneshot connect={:.2} outputs={:.2} prewarm={:.2} capture={:.2} finish={:.2} total={:.2}",
            prof::ms(t_start, t_connect),
            prof::ms(t_connect, t_outputs),
            prof::ms(t_outputs, t_prewarm),
            prof::ms(t_prewarm, t_capture),
            prof::ms(t_capture, t_end),
            prof::ms(t_start, t_end),
        );
    }
    eprintln!(
        "{}",
        output_summary(width, height, dest.as_ref(), cli.clipboard)
    );
    Ok(())
}
