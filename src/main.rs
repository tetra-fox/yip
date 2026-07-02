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

use anyhow::{Context, Result, bail};
use clap::Parser;

mod capture;
mod cli;
mod daemon;
mod gpu;
mod image;
mod log;
mod picker;
mod pipeline;
mod plan;
mod prof;
mod stitch;

pub const NAME: &str = env!("CARGO_PKG_NAME");

use cli::{Cli, CompletionShell, Encoding};
use image::{Destination, EncodeSettings, copy_to_clipboard, output_summary, write_outputs};

fn emit_completions(shell: CompletionShell) {
    use clap::CommandFactory;
    use clap_complete::generate;
    let mut cmd = Cli::command();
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
    // pre-clap detection so the daemon subcommand doesn't have to coexist
    // with the top-level flag set in clap's grammar
    let argv: Vec<String> = std::env::args().collect();
    if argv.len() == 2 && argv[1] == "daemon" {
        return daemon::server::run();
    }
    // hidden helper `-c` spawns to keep the clipboard alive past exit;
    // reads its payload from stdin and serves until replaced
    #[cfg(target_os = "linux")]
    {
        if argv.len() == 2 && argv[1] == "clipboard-serve" {
            return image::clipboard_serve();
        }
    }

    let mut cli = Cli::parse_from(argv);
    if cli.version {
        cli::print_version();
        return Ok(());
    }
    if let Some(shell) = cli.completions {
        emit_completions(shell);
        return Ok(());
    }
    log::init(cli.verbose);
    // `--list-displays`: enumerate the backend's outputs and print them.
    // runs before prewarm / region normalize / strftime expansion
    if cli.list_displays {
        let mut capturer = capture::new_for_platform()?;
        let outputs = capturer.ready_outputs();
        let stdout = std::io::stdout();
        let aligned = std::io::IsTerminal::is_terminal(&stdout);
        capture::write_display_list(&mut stdout.lock(), &outputs, aligned)?;
        return Ok(());
    }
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
    // expand strftime in the output path (`snap-%Y%m%d-%H%M%S.png`) so
    // hotkey users get timestamped filenames without a shell wrapper. `%`
    // not followed by a valid spec -> jiff Err, surfaced instead of a
    // corrupted path
    if let Some(p) = cli.output_file_path() {
        let p_str = p.to_string_lossy();
        if p_str.contains('%') {
            let template = p_str.into_owned();
            let now = jiff::Zoned::now();
            let formatted = jiff::fmt::strtime::format(&template, &now)
                .with_context(|| format!("expanding strftime in output path {template:?}"))?;
            cli.output = Some(std::path::PathBuf::from(formatted));
        }
    }
    // resolve to absolute so the daemon (different cwd) finds the file
    if let Some(p) = cli.output_file_path() {
        cli.output = Some(std::path::absolute(p).context("resolving output path")?);
    }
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
    let prewarm = plan.needs_wgpu().then(gpu::start_prewarm);
    let warmed = prewarm.map(gpu::Prewarm::wait).transpose()?;
    #[cfg(yip_prof)]
    let t_prewarm = std::time::Instant::now();
    let dest = Destination::from_cli(&cli);
    let encode_settings = EncodeSettings::from_cli(&cli);

    // streaming PNG sink when the destination is a file/stdout, no
    // clipboard, PNG encoding: mtpng encodes one tile-row strip at a time
    // off the gpu, skipping the full-rgba allocation. everything else
    // (clipboard needs raw rgba; non-PNG encoders work on one buffer) takes
    // the buffering sink and encodes afterward
    let stream_png = !cli.clipboard && encode_settings.encoding == Encoding::Png && dest.is_some();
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
            encode_settings,
            std::io::BufWriter::with_capacity(256 * 1024, stdout.lock()),
        )?;
        if cli.clipboard {
            copy_to_clipboard(picture)?;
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
