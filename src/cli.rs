use std::path::{Path, PathBuf};
use std::str::FromStr;

use anyhow::{Context, Result, anyhow, bail};
use clap::Parser;
use serde::{Deserialize, Serialize};

use crate::capture::OutputInfo;

/// `-o -` writes the PNG to stdout. used as a sentinel inside the path field
/// because clap's `-o <PATH>` arg is the natural place to express it
pub const STDOUT_SENTINEL: &str = "-";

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
];

/// custom `--version` handler. tty: figlet with the version number on
/// the last line and a random italic tagline below. non-tty: the bare
/// `<name> <version>` for piped/scripted callers. clap's built-in
/// `--version` is disabled in favor of this for layout control
pub fn print_version() {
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

#[derive(Parser, Debug, Clone, Serialize, Deserialize)]
#[command(
    // `about` defaults to CARGO_PKG_DESCRIPTION. clap's auto `--version`
    // is disabled in favor of the `version` field routed through
    // [`print_version`] for figlet layout control
    disable_version_flag = true,
    about,
    after_help = concat!(
        "Run `", env!("CARGO_PKG_NAME"),
        " daemon` to start a background server; subsequent invocations reuse \
         its capture-backend + warmed wgpu state for faster cold start."
    ),
)]
pub struct Cli {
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
    /// run `yip --list-displays` to see what's available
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
    /// `overlay_cursor` on hyprland-toplevel-export-v1)
    #[arg(long)]
    pub include_cursor: bool,

    /// PNG compression level
    ///
    /// mtpng wraps zlib at levels 1 / 6 / 9 respectively; intermediate
    /// zlib levels would produce identical output to one of these
    /// three, so we expose only the buckets that matter. default
    /// `fast` is yip's "hotkey screenshot" identity -- screenshots
    /// aren't archival, encode latency matters more. PNG-only; lossy
    /// formats use -q / --quality
    #[arg(short = 'l', long = "compression", default_value_t = Compression::Fast, value_enum)]
    pub compression: Compression,

    /// output image encoding
    ///
    /// defaults to PNG, with extension-based inference (`-o foo.jpg`
    /// -> jpeg, `.qoi` -> qoi, etc). pass this flag to override or
    /// when writing to stdout. supports: png, jpeg, pnm, qoi, webp,
    /// avif, jxl. PNG is unconditional; every other format requires
    /// its cargo feature. defaults turn everything on -- slim
    /// `--no-default-features` builds get PNG only, everything else
    /// errors at runtime
    #[arg(short = 'e', long = "encoding", value_enum)]
    pub encoding: Option<Encoding>,

    /// quality for lossy encoders (1-100, default 90)
    ///
    /// applies to jpeg, webp, avif, jxl. higher = better quality and
    /// larger files. lossless encoders (png, pnm, qoi) ignore this flag
    #[arg(short = 'q', long = "quality", value_parser = clap::value_parser!(u8).range(1..=100))]
    pub quality: Option<u8>,

    /// verbosity: -v info, -vv debug, -vvv trace (default warn)
    ///
    /// `RUST_LOG` overrides this when set, e.g.
    /// `RUST_LOG=yip::capture=trace` for per-module filtering
    #[arg(short = 'v', long = "verbose", action = clap::ArgAction::Count)]
    #[serde(default)]
    pub verbose: u8,

    /// print a shell completion script to stdout, then exit
    ///
    /// supports bash, elvish, fish, nushell, powershell, zsh. usage:
    /// `yip --completions zsh > ~/.zfunc/_yip`, etc. ignores all
    /// other args
    #[arg(long, value_name = "SHELL", value_enum, exclusive = true)]
    #[serde(skip)]
    pub completions: Option<CompletionShell>,

    /// list available displays (index, name, geometry, scale) and exit
    ///
    /// the names are stable per session and what `-d` accepts. backend-
    /// neutral -- wayland reports `wl_output` names like `DP-1`, the
    /// future Windows backend would report `\\.\DISPLAY1` or similar
    #[arg(long, exclusive = true)]
    #[serde(skip)]
    pub list_displays: bool,

    /// print version info and exit
    ///
    /// tty path renders a figlet banner with the version inline and a
    /// random italic tagline; piped/redirected stdout prints the bare
    /// `yip <version>` instead. clap's built-in version flag is
    /// disabled in favor of this so we can control the layout
    #[arg(short = 'V', long = "version", exclusive = true)]
    #[serde(skip)]
    pub version: bool,

