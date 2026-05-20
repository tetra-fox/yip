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

/// program name. single source of truth: cargo's `[package].name`. used for
/// the unix socket name, window title / app_id, memfd label, and the prefix
/// on stderr / Response::err messages
pub const NAME: &str = env!("CARGO_PKG_NAME");

use cli::{Cli, RegionArg};
use image::{Destination, copy_to_clipboard, output_summary, write_outputs};

/// `-r` / `-R` have `allow_hyphen_values = true` so quoted negative-origin
/// values like `-r "-500,0 1000x1000"` reach `FromStr`. the downside: clap
/// also greedily consumes the next token as the flag's value when it's
/// `-c`, `-d 0`, etc. a real region value always contains a comma (`x,y
/// wxh`), so if `-r` / `-R` is followed by a hyphen-prefixed token with
/// no comma, it's another flag - inject an empty value to keep the
/// region flag bare (Pick mode) and leave the following flag intact.
fn bare_region_before_flag(argv: Vec<String>) -> Vec<String> {
    let is_region_flag = |a: &str| matches!(a, "-r" | "--region" | "-R" | "--region-physical");
    if !argv.iter().any(|a| is_region_flag(a)) {
        return argv;
    }
    let mut out = Vec::with_capacity(argv.len() + 1);
    let mut iter = argv.into_iter().peekable();
    while let Some(a) = iter.next() {
        let needs_inject = is_region_flag(&a);
        out.push(a);
        if needs_inject
            && let Some(next) = iter.peek()
            && next.starts_with('-')
            && !next.contains(',')
        {
            out.push(String::new());
        }
    }
    out
}

