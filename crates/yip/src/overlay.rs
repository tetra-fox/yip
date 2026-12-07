//! what yip's layer-shell overlays (the picker and the recording chrome) need
//! to know about the compositor they map on. both read it from the registry
//! of the connection that creates the surfaces

use wayland_client::globals::GlobalList;

/// the compositor, as far as the overlays treat it differently
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Host {
  Kwin,
  Other,
}

impl Host {
  /// KWin by its own `org_kde_plasma_shell` global, which it advertises to
  /// every client
  pub fn detect(globals: &GlobalList) -> Self {
    let kwin = globals.contents().with_list(|list| {
      list
        .iter()
        .any(|global| global.interface == "org_kde_plasma_shell")
    });
    if kwin { Self::Kwin } else { Self::Other }
  }

  /// the layer-shell namespace for an overlay. KWin types a layer surface by
  /// its namespace and gives names it doesn't know the normal window type,
  /// which its open and close effects animate and KRunner lists. utility is
  /// a type it knows that no stock effect animates. elsewhere the namespace
  /// is only a name to match layer rules against
  pub const fn namespace(self) -> &'static str {
    match self {
      Self::Kwin => "utility",
      Self::Other => crate::capture::NAME,
    }
  }
}
