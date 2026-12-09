use std::path::{Path, PathBuf};

use anyhow::Result;
use clap::Parser;
use postcard_schema::Schema;
use serde::{Deserialize, Serialize};

use yip_capture::{CoordinateSpace, DisplaySelector, OutputInfo, Region};
use yip_render::output::{Destination, STDOUT_SENTINEL};
use yip_render::png::Compression;

/// figlet banner for the tty `--version` path
///
/// no trailing newline so the version number can be appended to the last
/// line at print time
const FIGLET: &str = concat!(
  r"   __  __(_)___",
  "\n",
  r"  / / / / / __ \",
  "\n",
  r" / /_/ / / /_/ /",
  "\n",
  r" \__, /_/ .___/",
  "\n",
  r"/____/ /_/",
);

/// silly backronym taglines, one picked per --version invocation
const TAGLINES: &[&str] = &[
  "yo, image picture",
  "your images promptly",
  "yeah, instant pictures",
  "yip isn't printscreen",
  "yea, its prettyfast",
  "yeah its peam",
];

/// prints the `yip version` and `yip --version` output
///
/// tty: figlet with the version number on the last line and a random
/// italic tagline below. non-tty: the bare `<name> <version>` for
/// piped/scripted callers. TopCli declares the flag itself instead of
/// clap's built-in one for this layout
pub(crate) fn print_version() {
  let stdout = std::io::stdout();
  if !std::io::IsTerminal::is_terminal(&stdout) {
    println!("{} {}", env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION"));
    return;
  }
  // wall-clock nanos as the entropy source, to avoid pulling in rand
  let idx = std::time::SystemTime::now()
    .duration_since(std::time::UNIX_EPOCH)
    .map_or(0, |d| d.subsec_nanos() as usize)
    % TAGLINES.len();
  let tagline = TAGLINES[idx];
  let italic = clap::builder::styling::Style::new().italic();
  println!(
    "{FIGLET}       {}\n\n{italic}{tagline}{italic:#}",
    env!("CARGO_PKG_VERSION"),
  );
}

/// the screenshot flag set
///
/// flattened into the top-level parser in main.rs next to the
/// subcommands. deriving Parser (not just Args) keeps `Cli::for_test` and
/// the daemon IPC round-trip self-contained
#[derive(Parser, Debug, Clone, Serialize, Deserialize, Schema)]
pub(crate) struct Cli {
  /// capture an explicit region in logical (slurp) coords: "x,y wxh"
  ///
  /// drop-in for `yip -r "$(slurp)"`. origin (0,0) is the primary
  /// display's top-left. negative x/y reach into displays positioned left
  /// or above, and the rect may span multiple displays. use -i to pick
  /// interactively. incompatible with -R, -i, -I, -D, -d
  #[arg(
        short = 'r', long = "region",
        value_name = "X,Y WxH",
        // allow negative coords (`-r "-500,0 1000x1000"`) without clap
        // mistaking them for short flags
        allow_hyphen_values = true,
        conflicts_with_all = [
            "region_physical", "interactive_logical", "interactive_physical",
            "interactive_display", "display",
        ],
    )]
  pub region: Option<Region>,

  /// capture an explicit region in physical pixels: "x,y wxh"
  ///
  /// units are pixels at the desktop's highest scale. the saved PNG is at
  /// the highest scale among the monitors the region covers, so
  /// `-R "0,0 3840x2160"` on a lone 4k panel captures it at native
  /// resolution whatever its scale factor. use -I to pick interactively
  /// with a physical-pixels tooltip. incompatible with -r, -i, -I, -D, -d
  #[arg(
        short = 'R', long = "region-physical",
        value_name = "X,Y WxH",
        allow_hyphen_values = true,
        conflicts_with_all = [
            "interactive_logical", "interactive_physical",
            "interactive_display", "display",
        ],
    )]
  pub region_physical: Option<Region>,

  /// pick a region interactively (tooltip in logical coords)
  ///
  /// drag a box, or press space to toggle window mode and click a
  /// window. incompatible with -r, -R, -I, -D, -d
  #[arg(
        short = 'i', long = "interactive",
        conflicts_with_all = ["interactive_physical", "interactive_display", "display"],
    )]
  pub interactive_logical: bool,

  /// pick a region interactively (tooltip in physical pixels)
  ///
  /// same picker UI as -i. incompatible with -r, -R, -i, -D, -d
  #[arg(
        short = 'I', long = "interactive-physical",
        conflicts_with_all = ["display", "interactive_display"],
    )]
  pub interactive_physical: bool,

  /// pick a display interactively
  ///
  /// opens the picker in display-snap mode: the highlighted rect
  /// follows the display under the cursor, click commits the full
  /// display. incompatible with -r, -R, -i, -I, -d
  #[arg(
        short = 'D', long = "interactive-display",
        conflicts_with_all = [
            "region", "region_physical", "display",
            "interactive_logical", "interactive_physical",
        ],
    )]
  pub interactive_display: bool,

  /// capture one display by index or name (default: all, stitched)
  ///
  /// a number is a 0-based index (`-d 0`), anything else a display name
  /// (`-d DP-1`). `yip displays` lists them
  #[arg(short, long, value_name = "INDEX|NAME")]
  pub display: Option<DisplaySelector>,

  /// write to this file (`-` for stdout, strftime expanded)
  ///
  /// omit when stdout is piped or redirected (`yip > shot.png`, `yip |
  /// wl-copy --type image/png`). with no -o, no -c and stdout at a
  /// terminal, yip exits with an error. strftime codes expand against
  /// local time: `-o snap-%Y%m%d-%H%M%S.png` -> `snap-20260515-143208.png`.
  /// `%%` is a literal `%`. `%Q` and `%D` can expand to text containing
  /// `/`, which splits the path. the summary line goes to stderr
  #[arg(short, long)]
  pub output: Option<PathBuf>,

  /// copy the captured image to the system clipboard
  ///
  /// on linux a small detached helper process serves the image until the
  /// next copy replaces it, so the clipboard survives yip exiting. combine
  /// with -o (or `-o -`) to also write a file or pipe to stdout
  #[arg(short, long)]
  pub clipboard: bool,

  /// composite the OS cursor onto the captured frame
  ///
  /// off by default. the picker draws its own UI, and a screenshot rarely
  /// needs the OS cursor. uses the capture protocol's cursor option
  /// (`paint_cursors` on ext-image-copy-capture-v1, `overlay_cursor` on
  /// hyprland-toplevel-export-v1, `include-cursor` on KWin's ScreenShot2).
  /// windows composites it via GetCursorInfo + DrawIconEx after the DDA grab
  #[arg(long, visible_alias = "cursor")]
  pub include_cursor: bool,

  /// set the PNG compression level
  ///
  /// fast, default and high are mtpng's three levels, zlib 1, 6 and 9.
  /// `fast` is the default because screenshots aren't archival and encode
  /// latency matters more than file size
  #[arg(short = 'l', long = "compression", default_value_t = Compression::Fast, value_enum)]
  pub compression: Compression,

  /// log more (-v info, -vv debug, -vvv trace, default warn)
  ///
  /// -vv also prints how long each capture phase took, as `close` lines
  /// with `time.busy`. `RUST_LOG` overrides this when set, e.g.
  /// `RUST_LOG=yip_capture=trace` for per-crate filtering. a capture
  /// with -v runs in-process even when a daemon is up, so its logs go to
  /// this process's stderr
  #[arg(short = 'v', long = "verbose", action = clap::ArgAction::Count)]
  pub verbose: u8,

  /// coordinate space the picker flag asked for
  ///
  /// populated by `plan::normalize` after outputs are known, so the
  /// picker tooltip reports numbers in the user's chosen space. not a
  /// clap arg
  #[arg(skip)]
  pub picker_space: CoordinateSpace,
}

