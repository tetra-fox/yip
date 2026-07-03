//! screen recording (`yip rec`): region or monitor to H.265 MP4.
//! recording has its own flag namespace and runs standalone (the daemon
//! stays screenshot-only): its long-lived stateful loop doesn't fit the
//! one-shot request/response IPC, and wgpu cold start is round-off
//! error against a seconds-to-minutes recording. the resolved design
//! lives in TODO.md's recording section until the pieces land here

use std::path::PathBuf;

use anyhow::Result;
#[cfg(not(target_os = "linux"))]
use anyhow::bail;
use clap::Parser;

use crate::cli::{DisplaySelector, Region, resolve_output_path};

pub(crate) mod encoder;
#[cfg(target_os = "linux")]
mod frames;
#[cfg(target_os = "linux")]
mod record;
#[cfg(target_os = "linux")]
mod ui;

/// encoder selection for `--encoder`. auto probes vaapi -> nvenc ->
/// software and takes the first whose codec actually opens; an explicit
/// choice that fails to open is a hard error, never a silent substitute
#[derive(Copy, Clone, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum EncoderChoice {
    Auto,
    Vaapi,
    Nvenc,
    Software,
}

#[derive(Parser, Debug)]
#[command(
    name = "yip rec",
    about = "record a region or monitor to an H.265 MP4",
    disable_version_flag = true
)]
pub struct RecCli {
    /// output file (`-` for stdout, strftime expanded)
    #[arg(short, long)]
    pub output: PathBuf,

    /// record the monitor under the cursor at launch, skipping the picker
    #[arg(long, conflicts_with_all = ["display", "region"])]
    pub fullscreen: bool,

    /// record one display by index or name, skipping the picker
    ///
    /// run `yip --list-displays` to see what's available
    #[arg(short, long, value_name = "INDEX|NAME", conflicts_with = "region")]
    pub display: Option<DisplaySelector>,

    /// record an explicit region in logical coords: "x,y wxh"
    ///
    /// the region must fit inside a single monitor. pass the flag with
    /// no value to pick interactively (also the default when no mode
    /// flag is given at all)
    // clap's grammar for a flag with an optional value is nested Option:
    // None = flag absent, Some(None) = bare `-r` (picker), Some(Some) =
    // explicit region. derive can't express the three states any other way
    #[allow(clippy::option_option)]
    #[arg(
        short, long,
        value_name = "X,Y WxH",
        allow_hyphen_values = true,
        num_args = 0..=1,
    )]
    pub region: Option<Option<Region>>,

    /// frames per second (constant frame rate)
    ///
    /// output PTS is synthetic from the frame index; when the compositor
    /// delivers no new frame for a tick, the previous frame repeats.
    /// hardware encoders compress repeats to near-zero bitrate
    #[arg(long, default_value_t = 60, value_parser = clap::value_parser!(u32).range(1..=240))]
    pub fps: u32,

    /// which encoder to use
    #[arg(long, value_enum, default_value_t = EncoderChoice::Auto)]
    pub encoder: EncoderChoice,

    /// seconds counted down before the first frame is recorded
    #[arg(long, default_value_t = 3)]
    pub countdown: u32,

    /// leave the OS cursor out of the recording
    ///
    /// recordings include the cursor by default, the opposite of
    /// screenshots: screencasts usually follow the pointer
    #[arg(long)]
    pub no_cursor: bool,

    /// stop after this many seconds of output
    ///
    /// a scripting convenience; interactive stops (Esc, the stop
    /// button) come with the recording UI
    #[arg(long, value_name = "SECONDS")]
    pub duration: Option<u32>,

    /// verbosity: -v info, -vv debug, -vvv trace (default warn)
    #[arg(short = 'v', long = "verbose", action = clap::ArgAction::Count)]
    pub verbose: u8,
}

/// what the mode flags resolved to. mirrors the screenshot planner's
/// idea of a plan, scaled down to recording's three shapes
#[derive(Debug)]
// payload fields are consumed once the capture pipeline lands; the
// stage-1 stub only ever formats them through Debug
#[allow(dead_code)]
pub enum RecTarget {
    /// interactive picker (bare `yip rec` or valueless `-r`)
    Picker,
    /// the monitor under the cursor at launch (`--fullscreen`)
    CursorMonitor,
    /// one monitor by selector (`-d`)
    Display(DisplaySelector),
    /// explicit logical-coords region (`-r "X,Y WxH"`)
    Region(Region),
}

impl RecCli {
    /// fold the mode flags into one target. clap conflicts guarantee at
    /// most one is set
    pub fn target(&self) -> RecTarget {
        if self.fullscreen {
            return RecTarget::CursorMonitor;
        }
        if let Some(sel) = &self.display {
            return RecTarget::Display(sel.clone());
        }
        match &self.region {
            Some(Some(r)) => RecTarget::Region(r.clone()),
            // valueless -r is an explicit ask for the picker
            Some(None) | None => RecTarget::Picker,
        }
    }
}

/// `yip rec` entry, dispatched pre-clap from main with argv past the
/// subcommand word
pub fn run(args: &[String]) -> Result<()> {
    let mut rec =
        RecCli::parse_from(std::iter::once(String::from("yip rec")).chain(args.iter().cloned()));
    crate::log::init(rec.verbose);
    rec.output = resolve_output_path(&rec.output)?;
    tracing::debug!(target = ?rec.target(), output = %rec.output.display(), fps = rec.fps, "rec request");
    #[cfg(target_os = "linux")]
    {
        record::record(&rec)
    }
    #[cfg(not(target_os = "linux"))]
    {
        bail!("recording is not implemented on this platform yet");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> std::result::Result<RecCli, clap::Error> {
        RecCli::try_parse_from(std::iter::once("yip rec").chain(args.iter().copied()))
    }

    #[test]
    fn valueless_r_means_picker() {
        // clap's num_args(0..=1) optional-value handling is the fiddly
        // part of this grammar: `-r` bare must parse as Some(None) and
        // resolve to the picker, not eat the next flag as its value
        let cli = parse(&["-o", "a.mp4", "-r"]).unwrap();
        assert!(matches!(cli.target(), RecTarget::Picker));
        assert_eq!(cli.output, PathBuf::from("a.mp4"));
    }

    #[test]
    fn r_with_value_is_region() {
        let cli = parse(&["-o", "a.mp4", "-r", "10,20 300x200"]).unwrap();
        match cli.target() {
            RecTarget::Region(r) => assert_eq!((r.x, r.y, r.w, r.h), (10, 20, 300, 200)),
            other => panic!("expected region, got {other:?}"),
        }
    }

    #[test]
    fn bare_default_is_picker() {
        let cli = parse(&["-o", "a.mp4"]).unwrap();
        assert!(matches!(cli.target(), RecTarget::Picker));
    }

    #[test]
    fn output_is_required() {
        assert!(parse(&[]).is_err());
    }

    #[test]
    fn mode_flags_conflict() {
        assert!(parse(&["-o", "a.mp4", "--fullscreen", "-d", "0"]).is_err());
        assert!(parse(&["-o", "a.mp4", "-d", "0", "-r", "0,0 10x10"]).is_err());
    }
}
