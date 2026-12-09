//! the yip command: screenshots, `yip rec` and the warm capture daemon

use std::process::ExitCode;

use anyhow::{Result, bail};
use clap::{Parser, Subcommand};

mod cli;
mod clipboard;
#[cfg(any(unix, windows))]
mod daemon;
// global hotkeys are registered by the daemon. the module has a backend only
// where the OS allows a client to grab keys (windows), none on wayland. the
// bindings are read only by a backend, so they go unread where there is none
#[cfg(any(unix, windows))]
#[cfg_attr(not(windows), allow(dead_code))]
mod hotkey;
mod log;
mod pipeline;
mod plan;

use yip_capture::NAME;

use cli::{Cli, CompletionShell};
use yip_render::output::{Destination, output_summary, write_outputs};

/// the whole command-line grammar
///
/// bare `yip [flags]` screenshots, everything else is a subcommand.
/// screenshot flags and subcommands are mutually exclusive so `yip -c
/// rec` errors instead of silently screenshotting
#[derive(Parser)]
#[command(
    name = env!("CARGO_PKG_NAME"),
    about,
    // the doc comment above is for readers of this code. without this its
    // detail paragraph would become the --help text
    long_about = None,
    args_conflicts_with_subcommands = true,
)]
// advertise the daemon subcommand only where a transport exists
#[cfg_attr(any(unix, windows), command(after_help = concat!(
    "run `", env!("CARGO_PKG_NAME"),
    " daemon start` to keep the capture backend and gpu warm between captures, \
     so later captures skip the cold start"
)))]
struct TopCli {
  #[command(subcommand)]
  command: Option<Command>,
  /// print version info, same as `yip version`
  #[arg(short = 'V', long, exclusive = true)]
  version: bool,
  #[command(flatten)]
  shot: Cli,
}

