//! which compositor is running, for the paths that treat one differently

use wayland_client::globals::GlobalList;

/// the running wayland compositor, as far as yip treats it differently
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Compositor {
  Hyprland,
  Kwin,
  Sway,
  Cosmic,
  Gnome,
  Other,
}

impl Compositor {
  /// detects the compositor from the globals it advertises
  ///
  /// globals first, since environment variables leak into a nested
  /// compositor's clients. sway has no global of its own, so its socket
  /// variable decides only once no global matched
  pub fn detect(globals: &GlobalList) -> Self {
    let found = globals.contents().with_list(|list| {
      list.iter().find_map(|g| match g.interface.as_str() {
        "org_kde_plasma_shell" => Some(Self::Kwin),
        "zcosmic_toplevel_info_v1" => Some(Self::Cosmic),
        // mutter advertises gtk-shell to every client
        "gtk_shell1" => Some(Self::Gnome),
        i if i.starts_with("hyprland_") => Some(Self::Hyprland),
        _ => None,
      })
    });
    let compositor = found.unwrap_or_else(|| {
      if std::env::var_os("SWAYSOCK").is_some() {
        Self::Sway
      } else {
        Self::Other
      }
    });
    tracing::debug!(?compositor, "compositor detected");
    compositor
  }
}
