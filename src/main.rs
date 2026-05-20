use anyhow::{Context, Result, bail};
use clap::Parser;

mod capture;
mod cli;
mod daemon;
mod gpu;
mod image;
mod picker;
mod pipeline;

/// program name. single source of truth: cargo's `[package].name`. used for
/// the unix socket name, window title / app_id, memfd label, and the prefix
/// on stderr / Response::err messages
pub const NAME: &str = env!("CARGO_PKG_NAME");

use cli::{Cli, RegionArg};
use image::{Destination, copy_to_clipboard, output_summary, write_outputs};

/// `-r` has `allow_hyphen_values = true` so `-r -500,0,1000,1000` (negative
/// coords) reaches `FromStr`. The downside: clap also greedily consumes the
/// next token as `-r`'s value when it's `-c`, `-d 0`, etc. A real region
/// value always contains commas (`x,y,w,h`), so if `-r` is followed by a
/// hyphen-prefixed token with no comma, it's another flag - inject an empty
/// value to keep `-r` bare (Pick mode) and leave the following flag intact.
fn bare_region_before_flag(argv: Vec<String>) -> Vec<String> {
    // common case: no -r/--region in argv. return untouched instead of
    // re-walking + re-allocating the whole arg vec
    if !argv.iter().any(|a| a == "-r" || a == "--region") {
        return argv;
    }
    let mut out = Vec::with_capacity(argv.len() + 1);
    let mut iter = argv.into_iter().peekable();
    while let Some(a) = iter.next() {
        let is_region_flag = a == "-r" || a == "--region";
        out.push(a);
        if is_region_flag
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
    // -d X and explicit -r are mutually exclusive. -d picks one display
    // outright. explicit -r picks an arbitrary rect in VD coords (already
    // says where to capture from). combining them is ambiguous, so reject
    if cli.display.is_some() && matches!(cli.region, Some(RegionArg::Explicit(_))) {
        bail!(
            "-d and explicit -r can't be combined - the region already \
             specifies what to capture (it can span any displays the rect \
             intersects). drop -d, or use -r without a value to pick interactively."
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

    let mut capturer = capture::new_for_platform()?;
    let outputs = capturer.ready_outputs();

    let debug = std::env::var_os("AWRF_DEBUG").is_some();
    if debug {
        for o in &outputs {
            eprintln!(
                "[diag] output id={} name={:?} logical_pos=({},{}) logical_size={}x{}",
                o.id, o.name, o.logical_x, o.logical_y, o.logical_width, o.logical_height,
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
    let stdout = std::io::stdout();
    // 256 KiB matches Destination::open / save_png. mtpng's strip writes
    // are larger than the std 8 KiB default
    write_outputs(
        &picture,
        dest.as_ref(),
        cli.compression,
        std::io::BufWriter::with_capacity(256 * 1024, stdout.lock()),
    )?;
    if cli.clipboard {
        copy_to_clipboard(&picture)?;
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
    fn leaves_negative_coords_alone() {
        // -r followed by -500,0,1000,1000 is a real region (contains commas);
        // the comma is the discriminator that says "this is a value, not a flag"
        let out = bare_region_before_flag(argv(&["awrf", "-r", "-500,0,1000,1000"]));
        assert_eq!(out, argv(&["awrf", "-r", "-500,0,1000,1000"]));
    }

    #[test]
    fn handles_long_form_region_flag() {
        let out = bare_region_before_flag(argv(&["awrf", "--region", "-c"]));
        assert_eq!(out, argv(&["awrf", "--region", "", "-c"]));
    }

    #[test]
    fn handles_r_at_end_of_argv() {
        // -r as the last arg has no follower; peek() returns None.
        // without this case a refactor to .next() would panic on real argvs
        let out = bare_region_before_flag(argv(&["awrf", "-r"]));
        assert_eq!(out, argv(&["awrf", "-r"]));
    }
}
