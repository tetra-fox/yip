use std::path::{Path, PathBuf};
use std::str::FromStr;

use clap::Parser;
use serde::{Deserialize, Serialize};

/// `-o -` writes the PNG to stdout. used as a sentinel inside the path field
/// because clap's `-o <PATH>` arg is the natural place to express it
pub const STDOUT_SENTINEL: &str = "-";

#[derive(Parser, Debug, Clone, Serialize, Deserialize)]
#[command(
    // `version` and `about` default to CARGO_PKG_VERSION /
    // CARGO_PKG_DESCRIPTION -- see Cargo.toml's `[package]` block
    version,
    about,
    after_help = concat!(
        "Run `", env!("CARGO_PKG_NAME"),
        " daemon` to start a background server; subsequent invocations reuse \
         its capture-backend + warmed wgpu state for faster cold start."
    ),
)]
pub struct Cli {
    /// region to capture in the **logical coordinate space** (compositor
    /// units, same numbers slurp / grim / wayshot use). format is slurp's:
    /// `"x,y wxh"`. drop-in for `awrf -r "$(slurp)"`. origin (0,0) is the
    /// primary display's top-left, negative x/y reach into displays
    /// positioned left/above, the rect may span multiple displays. pass
    /// with no value to pick interactively; the picker tooltip then
    /// reports logical coords too. incompatible with -d and -R
    #[arg(
        short = 'r', long = "region",
        value_name = "X,Y WxH",
        num_args = 0..=1,
        default_missing_value = "",
        // allow negative coords (`-r "-500,0 1000x1000"`) without clap
        // mistaking them for short flags
        allow_hyphen_values = true,
    )]
    pub region: Option<RegionArg>,

    /// region to capture in the **physical coordinate space**, max-scale
    /// (each captured pixel is one pixel of the saved PNG). same `"x,y
    /// wxh"` syntax as -r. use when you need exact pixel control - e.g.
    /// `-R "0,0 3840x2160"` on a 4k panel captures the whole panel at
    /// native resolution regardless of the compositor's scale factor.
    /// pass with no value to pick interactively; the picker tooltip then
    /// reports physical coords. incompatible with -d and -r
    #[arg(
        short = 'R', long = "region-physical",
        value_name = "X,Y WxH",
        num_args = 0..=1,
        default_missing_value = "",
        allow_hyphen_values = true,
        conflicts_with = "region",
    )]
    pub region_physical: Option<RegionArg>,

    /// display index, 0-based. omit to capture every display stitched into
    /// one image (the picker already spans all displays so this flag is
    /// ignored in picker mode)
    #[arg(short, long)]
    pub display: Option<usize>,

    /// output file path, or `-` for stdout. omit when piping stdout
    /// (`awrf > foo.png`, `awrf | wl-copy --type image/png`). at
    /// least one of -o, -c, or a piped/redirected stdout must be present --
    /// running with no destination at an interactive terminal is an error.
    /// strftime codes are expanded against local time: `-o
    /// snap-%Y%m%d-%H%M%S.png` -> `snap-20260515-143208.png`. write `%%`
    /// for a literal `%`. (avoid `%Q` and `%D` in path components -- they
    /// can contain `/` and split your path.) summary always goes to stderr
    #[arg(short, long)]
    pub output: Option<PathBuf>,

    /// copy the captured image to the system clipboard. when this is the
    /// only destination, the PNG encode is skipped entirely -- arboard
    /// serves the raw RGBA from memory until awrf exits. combine with
    /// -o (or `-o -`) to also write a file or pipe to stdout
    #[arg(short, long)]
    pub clipboard: bool,

    /// composite the OS cursor onto the captured frame. off by default;
    /// the picker draws its own UI and the OS cursor is rarely what you
    /// want in a screenshot. uses the protocol's `paint_cursors` option
    /// (`ext-image-copy-capture-v1`)
    #[arg(long)]
    pub include_cursor: bool,

    /// PNG compression bucket. mtpng wraps zlib at levels 1 / 6 / 9
    /// respectively; intermediate zlib levels would produce identical
    /// output to one of these three, so we expose only the buckets that
    /// matter. default `fast` is awrf's "hotkey screenshot" identity --
    /// screenshots aren't archival, encode latency matters more
    #[arg(short = 'l', long = "compression", default_value_t = Compression::Fast, value_enum)]
    pub compression: Compression,

    /// verbosity. `-v` info, `-vv` debug, `-vvv` trace. default is
    /// warn (quiet -- only warnings and errors print). `RUST_LOG`
    /// overrides this when set, e.g. `RUST_LOG=awrf::capture=trace`
    /// for per-module filtering
    #[arg(short = 'v', long = "verbose", action = clap::ArgAction::Count)]
    #[serde(default)]
    pub verbose: u8,

    /// coordinate space the user asked for on the region flag. derived
    /// state populated by `pipeline::normalize_region` after outputs are
    /// known; only meaningful when `region == Some(Pick)` so the picker
    /// tooltip can report numbers in the user's chosen space. not a
    /// clap arg; `#[serde(default)]` so the daemon's deserialization
    /// is tolerant of older clients
    #[arg(skip)]
    #[serde(default)]
    pub picker_space: CoordinateSpace,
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

    /// true when the requested pipeline goes through `gpu_stitch` (picker,
    /// full-desktop, explicit region). only `-d X` skips wgpu -- and only
    /// when `-d` isn't overridden by picker mode (`-r` bare). used by the
    /// one-shot to decide whether to spawn the wgpu prewarm thread
    pub fn needs_wgpu(&self) -> bool {
        matches!(self.region, Some(RegionArg::Pick)) || self.display.is_none()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum RegionArg {
    Pick,
    Explicit(Region),
}

impl FromStr for RegionArg {
    type Err = String;
    fn from_str(s: &str) -> std::result::Result<Self, String> {
        if s.is_empty() {
            return Ok(RegionArg::Pick);
        }
        Region::from_str(s).map(RegionArg::Explicit)
    }
}

/// explicit region. coordinate space depends on which flag produced it:
/// `-r` is logical (compositor units), `-R` is physical at max-scale.
/// pipeline code always works in physical-max-scale; `normalize_region`
/// in `pipeline.rs` converts the logical case after outputs are known.
/// width and height are unsigned because a zero-or-negative-extent rect
/// doesn't make sense as a capture target
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Region {
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
}

/// the two coordinate spaces awrf accepts on its region flags. tracked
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
        Ok(Region { x, y, w, h })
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
    fn regionarg_empty_is_pick() {
        // empty string -> Pick is the contract clap uses via default_missing_value=""
        assert!(matches!("".parse::<RegionArg>(), Ok(RegionArg::Pick)));
    }

    #[test]
    fn regionarg_with_value_is_explicit() {
        match "0,0 100x100".parse::<RegionArg>().unwrap() {
            RegionArg::Explicit(r) => assert_eq!((r.x, r.y, r.w, r.h), (0, 0, 100, 100)),
            RegionArg::Pick => panic!("expected Explicit"),
        }
    }
}
