//! which compositor is running, for the paths that treat one differently

use std::fmt;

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
    let found = globals
      .contents()
      .with_list(|list| from_globals(list.iter().map(|g| g.interface.as_str())));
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

impl fmt::Display for Compositor {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.write_str(match self {
      Self::Hyprland => "Hyprland",
      Self::Kwin => "KWin",
      Self::Sway => "sway",
      Self::Cosmic => "COSMIC",
      Self::Gnome => "GNOME",
      Self::Other => "the compositor",
    })
  }
}

/// the compositor a marker global names, if any
fn from_globals<'a>(interfaces: impl IntoIterator<Item = &'a str>) -> Option<Compositor> {
  let mut gtk_shell = false;
  let mut layer_shell = false;
  for interface in interfaces {
    match interface {
      "org_kde_plasma_shell" => return Some(Compositor::Kwin),
      "zcosmic_toplevel_info_v1" => return Some(Compositor::Cosmic),
      i if i.starts_with("hyprland_") => return Some(Compositor::Hyprland),
      "gtk_shell1" => gtk_shell = true,
      "zwlr_layer_shell_v1" => layer_shell = true,
      _ => {}
    }
  }
  // mutter advertises gtk-shell to every client and declines layer-shell.
  // wayfire ships both
  (gtk_shell && !layer_shell).then_some(Compositor::Gnome)
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn gtk_shell_is_gnome_only_without_layer_shell() {
    assert_eq!(
      from_globals(["wl_compositor", "gtk_shell1"]),
      Some(Compositor::Gnome)
    );
    // wayfire's gtk-shell plugin
    assert_eq!(from_globals(["gtk_shell1", "zwlr_layer_shell_v1"]), None);
    assert_eq!(from_globals(["zwlr_layer_shell_v1", "gtk_shell1"]), None);
  }
}
