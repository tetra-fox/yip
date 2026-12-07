//! what the layer-shell overlays need to know about the compositor
//!
//! the overlays are the picker and the recording chrome. both read it from the
//! registry of the connection that creates their surfaces

use wayland_client::globals::GlobalList;

/// returns the wl_surface buffer scale for an overlay without wp_viewporter
///
/// the physical/logical ratio rounded up, so the buffer has at least one pixel
/// per physical pixel and the compositor scales down
pub fn integer_buffer_scale(physical_w: u32, logical_w: u32) -> u32 {
  (f64::from(physical_w) / f64::from(logical_w.max(1)))
    .ceil()
    .max(1.0) as u32
}

/// the compositor, as far as the overlays treat it differently
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Host {
  Kwin,
  Other,
}

impl Host {
  /// detects KWin by its `org_kde_plasma_shell` global
  ///
  /// KWin advertises that global to every client
  pub fn detect(globals: &GlobalList) -> Self {
    let kwin = globals.contents().with_list(|list| {
      list
        .iter()
        .any(|global| global.interface == "org_kde_plasma_shell")
    });
    if kwin { Self::Kwin } else { Self::Other }
  }

  /// returns the layer-shell namespace for an overlay
  ///
  /// KWin types a layer surface by its namespace and gives names it doesn't know
  /// the normal window type, which its open and close effects animate and
  /// KRunner lists. utility is a type it knows that no stock effect animates.
  /// elsewhere the namespace is only a name to match layer rules against
  pub const fn namespace(self) -> &'static str {
    match self {
      Self::Kwin => "utility",
      Self::Other => yip_capture::NAME,
    }
  }
}
