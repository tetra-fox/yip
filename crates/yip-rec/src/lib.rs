//! screen recording (`yip rec`): a region, window or monitor to H.265 MP4
//!
//! desktop audio goes into an AAC track with `--audio`. recording has its own
//! flag namespace and runs standalone (the daemon stays screenshot-only): its
//! long-lived stateful loop doesn't fit the one-shot request/response IPC, and
//! wgpu cold start is negligible next to a recording of seconds to minutes

use std::path::PathBuf;

use anyhow::Result;
#[cfg(not(any(target_os = "linux", windows)))]
use anyhow::bail;
use clap::Parser;

use yip_capture::{CoordinateSpace, DisplaySelector, Region};
use yip_render::output::resolve_output_path;

/// the highest frame rate a recording runs at
///
/// bounds `--fps` and the refresh rate a display reports
pub(crate) const MAX_FPS: u32 = 240;

mod audio;
#[cfg(target_os = "linux")]
mod compositor;
pub(crate) mod encoder;
#[cfg(target_os = "linux")]
mod record;
#[cfg(windows)]
mod record_windows;
mod session;
mod source;
#[cfg(target_os = "linux")]
mod ui;

/// encoder selection for `--encoder`
#[derive(Copy, Clone, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum EncoderChoice {
  Auto,
  Nvenc,
  Software,
}

#[derive(Parser, Debug)]
pub struct RecCli {
  /// write to this file (`-` for stdout, strftime expanded)
  #[arg(short, long)]
  pub output: PathBuf,

  /// record the active display at launch, skipping the picker
  ///
  /// on hyprland, the display under the cursor. on KDE, the display KWin
  /// considers active, which is where the pointer last moved or a window
  /// was last activated. on sway, the focused display, since sway doesn't
  /// say where the cursor is. on COSMIC, the display of the active window
  #[arg(long, conflicts_with_all = ["display", "region"])]
  pub fullscreen: bool,

  /// record one display by index or name, skipping the picker
  ///
  /// `yip displays` lists them
  #[arg(short, long, value_name = "INDEX|NAME", conflicts_with = "region")]
  pub display: Option<DisplaySelector>,

  /// record an explicit region in logical (slurp) coords: "x,y wxh"
  ///
  /// the region must fit inside a single display. pass the flag with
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
  /// coords, one captured pixel per encoded pixel. the region must fit
  /// inside a single display. pass the flag with no value to pick interactively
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

  /// record at this many frames per second (constant)
  ///
  /// defaults to 60 on linux and to the recorded display's refresh rate on
  /// windows. output PTS comes from the frame index. when the source
  /// delivers no new frame for a tick, the previous frame repeats, which
  /// hardware encoders compress to near-zero bitrate
  #[arg(long, value_parser = clap::value_parser!(u32).range(1..=MAX_FPS as i64))]
  pub fps: Option<u32>,

  /// pick the video encoder
  ///
  /// auto tries nvenc, then software x265, and takes the first that opens
  /// and accepts a probe frame. an explicit choice that fails is an error
  #[arg(long, value_enum, default_value_t = EncoderChoice::Auto)]
  pub encoder: EncoderChoice,

  /// count down this many seconds before recording
  #[arg(long, default_value_t = 3)]
  pub countdown: u32,

  /// record desktop audio into an AAC track
  ///
  /// records the default output device's monitor source. an audio graph
  /// that can't be reached fails the recording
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
  /// Ctrl-C also stops it. so do Esc and the stop button when recording a
  /// region or a window on a compositor that shows the recording UI
  #[arg(long, value_name = "SECONDS", value_parser = clap::value_parser!(u32).range(1..))]
  pub duration: Option<u32>,

  /// log more (-v info, -vv debug, -vvv trace, default warn)
  #[arg(short = 'v', long = "verbose", action = clap::ArgAction::Count)]
  pub verbose: u8,
}

/// what the mode flags resolved to
///
/// the recording counterpart of the screenshot planner's plan
#[derive(Debug)]
pub enum RecTarget {
  /// interactive picker (bare `yip rec`, valueless `-r` or `-R`)
  ///
  /// the space picks the tooltip's readout units
  Picker(CoordinateSpace),
  /// the monitor the user is on at launch (`--fullscreen`)
  ///
  /// the one under the cursor where the platform says where that is
  CursorMonitor,
  /// one monitor by selector (`-d`)
  Display(DisplaySelector),
  /// explicit logical-coords region (`-r "X,Y WxH"`)
  Region(Region),
  /// explicit physical max-scale region (`-R "X,Y WxH"`)
  RegionPhysical(Region),
}

impl RecCli {
  /// folds the mode flags into one target
  ///
  /// clap conflicts guarantee at most one is set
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

/// runs `yip rec` with the parsed flags
pub fn run(mut rec: RecCli) -> Result<()> {
  rec.output = resolve_output_path(&rec.output)?;
  // check the extension before the picker and countdown run. mirrors the
  // screenshot side's png-only check
  if rec.output.as_os_str() != yip_render::output::STDOUT_SENTINEL
    && let Some(ext) = rec.output.extension().and_then(|e| e.to_str())
    && !ext.eq_ignore_ascii_case("mp4")
  {
    anyhow::bail!(
      "unsupported output extension .{ext}: recordings are H.265 MP4. \
       remux afterwards with `ffmpeg -i out.mp4 -c copy out.{ext}`"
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
    // part of this grammar: a bare `-r` must parse as Some(None) and
    // resolve to the picker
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
    // bare -r picks with a logical tooltip, bare -R with physical. the two
    // region flags conflict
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