/// arguments of `yip daemon <action>`
///
/// start/stop the server, or (windows) manage the logon autostart. bare
/// `yip daemon` prints the action list
#[cfg(any(unix, windows))]
#[derive(Parser, Debug)]
#[command(arg_required_else_help = true)]
pub(crate) struct DaemonCli {
  #[command(subcommand)]
  pub action: DaemonAction,
}

#[cfg(any(unix, windows))]
#[derive(clap::Subcommand, Debug)]
pub(crate) enum DaemonAction {
  /// start the daemon (in the background on windows, the foreground on unix)
  ///
  /// captures and hotkeys reuse its warm capture backend and gpu, skipping
  /// the cold start. it serves one request at a time: while a picker is
  /// open, other captures and `daemon stop` wait for it to close
  Start {
    /// log more (-v info, -vv debug, -vvv trace, default warn)
    ///
    /// on unix, where the daemon runs in the foreground, -vv also prints how
    /// long each request phase took, as `close` lines with `time.busy`. on
    /// windows it logs only the launch
    #[arg(short = 'v', long = "verbose", action = clap::ArgAction::Count)]
    verbose: u8,
  },
  /// internal: run the server loop in the foreground (what `start` launches)
  #[command(hide = true)]
  Serve {
    #[arg(short = 'v', long = "verbose", action = clap::ArgAction::Count)]
    verbose: u8,
    /// hide the console window. the logon autostart entry sets this
    #[cfg(windows)]
    #[arg(long)]
    hidden: bool,
  },
  /// stop the running daemon
  Stop,
  /// show whether a daemon is running and where it listens
  ///
  /// exits 0 when a daemon accepts a connection, 1 otherwise
  Status,
  /// (windows) start the daemon now and register it to run at every logon
  #[cfg(windows)]
  Install,
  /// (windows) remove the logon autostart registration
  #[cfg(windows)]
  Uninstall,
}

