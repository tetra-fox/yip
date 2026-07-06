//! screen recording (`yip rec`): region or monitor to H.265 MP4.
//! recording has its own flag namespace and runs standalone (the daemon
//! stays screenshot-only): its long-lived stateful loop doesn't fit the
//! one-shot request/response IPC, and wgpu cold start is round-off
//! error against a seconds-to-minutes recording. the resolved design
//! lives in TODO.md's recording section until the pieces land here

use std::path::PathBuf;

use anyhow::Result;
#[cfg(not(any(target_os = "linux", windows)))]
use anyhow::bail;
use clap::Parser;

use crate::cli::{CoordinateSpace, DisplaySelector, Region, resolve_output_path};

mod audio;
pub(crate) mod encoder;
#[cfg(target_os = "linux")]
mod frames;
#[cfg(target_os = "linux")]
mod record;
#[cfg(windows)]
mod record_windows;
mod session;
mod source;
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

    /// record an explicit region in logical (slurp) coords: "x,y wxh"
    ///
    /// the region must fit inside a single monitor. pass the flag with
    /// no value to pick interactively with a logical-coords tooltip
    // clap's grammar for a flag with an optional value is nested Option:
    // None = flag absent, Some(None) = bare `-r` (picker), Some(Some) =
    // explicit region. derive can't express the three states any other way
    #[allow(clippy::option_option)]
    #[arg(
        short, long,
        value_name = "X,Y WxH",
        allow_hyphen_values = true,
        num_args = 0..=1,
        conflicts_with = "region_physical",
    )]
    pub region: Option<Option<Region>>,

    /// record an explicit region in physical pixels: "x,y wxh"
    ///
    /// same space as the screenshot -R: physical max-scale desktop
    /// coords, one captured pixel per encoded pixel. must fit inside a
    /// single monitor. pass the flag with no value to pick interactively
    /// with a physical-pixels tooltip (also the default when no mode
    /// flag is given at all)
    #[allow(clippy::option_option)]
    #[arg(
        short = 'R', long = "region-physical",
        value_name = "X,Y WxH",
        allow_hyphen_values = true,
        num_args = 0..=1,
        conflicts_with_all = ["display", "fullscreen"],
    )]
    pub region_physical: Option<Option<Region>>,

    /// frames per second (constant frame rate)
    ///
    /// defaults to the recorded display's refresh rate. output PTS is synthetic
    /// from the frame index; when the source delivers no new frame for a tick
    /// the previous frame repeats, which hardware encoders compress to near-zero
    /// bitrate
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..=240))]
    pub fps: Option<u32>,

    /// which encoder to use
    #[arg(long, value_enum, default_value_t = EncoderChoice::Auto)]
    pub encoder: EncoderChoice,

    /// seconds counted down before the first frame is recorded
    #[arg(long, default_value_t = 3)]
    pub countdown: u32,

    /// record desktop audio (what you hear) into an AAC track
    ///
    /// captures the default output's monitor, not the microphone.
    /// failing to reach the audio graph is an error, never a silently
    /// silent track
    #[arg(long)]
    pub audio: bool,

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
pub enum RecTarget {
    /// interactive picker (bare `yip rec`, valueless `-r` or `-R`);
    /// the space picks the tooltip's readout units
    Picker(CoordinateSpace),
    /// the monitor under the cursor at launch (`--fullscreen`)
    CursorMonitor,
    /// one monitor by selector (`-d`)
    Display(DisplaySelector),
    /// explicit logical-coords region (`-r "X,Y WxH"`)
    Region(Region),
    /// explicit physical max-scale region (`-R "X,Y WxH"`)
    RegionPhysical(Region),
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
        match (&self.region, &self.region_physical) {
            (Some(Some(r)), _) => RecTarget::Region(r.clone()),
            (_, Some(Some(r))) => RecTarget::RegionPhysical(r.clone()),
            (Some(None), _) => RecTarget::Picker(CoordinateSpace::Logical),
            // valueless -R and the bare default both pick in physical
            // pixels, the units the encoder actually sees
            _ => RecTarget::Picker(CoordinateSpace::Physical),
        }
    }
}

/// `yip rec` entry; main's subcommand dispatch hands the parsed flags in
pub fn run(mut rec: RecCli) -> Result<()> {
    crate::log::init(rec.verbose);
    rec.output = resolve_output_path(&rec.output)?;
    // recordings are H.265 MP4, full stop; refuse lying extensions
    // before the picker and countdown burn the user's time. mirrors the
    // screenshot side's png-only check
    if rec.output.as_os_str() != crate::cli::STDOUT_SENTINEL
        && let Some(ext) = rec.output.extension().and_then(|e| e.to_str())
        && !ext.eq_ignore_ascii_case("mp4")
    {
        anyhow::bail!(
            "yip records H.265 MP4 (.{ext} would lie about its contents). \
             to remux afterwards: `ffmpeg -i demo.mp4 -c copy demo.{ext}`"
        );
    }
    tracing::debug!(target = ?rec.target(), output = %rec.output.display(), fps = rec.fps, "rec request");
    #[cfg(target_os = "linux")]
    {
        record::record(&rec)
    }
    #[cfg(windows)]
    {
        record_windows::record(&rec)
    }
    #[cfg(not(any(target_os = "linux", windows)))]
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
        assert!(matches!(cli.target(), RecTarget::Picker(_)));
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
    fn bare_default_is_physical_picker() {
        let cli = parse(&["-o", "a.mp4"]).unwrap();
        assert!(matches!(
            cli.target(),
            RecTarget::Picker(CoordinateSpace::Physical)
        ));
    }

    #[test]
    fn r_flavors_pick_their_space() {
        // bare -r picks with a logical tooltip, bare -R with physical;
        // the two region flags conflict
        let cli = parse(&["-o", "a.mp4", "-r"]).unwrap();
        assert!(matches!(
            cli.target(),
            RecTarget::Picker(CoordinateSpace::Logical)
        ));
        let cli = parse(&["-o", "a.mp4", "-R"]).unwrap();
        assert!(matches!(
            cli.target(),
            RecTarget::Picker(CoordinateSpace::Physical)
        ));
        let cli = parse(&["-o", "a.mp4", "-R", "10,20 300x200"]).unwrap();
        assert!(matches!(cli.target(), RecTarget::RegionPhysical(_)));
        assert!(parse(&["-o", "a.mp4", "-r", "0,0 10x10", "-R", "0,0 10x10"]).is_err());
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
