use std::path::{Path, PathBuf};

use anyhow::Result;
use clap::Parser;
use postcard_schema::Schema;
use serde::{Deserialize, Serialize};

use yip_capture::{CoordinateSpace, DisplaySelector, OutputInfo, Region};
use yip_render::output::{Destination, STDOUT_SENTINEL};
use yip_render::png::Compression;

/// figlet rendered on the tty `--version` path. no trailing newline so
/// the version number can be appended to the last line at print time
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

/// `yip version` and `yip --version`. tty: figlet with the version number
/// on the last line and a random italic tagline below. non-tty: the bare
/// `<name> <version>` for piped/scripted callers. TopCli declares the
/// flag itself instead of clap's built-in one for this layout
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
  println!(
    "{FIGLET}       {}\n\n\x1b[3m{tagline}\x1b[0m",
    env!("CARGO_PKG_VERSION"),
  );
}

/// the screenshot flag set. flattened into the top-level parser in
/// main.rs next to the subcommands; deriving Parser (not just Args)
/// keeps `Cli::for_test` and the daemon IPC round-trip self-contained
#[derive(Parser, Debug, Clone, Serialize, Deserialize, Schema)]
pub(crate) struct Cli {
  /// capture an explicit region in logical (slurp) coords: "x,y wxh"
  ///
  /// drop-in for `yip -r "$(slurp)"`. origin (0,0) is the primary
  /// display's top-left; negative x/y reach into displays positioned
  /// left/above; the rect may span multiple displays. use -i to pick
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
  /// each captured pixel is one pixel of the saved PNG, so e.g.
  /// `-R "0,0 3840x2160"` on a 4k panel captures the whole panel at
  /// native resolution regardless of the compositor's scale factor.
  /// use -I to pick interactively with a physical-coord tooltip.
  /// incompatible with -r, -i, -I, -D, -d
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
  /// follows the monitor under the cursor, click commits the full
  /// display. incompatible with -r, -R, -i, -I, -d
  #[arg(
        short = 'D', long = "interactive-display",
        conflicts_with_all = [
            "region", "region_physical", "display",
            "interactive_logical", "interactive_physical",
        ],
    )]
  pub interactive_display: bool,

  /// capture one display by index or name; omit for all displays stitched
  ///
  /// numeric value is a 0-based index (`-d 0`, `-d 1`). non-numeric
  /// value is matched against the display's name (`-d DP-1`, `-d eDP-1`).
  /// run `yip displays` to see what's available
  #[arg(short, long, value_name = "INDEX|NAME")]
  pub display: Option<DisplaySelector>,

  /// output file (`-` for stdout, strftime expanded)
  ///
  /// omit when piping stdout (`yip > foo.png`, `yip | wl-copy
  /// --type image/png`). at least one of -o, -c, or a piped/redirected
  /// stdout must be present -- running with no destination at an
  /// interactive terminal is an error. strftime codes are expanded
  /// against local time: `-o snap-%Y%m%d-%H%M%S.png` ->
  /// `snap-20260515-143208.png`. write `%%` for a literal `%`. (avoid
  /// `%Q` and `%D` in path components -- they can contain `/` and
  /// split your path.) summary always goes to stderr
  #[arg(short, long)]
  pub output: Option<PathBuf>,

  /// copy the captured image to the system clipboard
  ///
  /// a small detached helper process serves the image until the next
  /// copy replaces it, so the clipboard survives yip exiting. combine
  /// with -o (or `-o -`) to also write a file or pipe to stdout
  #[arg(short, long)]
  pub clipboard: bool,

  /// composite the OS cursor onto the captured frame
  ///
  /// off by default; the picker draws its own UI and the OS cursor is
  /// rarely what you want in a screenshot. uses the capture protocol's
  /// cursor option (`paint_cursors` on ext-image-copy-capture-v1,
  /// `overlay_cursor` on hyprland-toplevel-export-v1, `include-cursor` on
  /// KWin's ScreenShot2); windows composites it via GetCursorInfo +
  /// DrawIconEx after the DDA grab
  #[arg(long, visible_alias = "cursor")]
  pub include_cursor: bool,

  /// PNG compression level
  ///
  /// mtpng wraps zlib at levels 1 / 6 / 9 respectively; intermediate
  /// zlib levels would produce identical output to one of these
  /// three, so we expose only the buckets that matter. default
  /// `fast` is yip's "hotkey screenshot" identity -- screenshots
  /// aren't archival, encode latency matters more
  #[arg(short = 'l', long = "compression", default_value_t = Compression::Fast, value_enum)]
  pub compression: Compression,

  /// verbosity: -v info, -vv debug, -vvv trace (default warn)
  ///
  /// `RUST_LOG` overrides this when set, e.g.
  /// `RUST_LOG=yip_capture=trace` for per-crate filtering. a capture
  /// with -v runs in-process even when a daemon is up, so its logs go to
  /// this process's stderr
  #[arg(short = 'v', long = "verbose", action = clap::ArgAction::Count)]
  pub verbose: u8,

  /// coordinate space the user asked for on the picker flag. populated
  /// by `plan::normalize` after outputs are known, so the picker tooltip
  /// reports numbers in the user's chosen space. not a clap arg
  #[arg(skip)]
  pub picker_space: CoordinateSpace,
}