#[cfg(any(unix, windows))]
impl DaemonAction {
  /// returns the `-v` count, 0 for an action without the flag
  pub(crate) const fn verbosity(&self) -> u8 {
    match self {
      Self::Start { verbose } | Self::Serve { verbose, .. } => *verbose,
      Self::Stop | Self::Status => 0,
      #[cfg(windows)]
      Self::Install | Self::Uninstall => 0,
    }
  }
}

/// shell completion targets for `yip completions`
///
/// mirrors `clap_complete::Shell` plus Nushell, which lives in its own
/// crate
#[derive(Copy, Clone, Debug, clap::ValueEnum)]
pub(crate) enum CompletionShell {
  Bash,
  Elvish,
  Fish,
  Nushell,
  Powershell,
  Zsh,
}

impl Cli {
  /// resolves the flags into the output destination
  ///
  /// - `yip`             -> stdout (default, pipes-friendly)
  /// - `yip -o -`        -> stdout (explicit)
  /// - `yip -o foo.png`  -> file
  /// - `yip -c`          -> clipboard only (returns `None` here)
  /// - `yip -c -o -`     -> clipboard + stdout
  /// - `yip -c -o foo`   -> clipboard + file
  pub(crate) fn destination(&self) -> Option<Destination> {
    match (self.output.as_deref(), self.clipboard) {
      (Some(p), _) if p.as_os_str() == STDOUT_SENTINEL => Some(Destination::Stdout),
      (Some(p), _) => Some(Destination::File(p.to_path_buf())),
      (None, true) => None,
      (None, false) => Some(Destination::Stdout),
    }
  }

  /// returns the output path when it names a real file
  ///
  /// `None` if the user picked stdout / clipboard-only
  pub(crate) fn output_file_path(&self) -> Option<&Path> {
    self
      .output
      .as_deref()
      .filter(|p| p.as_os_str() != STDOUT_SENTINEL)
  }

  /// reports whether `-i`, `-I` or `-D` was passed
  ///
  /// the planner dispatches on this
  pub(crate) const fn is_interactive(&self) -> bool {
    self.interactive_logical || self.interactive_physical || self.interactive_display
  }

  /// resolves `-d` to an index into the backend's outputs
  ///
  /// resolves `cli.display` (selector form) against the backend's
  /// `ready_outputs()` list, returning the 0-based index downstream
  /// pipeline code wants. errors when the user named an unknown display
  /// or passed an out-of-range index. `Ok(None)` for "no -d flag, capture
  /// all displays stitched"
  pub(crate) fn display_index(&self, outputs: &[OutputInfo]) -> Result<Option<usize>> {
    self
      .display
      .as_ref()
      .map(|sel| sel.resolve(outputs))
      .transpose()
  }

  /// builds the Cli a bare invocation parses to, for tests
  ///
  /// goes through clap so fixtures pick up new fields and their real
  /// defaults without repeating the field list
  #[cfg(test)]
  pub(crate) fn for_test() -> Self {
    Self::parse_from([env!("CARGO_PKG_NAME")])
  }
}
