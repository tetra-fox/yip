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
    /// region to capture. pass `x,y,width,height` for an explicit rect in
    /// **physical pixels** (origin at the primary display's top-left,
    /// negative x/y reach into displays to the left/above, the rect may
    /// span multiple displays). same units the picker tooltip shows and
    /// the same units as the saved PNG's dimensions -- so
    /// `-r 0,0,3840,2160` on a 3840×2160 panel captures the whole panel.
    /// pass with no value to pick interactively. incompatible with -d
    #[arg(
        short, long,
        value_name = "X,Y,W,H",
        num_args = 0..=1,
        default_missing_value = "",
        // allow negative coords (-r -500,0,1000,1000) without clap mistaking
        // them for short flags
        allow_hyphen_values = true,
    )]
    pub region: Option<RegionArg>,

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

/// explicit region in physical pixels (matches the picker tooltip and the
/// captured PNG's dimensions). origin (0,0) is wherever xdg-output places
/// the primary display's top-left, then scaled up by the display's
/// physical/logical ratio. negative coordinates reach into displays
/// positioned to the left of / above it. width and height are unsigned
/// because a zero-or-negative-extent rect doesn't make sense as a capture
/// target
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Region {
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
}

impl FromStr for Region {
    type Err = String;
    fn from_str(s: &str) -> std::result::Result<Self, String> {
        let parts: Vec<&str> = s.split(',').map(str::trim).collect();
        if parts.len() != 4 {
            return Err(format!("region must be x,y,width,height (got {s:?})"));
        }
        let x = parts[0].parse::<i32>().map_err(|e| format!("x: {e}"))?;
        let y = parts[1].parse::<i32>().map_err(|e| format!("y: {e}"))?;
        let w = parts[2].parse::<u32>().map_err(|e| format!("width: {e}"))?;
        let h = parts[3]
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
        let r: Region = "-500,-200,1000,800".parse().unwrap();
        assert_eq!((r.x, r.y, r.w, r.h), (-500, -200, 1000, 800));
    }

    #[test]
    fn region_trims_whitespace_around_parts() {
        let r: Region = " 0 , 0 , 100 , 100 ".parse().unwrap();
        assert_eq!((r.x, r.y, r.w, r.h), (0, 0, 100, 100));
    }

    #[test]
    fn region_rejects_wrong_part_count() {
        assert!("0,0,100".parse::<Region>().is_err());
        assert!("0,0,100,100,100".parse::<Region>().is_err());
    }

    #[test]
    fn region_rejects_zero_dimensions() {
        // both sides of the `w == 0 || h == 0` guard
        assert!("0,0,0,100".parse::<Region>().is_err());
        assert!("0,0,100,0".parse::<Region>().is_err());
    }

    #[test]
    fn regionarg_empty_is_pick() {
        // empty string -> Pick is the contract clap uses via default_missing_value=""
        assert!(matches!("".parse::<RegionArg>(), Ok(RegionArg::Pick)));
    }

    #[test]
    fn regionarg_with_value_is_explicit() {
        match "0,0,100,100".parse::<RegionArg>().unwrap() {
            RegionArg::Explicit(r) => assert_eq!((r.x, r.y, r.w, r.h), (0, 0, 100, 100)),
            RegionArg::Pick => panic!("expected Explicit"),
        }
    }
}