    /// coordinate space the user asked for on the picker flag. populated
    /// by `plan::normalize` after outputs are known, so the picker tooltip
    /// reports numbers in the user's chosen space. not a clap arg;
    /// `#[serde(default)]` tolerates older daemon clients
    #[arg(skip)]
    #[serde(default)]
    pub picker_space: CoordinateSpace,
}

/// shell completion targets for `--completions`. mirrors
/// `clap_complete::Shell` plus Nushell, which lives in its own crate
#[derive(Copy, Clone, Debug, clap::ValueEnum)]
pub enum CompletionShell {
    Bash,
    Elvish,
    Fish,
    Nushell,
    Powershell,
    Zsh,
}

/// how the user named the display on `-d`: numeric goes to `Index`,
/// anything else to `Name`. resolved against `&[OutputInfo]` via
/// [`Cli::display_index`] after `ready_outputs()` returns
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum DisplaySelector {
    Index(usize),
    Name(String),
}

impl FromStr for DisplaySelector {
    type Err = String;
    fn from_str(s: &str) -> std::result::Result<Self, String> {
        if let Ok(n) = s.parse::<usize>() {
            Ok(Self::Index(n))
        } else {
            Ok(Self::Name(s.to_string()))
        }
    }
}

impl DisplaySelector {
    /// resolve against the backend's `ready_outputs()` list, returning
    /// the 0-based index downstream code wants. errors on an unknown
    /// name or out-of-range index. shared by the screenshot planner and
    /// the recording front-end
    pub fn resolve(&self, outputs: &[OutputInfo]) -> Result<usize> {
        match self {
            Self::Index(i) => {
                if *i >= outputs.len() {
                    bail!(
                        "display index {i} out of range: {} display(s) available. \
                         run `yip --list-displays` to see them",
                        outputs.len(),
                    );
                }
                Ok(*i)
            }
            Self::Name(name) => outputs
                .iter()
                .position(|o| o.name.as_deref() == Some(name.as_str()))
                .ok_or_else(|| {
                    anyhow!(
                        "no display named {name:?}. run `yip --list-displays` to \
                         see available displays"
                    )
                }),
        }
    }
}

/// supported output image encodings. PNG is the default and uses the
/// streaming mtpng path; the rest go through the buffered encoder
/// dispatch in [`crate::image`]. every variant is present regardless of
/// cargo features so the parser always accepts them; encoding without
/// the feature compiled in errors at runtime
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
pub enum Encoding {
    #[default]
    Png,
    Jpeg,
    Pnm,
    Qoi,
    Webp,
    Avif,
    Jxl,
}

impl Encoding {
    /// match a file extension (case-insensitive, no dot) to an encoding.
    /// returns `None` for unknown extensions; caller falls back to PNG
    pub fn from_extension(ext: &str) -> Option<Self> {
        match ext.to_ascii_lowercase().as_str() {
            "png" => Some(Self::Png),
            "jpg" | "jpeg" => Some(Self::Jpeg),
            "ppm" | "pnm" | "pgm" | "pbm" => Some(Self::Pnm),
            "qoi" => Some(Self::Qoi),
            "webp" => Some(Self::Webp),
            "avif" => Some(Self::Avif),
            "jxl" => Some(Self::Jxl),
            _ => None,
        }
    }
}

/// PNG compression level, exposing exactly the three buckets mtpng can
/// actually distinguish. names mirror mtpng's enum
#[derive(Copy, Clone, Debug, Default, Serialize, Deserialize, clap::ValueEnum)]
pub enum Compression {
    /// fastest encode, ~15% larger files than `default` (zlib level 1)
    #[default]
    Fast,
    /// zlib's default balance (level 6). ~3x slower encode than `fast`
    Default,
    /// smallest files, ~5-10x slower than `fast` (zlib level 9)
    High,
}

impl std::fmt::Display for Compression {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Fast => "fast",
            Self::Default => "default",
            Self::High => "high",
        })
    }
}

impl Cli {
    /// the output path as a real filesystem destination, or `None` if the
    /// user picked stdout / clipboard-only
    pub fn output_file_path(&self) -> Option<&Path> {
        self.output
            .as_deref()
            .filter(|p| p.as_os_str() != STDOUT_SENTINEL)
    }

