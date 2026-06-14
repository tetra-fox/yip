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
mod prof;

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

    pipeline::normalize_region(&mut cli, &outputs)?;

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

    // start wgpu prewarm only when `produce_*` won't route to the shm
    // fast path (`-d N`, bare-on-single-monitor, `-r` matching or inside
    // one output).
    //
    // don't kick prewarm off earlier (parallel with the capture-backend
    // connect) and drop the handle on the fast path: the prewarm thread
    // initializes the gpu driver, and on NVIDIA the driver's process-exit
    // cleanup blocks waiting for an in-flight init thread to finish,
    // hanging the process indefinitely. see [[nvidia-prewarm-hang]].
    // single_output_path's only error source is `-d` resolution, which
    // needs_wgpu() gates out, so the `?` can't fire here
    let prewarm = (cli.needs_wgpu() && pipeline::single_output_path(&cli, &outputs)?.is_none())
        .then(gpu::start_prewarm);

    let warmed = match prewarm {
        Some(p) => Some(p.wait()?),
        None => None,
    };
    #[cfg(yip_prof)]
    let t_prewarm = std::time::Instant::now();
    let dest = Destination::from_cli(&cli);
    let encode_settings = EncodeSettings::from_cli(&cli);

    // streaming path: file or stdout, no clipboard, PNG-only. encodes
    // one tile-row strip at a time via mtpng. non-PNG encoders work on a
    // single in-memory buffer, so they take the buffered path
    if !cli.clipboard
        && encode_settings.encoding == Encoding::Png
        && let Some(d) = dest.as_ref()
    {
        let writer = d.open()?;
        let (w, h) = match pipeline::produce_streamed(
            &cli,
            capturer.as_mut(),
            warmed.as_ref(),
            &outputs,
            writer,
        )? {
            Some(dims) => dims,
            None => std::process::exit(1),
        };
        #[cfg(yip_prof)]
        {
            let t_end = std::time::Instant::now();
            eprintln!(
                "[prof] path=oneshot/stream connect={:.2} outputs={:.2} prewarm={:.2} work={:.2} total={:.2}",
                prof::ms(t_start, t_connect),
                prof::ms(t_connect, t_outputs),
                prof::ms(t_outputs, t_prewarm),
                prof::ms(t_prewarm, t_end),
                prof::ms(t_start, t_end),
            );
        }
        // summary to stderr keeps stdout clean for piping
        eprintln!("{}", output_summary(w, h, Some(d), false));
        return Ok(());
    }

    // buffered path: clipboard needs raw rgba in memory
    let picture =
        match pipeline::produce_picture(&cli, capturer.as_mut(), warmed.as_ref(), &outputs)? {
            Some(p) => p,
            None => std::process::exit(1),
        };
    #[cfg(yip_prof)]
    let t_capture = std::time::Instant::now();
    let stdout = std::io::stdout();
    // 256 KiB matches Destination::open / save_png; mtpng's strip writes
    // are larger than the std 8 KiB default
    write_outputs(
        &picture,
        dest.as_ref(),
        encode_settings,
        std::io::BufWriter::with_capacity(256 * 1024, stdout.lock()),
    )?;
    #[cfg(yip_prof)]
    let t_encode = std::time::Instant::now();
    if cli.clipboard {
        copy_to_clipboard(&picture)?;
    }
    #[cfg(yip_prof)]
    {
        let t_end = std::time::Instant::now();
        eprintln!(
            "[prof] path=oneshot/buf connect={:.2} outputs={:.2} prewarm={:.2} capture={:.2} encode={:.2} clipboard={:.2} total={:.2}",
            prof::ms(t_start, t_connect),
            prof::ms(t_connect, t_outputs),
            prof::ms(t_outputs, t_prewarm),
            prof::ms(t_prewarm, t_capture),
            prof::ms(t_capture, t_encode),
            prof::ms(t_encode, t_end),
            prof::ms(t_start, t_end),
        );
    }
    eprintln!(
        "{}",
        output_summary(picture.width, picture.height, dest.as_ref(), cli.clipboard)
    );
    Ok(())
}