/// `yip daemon <action>`: start/stop the server, or (windows) manage the
/// logon autostart. bare `yip daemon` prints the action list
#[cfg(any(unix, windows))]
#[derive(Parser, Debug)]
#[command(arg_required_else_help = true)]
pub(crate) struct DaemonCli {
  #[command(subcommand)]
  pub action: DaemonAction,
}

/// daemon actions:
///
/// - `start`, `stop` and `status` control the daemon
/// - `serve` is the server loop `start` launches (hidden)
/// - `install` and `uninstall` manage the windows-only logon autostart
#[cfg(any(unix, windows))]
#[derive(clap::Subcommand, Debug)]
pub(crate) enum DaemonAction {
  /// start the daemon (backgrounds it on windows, foreground on unix)
  ///
  /// the daemon holds the warmed capture backend + gpu state, so captures
  /// and hotkeys skip the cold-start prewarm
  Start {
    /// verbosity: -v info, -vv debug, -vvv trace (default warn)
    #[arg(short = 'v', long = "verbose", action = clap::ArgAction::Count)]
    verbose: u8,
  },
  /// internal: run the server loop in the foreground (what `start` launches)
  #[command(hide = true)]
  Serve {
    #[arg(short = 'v', long = "verbose", action = clap::ArgAction::Count)]
    verbose: u8,
    /// hide the console window; the logon autostart entry sets this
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

/// shell completion targets for `yip completions`. mirrors
/// `clap_complete::Shell` plus Nushell, which lives in its own crate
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
  /// resolve the flags into the effective output destination:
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

  /// the output path as a real filesystem destination, or `None` if the
  /// user picked stdout / clipboard-only
  pub(crate) fn output_file_path(&self) -> Option<&Path> {
    self
      .output
      .as_deref()
      .filter(|p| p.as_os_str() != STDOUT_SENTINEL)
  }

  /// true when any interactive picker flag was passed (`-i`, `-I`,
  /// or `-D`). the planner dispatches on this
  pub(crate) const fn is_interactive(&self) -> bool {
    self.interactive_logical || self.interactive_physical || self.interactive_display
  }

  /// resolve `cli.display` (selector form) against the backend's
  /// `ready_outputs()` list, returning the 0-based index downstream
  /// pipeline code wants. errors when the user named an unknown
  /// display or passed an out-of-range index. `Ok(None)` for "no -d
  /// flag, capture all displays stitched"
  pub(crate) fn display_index(&self, outputs: &[OutputInfo]) -> Result<Option<usize>> {
    self
      .display
      .as_ref()
      .map(|sel| sel.resolve(outputs))
      .transpose()
  }

  /// baseline Cli for unit tests: whatever a bare invocation parses to.
  /// goes through clap so fixtures pick up new fields and their real
  /// defaults without repeating the field list
  #[cfg(test)]
  pub(crate) fn for_test() -> Self {
    Self::parse_from([env!("CARGO_PKG_NAME")])
  }
}