    /// true when any interactive picker flag was passed (`-i`, `-I`,
    /// or `-D`). the planner dispatches on this
    pub const fn is_interactive(&self) -> bool {
        self.interactive_logical || self.interactive_physical || self.interactive_display
    }

    /// resolve `cli.display` (selector form) against the backend's
    /// `ready_outputs()` list, returning the 0-based index downstream
    /// pipeline code wants. errors when the user named an unknown
    /// display or passed an out-of-range index. `Ok(None)` for "no -d
    /// flag, capture all displays stitched"
    pub fn display_index(&self, outputs: &[OutputInfo]) -> Result<Option<usize>> {
        self.display
            .as_ref()
            .map(|sel| sel.resolve(outputs))
            .transpose()
    }

    /// resolve the effective encoding: explicit -e wins, else infer from
    /// the output path's extension, else PNG
    pub fn effective_encoding(&self) -> Encoding {
        if let Some(e) = self.encoding {
            return e;
        }
        if let Some(path) = self.output_file_path()
            && let Some(ext) = path.extension().and_then(|e| e.to_str())
            && let Some(e) = Encoding::from_extension(ext)
        {
            return e;
        }
        Encoding::Png
    }

    /// quality clamp for lossy encoders. defaults to 90 if `-q` wasn't
    /// passed -- a reasonable middle ground for JPEG/WebP screenshots
    pub fn effective_quality(&self) -> u8 {
        self.quality.unwrap_or(90)
    }

    /// baseline Cli for unit tests: whatever a bare invocation parses to.
    /// goes through clap so fixtures pick up new fields and their real
    /// defaults without repeating the field list
    #[cfg(test)]
    pub(crate) fn for_test() -> Self {
        Self::parse_from([env!("CARGO_PKG_NAME")])
    }
}

/// expand strftime codes against local time and resolve to an absolute
/// path, shared by the screenshot and recording front-ends (output paths
/// outlive this process's cwd: daemon requests, the recording session).
/// `%` not followed by a valid spec is a jiff error, surfaced instead of
/// a corrupted path. the stdout sentinel passes through untouched
pub fn resolve_output_path(p: &Path) -> Result<PathBuf> {
    if p.as_os_str() == STDOUT_SENTINEL {
        return Ok(p.to_path_buf());
    }
    let p_str = p.to_string_lossy();
    let expanded = if p_str.contains('%') {
        let template = p_str.into_owned();
        let now = jiff::Zoned::now();
        PathBuf::from(
            jiff::fmt::strtime::format(&template, &now)
                .with_context(|| format!("expanding strftime in output path {template:?}"))?,
        )
    } else {
        p.to_path_buf()
    };
    std::path::absolute(&expanded).context("resolving output path")
}

/// explicit region. `-r` is logical (compositor units), `-R` is physical
/// at max-scale. the planner + pipeline work in physical-max-scale;
/// `plan::normalize` converts the logical case after outputs are known.
/// width and height are unsigned: a zero-or-negative-extent rect is not
/// a valid capture target
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Region {
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
}

/// the two coordinate spaces yip accepts on its region flags. tracked
/// past parse so the picker tooltip can report numbers in whichever
/// space the user asked for
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum CoordinateSpace {
    /// compositor's logical units. slurp / grim / wayshot speak this
    #[default]
    Logical,
    /// physical pixels in the max-scale projection. one unit = one PNG
    /// pixel in the saved file
    Physical,
}