#[derive(Subcommand)]
enum Command {
  /// record a region or display to an H.265 MP4
  #[cfg(feature = "rec")]
  Rec(yip_rec::RecCli),
  /// manage the daemon that keeps the capture backend and gpu warm
  #[cfg(any(unix, windows))]
  Daemon(cli::DaemonCli),
  /// list available displays (index, name, geometry, scale)
  ///
  /// the names are stable per session and what `-d` accepts: `wl_output`
  /// names like `DP-1` on wayland, GDI device names like `\\.\DISPLAY1`
  /// on windows
  Displays,
  /// print a shell completion script to stdout
  ///
  /// example: `yip completions zsh > ~/.zfunc/_yip`
  Completions {
    #[arg(value_enum)]
    shell: CompletionShell,
  },
  /// print version info
  ///
  /// a terminal gets a figlet banner with a random italic tagline. piped
  /// or redirected output gets the bare `yip <version>`
  Version,
  /// internal: serve a clipboard payload from stdin until replaced
  ///
  /// spawned by `-c`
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

fn main() -> ExitCode {
  // one error format for every path, matching the daemon's responses
  match run() {
    Ok(code) => code,
    Err(e) => {
      eprintln!("{NAME}: {e:#}");
      ExitCode::FAILURE
    }
  }
}

fn run() -> Result<ExitCode> {
  let top = TopCli::parse();
  if top.version {
    cli::print_version();
    return Ok(ExitCode::SUCCESS);
  }
  let Some(command) = top.command else {
    return screenshot(top.shot);
  };
  let done = match command {
    #[cfg(feature = "rec")]
    Command::Rec(rec_cli) => {
      log::init(rec_cli.verbose);
      yip_rec::run(rec_cli)
    }
    #[cfg(any(unix, windows))]
    Command::Daemon(d) => {
      // a daemon's -v sets only its own logs. a client given -v skips the
      // daemon and logs in-process
      log::init(d.action.verbosity());
      match d.action {
        cli::DaemonAction::Start { .. } => daemon::start(),
        cli::DaemonAction::Serve {
          #[cfg(windows)]
          hidden,
          ..
        } => {
          #[cfg(windows)]
          if hidden {
            daemon::autostart::hide_console();
          }
          daemon::server::run()
        }
        cli::DaemonAction::Stop => return daemon::client::stop(),
        cli::DaemonAction::Status => {
          return Ok(if daemon::client::status() {
            ExitCode::SUCCESS
          } else {
            ExitCode::FAILURE
          });
        }
        #[cfg(windows)]
        cli::DaemonAction::Install => daemon::autostart::install(),
        #[cfg(windows)]
        cli::DaemonAction::Uninstall => daemon::autostart::uninstall(),
      }
    }
    Command::Displays => {
      log::init(0);
      let mut capturer = yip_capture::new_for_platform()?;
      let outputs = capturer.ready_outputs()?;
      let stdout = std::io::stdout();
      let aligned = std::io::IsTerminal::is_terminal(&stdout);
      yip_capture::write_display_list(&mut stdout.lock(), &outputs, aligned)?;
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
  };
  done.map(|()| ExitCode::SUCCESS)
}

/// what the one-shot holds once the capture is done
enum Finished {
  /// the PNG sink wrote the image, still to be committed
  Encoded(pipeline::Encoded),
  /// rgba still to encode and hand to the clipboard
  Buffered(yip_capture::Picture),
}

fn screenshot(mut cli: Cli) -> Result<ExitCode> {
  log::init(cli.verbose);
  // require an explicit destination. a pipe/redirect on stdout counts,
  // a TTY does not. avoids dumping binary bytes into the user's prompt
  // and avoids magic-default file locations
  if cli.output.is_none() && !cli.clipboard && std::io::IsTerminal::is_terminal(&std::io::stdout())
  {
    bail!(
      "no output destination: pass -o <file>, -o - for stdout or -c for the clipboard, \
       or pipe stdout (`{NAME} > shot.png`)"
    );
  }
  // screenshots are PNG, full stop. other formats are a pipe away
  // (`yip -o - | magick - shot.avif`). error on extensions that would
  // silently get PNG bytes under a lying name
  if let Some(p) = cli.output_file_path()
    && let Some(ext) = p.extension().and_then(|e| e.to_str())
    && !ext.eq_ignore_ascii_case("png")
  {
    bail!(
      "\"{}\": output is always PNG. for .{ext}, pipe: `{NAME} -o - | magick - shot.{ext}`",
      p.display()
    );
  }
  // expand strftime (`snap-%Y%m%d-%H%M%S.png`) and resolve to absolute
  // so the daemon (different cwd) finds the file
  if let Some(p) = cli.output_file_path() {
    cli.output = Some(yip_render::output::resolve_output_path(p)?);
  }
  // forward to a running daemon if one is up, else fall through to
  // in-process capture. a daemon logs to its own stderr at its own level,
  // so -v runs in-process, where the logs go to this process's stderr
  #[cfg(any(unix, windows))]
  if cli.verbose == 0
    && let Some(code) = daemon::client::try_dispatch(&cli)?
  {
    return Ok(code);
  }

  // the phase spans' close events carry their timings, printed at -vv
  let screenshot_span = tracing::debug_span!("screenshot").entered();
  let mut capturer = tracing::debug_span!("connect").in_scope(yip_capture::new_for_platform)?;
  let outputs = tracing::debug_span!("outputs").in_scope(|| capturer.ready_outputs())?;

  // resolve the whole routing decision once. the plan is the single
  // source of truth for both the prewarm-skip below and produce()'s
  // dispatch
  let plan = tracing::debug_span!("plan").in_scope(|| {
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
    plan::plan(&cli, &outputs)
  })?;

  // prewarm starts after planning, and only when the plan needs wgpu. a
  // prewarm thread still initializing the driver at exit hangs the process
  // on NVIDIA
  let warmed = tracing::debug_span!("prewarm").in_scope(|| {
    let prewarm = plan
      .needs_wgpu()
      .then(|| yip_render::gpu::start_prewarm(plan.needs_picker()));
    // prewarm runs on its own thread, so overlap the capture with it. no-op on
    // wayland (its capture needs the warmed gpu), a background DDA grab on windows
    if prewarm.is_some() {
      capturer.start_background_capture(&outputs, cli.include_cursor);
    }
    prewarm.map(yip_render::gpu::Prewarm::wait).transpose()
  })?;
  let dest = cli.destination();

  // streaming PNG sink when the destination is a file/stdout and no
  // clipboard: mtpng encodes one tile-row strip at a time off the gpu,
  // skipping the full-rgba allocation. the clipboard needs raw rgba,
  // so -c takes the buffering sink and encodes afterward
  let finished = tracing::debug_span!("capture").in_scope(|| -> Result<_> {
    Ok(match dest.as_ref() {
      Some(dest) if !cli.clipboard => pipeline::produce(
        &cli,
        capturer.as_mut(),
        warmed.as_ref(),
        &outputs,
        plan,
        pipeline::PngSink {
          dest,
          compression: cli.compression,
        },
      )?
      .map(Finished::Encoded),
      _ => pipeline::produce(
        &cli,
        capturer.as_mut(),
        warmed.as_ref(),
        &outputs,
        plan,
        pipeline::BufferSink,
      )?
      .map(Finished::Buffered),
    })
  })?;
  // picker cancellation: exit 1, matching the daemon path
  let Some(finished) = finished else {
    return Ok(ExitCode::FAILURE);
  };

  let (width, height) = tracing::debug_span!("finish").in_scope(|| -> Result<_> {
    Ok(match finished {
      Finished::Encoded(encoded) => {
        encoded.file.commit()?;
        (encoded.width, encoded.height)
      }
      Finished::Buffered(picture) => {
        write_outputs(
          &picture,
          dest.as_ref(),
          cli.compression,
          Destination::Stdout.open()?,
        )?;
        if cli.clipboard {
          clipboard::copy(&picture)?;
        }
        (picture.width, picture.height)
      }
    })
  })?;
  // the summary line is cli output, not part of the timed work
  drop(screenshot_span);
  eprintln!(
    "{}",
    output_summary(width, height, dest.as_ref(), cli.clipboard)
  );
  Ok(ExitCode::SUCCESS)
}

/// held by tests that spawn a process and by tests that need a lock file
/// free the moment they drop it
///
/// a child between fork and exec holds a copy of every fd, so its flock too
#[cfg(all(test, unix))]
fn fork_guard() -> std::sync::MutexGuard<'static, ()> {
  static FORKS: std::sync::Mutex<()> = std::sync::Mutex::new(());
  // a test that panicked while holding it leaves nothing to repair
  FORKS
    .lock()
    .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
  use clap::Parser;

  use super::TopCli;

  fn parse(args: &[&str]) -> Result<TopCli, clap::Error> {
    TopCli::try_parse_from(std::iter::once(yip_capture::NAME).chain(args.iter().copied()))
  }

  #[test]
  fn d_accepts_name_form() {
    let top = parse(&["-d", "DP-1"]).unwrap();
    assert!(matches!(
      top.shot.display,
      Some(yip_capture::DisplaySelector::Name(ref n)) if n == "DP-1"
    ));
  }

  #[test]
  fn screenshot_flags_conflict_with_subcommands() {
    // otherwise `yip -o shot.png displays` lists displays and drops -o
    assert!(parse(&["-o", "shot.png", "displays"]).is_err());
  }

  #[test]
  fn version_flag_parses() {
    assert!(parse(&["--version"]).unwrap().version);
    assert!(parse(&["-V"]).unwrap().version);
  }
}