fn main() -> Result<()> {
    // pre-clap detection so the daemon subcommand doesn't have to coexist with
    // the top-level `-r` / `-d` / `-o` flag set in clap's grammar
    let argv: Vec<String> = std::env::args().collect();
    if argv.len() == 2 && argv[1] == "daemon" {
        return daemon::server::run();
    }

    let argv = bare_region_before_flag(argv);
    let mut cli = Cli::parse_from(argv);
    log::init(cli.verbose);
    // -d X and an explicit region (-r or -R) are mutually exclusive. -d
    // picks one display outright; an explicit region already specifies
    // where to capture (it can span any displays the rect intersects).
    // combining them is ambiguous, so reject. picker mode (-r / -R bare)
    // is still allowed alongside -d -- it's the same "interactive" intent
    let has_explicit_region = matches!(cli.region, Some(RegionArg::Explicit(_)))
        || matches!(cli.region_physical, Some(RegionArg::Explicit(_)));
    if cli.display.is_some() && has_explicit_region {
        bail!(
            "-d and an explicit region (-r / -R) can't be combined - the \
             region already specifies what to capture. drop -d, or use \
             -r without a value to pick interactively."
        );
    }
    // require an explicit destination. a pipe/redirect on stdout counts (it
    // implies "send the bytes here"). a TTY does not. avoids both the
    // surprise of `awrf` dumping binary bytes into the user's prompt and
    // the mess of magic-default file locations littering the filesystem
    if cli.output.is_none()
        && !cli.clipboard
        && std::io::IsTerminal::is_terminal(&std::io::stdout())
    {
        bail!(
            "no output destination specified.\n  \
             use -o <file> to write a file, -o - to write to stdout, \
             -c to copy to the clipboard, or pipe stdout (e.g. `awrf > foo.png`)."
        );
    }
    // expand strftime in the output path (`snap-%Y%m%d-%H%M%S.png` etc) so
    // hotkey users can produce timestamped filenames without wrapping in a
    // shell. `%` not followed by a valid spec -> jiff returns Err, which we
    // surface so the user gets a clear message instead of a corrupted path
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

    #[cfg(awrf_prof)]
    let t_start = std::time::Instant::now();
    let mut capturer = capture::new_for_platform()?;
    #[cfg(awrf_prof)]
    let t_connect = std::time::Instant::now();
    let outputs = capturer.ready_outputs();
    #[cfg(awrf_prof)]
    let t_outputs = std::time::Instant::now();

    // resolve -r (logical) / -R (physical) into a single physical-space
    // region on `cli.region`. `cli.picker_space` also gets set so the
    // picker tooltip reports numbers in whichever space the user typed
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
    // fast path. covers `-d N`, bare-on-single-monitor, `-r`
    // rectangles that exactly match one output, and `-r` rectangles
    // fully inside one output (the cropped fast path).
    //
    // it's tempting to kick prewarm off earlier (parallel with the
    // capture-backend connect, ~10-30ms win) and drop the handle on
    // the fast path. don't: the prewarm thread initializes the gpu
    // driver, and on NVIDIA the driver's process-exit cleanup blocks
    // waiting for an in-flight init thread to finish, hanging the
    // process indefinitely. observed empirically 2026-05-19
    let prewarm = (cli.needs_wgpu() && pipeline::single_output_path(&cli, &outputs).is_none())
        .then(gpu::start_prewarm);

    let warmed = match prewarm {
        Some(p) => Some(p.wait()?),
        None => None,
    };
    #[cfg(awrf_prof)]
    let t_prewarm = std::time::Instant::now();
    let dest = Destination::from_cli(&cli);

    // streaming path: file or stdout, no clipboard. encodes one tile-row
    // strip at a time
    if !cli.clipboard
        && let Some(d) = dest.as_ref()
    {
        let writer = d.open()?;
        let (w, h) = match pipeline::produce_streamed(
            &cli,
            capturer.as_mut(),
            warmed.as_ref(),
            &outputs,
            None,
            writer,
        )? {
            Some(dims) => dims,
            None => std::process::exit(1),
        };
        #[cfg(awrf_prof)]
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
        // summary always goes to stderr -- keeps stdout clean for piping
        eprintln!("{}", output_summary(w, h, Some(d), false));
        return Ok(());
    }

    // buffered path: clipboard needs raw rgba in memory
    let picture = match pipeline::produce_picture(
        &cli,
        capturer.as_mut(),
        warmed.as_ref(),
        &outputs,
        None,
    )? {
        Some(p) => p,
        None => std::process::exit(1),
    };
    #[cfg(awrf_prof)]
    let t_capture = std::time::Instant::now();
    let stdout = std::io::stdout();
    // 256 KiB matches Destination::open / save_png. mtpng's strip writes
    // are larger than the std 8 KiB default
    write_outputs(
        &picture,
        dest.as_ref(),
        cli.compression,
        std::io::BufWriter::with_capacity(256 * 1024, stdout.lock()),
    )?;
    #[cfg(awrf_prof)]
    let t_encode = std::time::Instant::now();
    if cli.clipboard {
        copy_to_clipboard(&picture)?;
    }
    #[cfg(awrf_prof)]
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

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(args: &[&str]) -> Vec<String> {
        args.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn injects_empty_before_short_flag() {
        // `-r -c` (Pick mode + clipboard) needs an explicit empty value
        // so clap doesn't consume `-c` as `-r`'s value
        let out = bare_region_before_flag(argv(&["awrf", "-r", "-c"]));
        assert_eq!(out, argv(&["awrf", "-r", "", "-c"]));
    }

    #[test]
    fn injects_empty_before_short_flag_for_physical() {
        // same contract for `-R`
        let out = bare_region_before_flag(argv(&["awrf", "-R", "-c"]));
        assert_eq!(out, argv(&["awrf", "-R", "", "-c"]));
    }

    #[test]
    fn leaves_negative_coords_alone() {
        // a real region value contains a comma; that's the discriminator
        // that says "this is a value, not a flag". slurp-format negative
        // origins still satisfy the predicate
        let out = bare_region_before_flag(argv(&["awrf", "-r", "-500,0 1000x1000"]));
        assert_eq!(out, argv(&["awrf", "-r", "-500,0 1000x1000"]));
    }

    #[test]
    fn handles_long_form_region_flag() {
        let out = bare_region_before_flag(argv(&["awrf", "--region", "-c"]));
        assert_eq!(out, argv(&["awrf", "--region", "", "-c"]));
        let out = bare_region_before_flag(argv(&["awrf", "--region-physical", "-c"]));
        assert_eq!(out, argv(&["awrf", "--region-physical", "", "-c"]));
    }

    #[test]
    fn handles_r_at_end_of_argv() {
        // -r as the last arg has no follower; peek() returns None.
        // without this case a refactor to .next() would panic on real argvs
        let out = bare_region_before_flag(argv(&["awrf", "-r"]));
        assert_eq!(out, argv(&["awrf", "-r"]));
        let out = bare_region_before_flag(argv(&["awrf", "-R"]));
        assert_eq!(out, argv(&["awrf", "-R"]));
    }
}