impl FromStr for Region {
    type Err = String;
    /// parses slurp / grim's region syntax: `"X,Y WxH"`. tolerant of
    /// extra whitespace around any of the separators
    fn from_str(s: &str) -> std::result::Result<Self, String> {
        let s = s.trim();
        let mut halves = s.split_whitespace();
        let (Some(origin), Some(size)) = (halves.next(), halves.next()) else {
            return Err(format!("region must be \"x,y wxh\" (got {s:?})"));
        };
        if halves.next().is_some() {
            return Err(format!("region must be \"x,y wxh\" (got {s:?})"));
        }
        let origin_parts: Vec<&str> = origin.split(',').map(str::trim).collect();
        if origin_parts.len() != 2 {
            return Err(format!("region origin must be \"x,y\" (got {origin:?})"));
        }
        let size_parts: Vec<&str> = size.split('x').map(str::trim).collect();
        if size_parts.len() != 2 {
            return Err(format!("region size must be \"wxh\" (got {size:?})"));
        }
        let x = origin_parts[0]
            .parse::<i32>()
            .map_err(|e| format!("x: {e}"))?;
        let y = origin_parts[1]
            .parse::<i32>()
            .map_err(|e| format!("y: {e}"))?;
        let w = size_parts[0]
            .parse::<u32>()
            .map_err(|e| format!("width: {e}"))?;
        let h = size_parts[1]
            .parse::<u32>()
            .map_err(|e| format!("height: {e}"))?;
        if w == 0 || h == 0 {
            return Err(format!("width and height must be positive (got {w}x{h})"));
        }
        Ok(Self { x, y, w, h })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn region_accepts_negative_origin() {
        // pins field order (x,y,w,h not x,y,x2,y2) and i32 sign acceptance
        let r: Region = "-500,-200 1000x800".parse().unwrap();
        assert_eq!((r.x, r.y, r.w, r.h), (-500, -200, 1000, 800));
    }

    #[test]
    fn region_trims_outer_whitespace() {
        // slurp emits strict "X,Y WxH" with no padding; we accept leading
        // / trailing whitespace so e.g. `"$(slurp)"` with a trailing
        // newline still parses cleanly
        let r: Region = "  0,0 100x100\n".parse().unwrap();
        assert_eq!((r.x, r.y, r.w, r.h), (0, 0, 100, 100));
    }

    #[test]
    fn region_matches_slurp_output_exactly() {
        // slurp emits "X,Y WxH" with a single space and no padding -- make
        // sure that exact string parses (drop-in for `-r "$(slurp)"`)
        let r: Region = "783,746 177x251".parse().unwrap();
        assert_eq!((r.x, r.y, r.w, r.h), (783, 746, 177, 251));
    }

    #[test]
    fn region_rejects_old_comma_only_syntax() {
        // the previous "X,Y,W,H" format is no longer accepted; users
        // upgrading should see a clear error
        assert!("0,0,100,100".parse::<Region>().is_err());
    }

    #[test]
    fn region_rejects_malformed_origin_or_size() {
        // origin needs exactly two comma-separated parts; size needs
        // exactly one 'x'
        assert!("0 100x100".parse::<Region>().is_err());
        assert!("0,0 100".parse::<Region>().is_err());
        assert!("0,0,0 100x100".parse::<Region>().is_err());
        assert!("0,0 100x100x100".parse::<Region>().is_err());
    }

    #[test]
    fn region_rejects_zero_dimensions() {
        // both sides of the `w == 0 || h == 0` guard
        assert!("0,0 0x100".parse::<Region>().is_err());
        assert!("0,0 100x0".parse::<Region>().is_err());
    }

    #[test]
    fn encoding_from_extension_recognizes_known_formats() {
        // case-insensitive, dot-stripped. covers the aliases the user
        // is likely to type ("jpg" + "jpeg", every pnm variant)
        assert!(matches!(
            Encoding::from_extension("png"),
            Some(Encoding::Png)
        ));
        assert!(matches!(
            Encoding::from_extension("PNG"),
            Some(Encoding::Png)
        ));
        assert!(matches!(
            Encoding::from_extension("jpg"),
            Some(Encoding::Jpeg)
        ));
        assert!(matches!(
            Encoding::from_extension("jpeg"),
            Some(Encoding::Jpeg)
        ));
        assert!(matches!(
            Encoding::from_extension("ppm"),
            Some(Encoding::Pnm)
        ));
        assert!(matches!(
            Encoding::from_extension("pnm"),
            Some(Encoding::Pnm)
        ));
        assert!(matches!(
            Encoding::from_extension("qoi"),
            Some(Encoding::Qoi)
        ));
        assert!(matches!(
            Encoding::from_extension("webp"),
            Some(Encoding::Webp)
        ));
        assert!(matches!(
            Encoding::from_extension("avif"),
            Some(Encoding::Avif)
        ));
        assert!(matches!(
            Encoding::from_extension("jxl"),
            Some(Encoding::Jxl)
        ));
        assert_eq!(Encoding::from_extension("bmp"), None);
        assert_eq!(Encoding::from_extension(""), None);
    }
}
