//! toplevel enumeration, one module per compositor or host
//!
//! the picker lists windows through it and the recording panel follows one.
//! this module is the backend-agnostic side. no portable wayland protocol
//! gives window bounds, so each compositor or host gets its own sibling
//! module here. [`list`] picks the running compositor's

use anyhow::Result;

#[cfg(target_os = "linux")]
use yip_capture::Compositor;
use yip_capture::WindowHandle;

#[cfg(target_os = "linux")]
mod cosmic;
#[cfg(target_os = "linux")]
mod hyprland;
#[cfg(target_os = "linux")]
mod kwin;
#[cfg(target_os = "linux")]
mod sway;

/// COSMIC toplevel queries the recording panel uses to follow a window
#[cfg(target_os = "linux")]
pub use cosmic::CosmicSource;
/// hyprland IPC queries the recording panel uses to follow a window
#[cfg(target_os = "linux")]
pub use hyprland::HyprlandSource;
/// sway IPC queries the recording panel uses to follow a window
#[cfg(target_os = "linux")]
pub use sway::SwaySource;

#[cfg(target_os = "windows")]
mod windows;

/// one window's footprint in compositor VD (logical) pixels
#[derive(Clone, Debug)]
pub(crate) struct WindowRect {
  /// the window's frame rect, width and height > 0
  pub rect: yip_capture::Rect,
  /// Wayland app_id, X11 WM_CLASS or Win32 window class
  ///
  /// with `title`, the key [`merge_identifiers`] pairs a hyprland rect with
  /// a wayland toplevel on
  #[cfg_attr(
    not(any(target_os = "linux", target_os = "windows")),
    expect(dead_code, reason = "only the linux and windows backends read it")
  )]
  pub app_id: String,
  #[cfg_attr(
    not(any(target_os = "linux", target_os = "windows")),
    expect(dead_code, reason = "only the linux and windows backends read it")
  )]
  pub title: String,
  /// handle the picker passes to `capture_toplevel` when the rect is clicked
  ///
  /// a hyprland handle's ext identifier starts `None` and
  /// [`merge_identifiers`] fills it when the match is 1-to-1
  pub handle: Option<WindowHandle>,
}

/// source of the visible toplevels, topmost first
///
/// backends return them in z-order. hit-tests pick the first match
trait WindowSource {
  /// lists the windows once, at picker entry
  fn list(self: Box<Self>) -> Result<Vec<WindowRect>>;
}

/// lists the visible toplevels of the running compositor
///
/// empty when the compositor has no window source or the listing fails,
/// which leaves window mode on the per-monitor fallback
#[cfg(target_os = "linux")]
pub(crate) fn list(compositor: Compositor) -> Vec<WindowRect> {
  let source = match compositor {
    Compositor::Hyprland => hyprland::detect(),
    Compositor::Kwin => kwin::detect(),
    Compositor::Sway => sway::detect(),
    Compositor::Cosmic => cosmic::detect(),
    Compositor::Gnome | Compositor::Other => None,
  };
  source.map_or_else(Vec::new, list_from)
}

/// lists the visible top-level windows
#[cfg(target_os = "windows")]
pub(crate) fn list() -> Vec<WindowRect> {
  list_from(windows::detect())
}

/// a failure is logged with its cause and lists nothing
#[cfg(any(target_os = "linux", target_os = "windows"))]
fn list_from(source: Box<dyn WindowSource>) -> Vec<WindowRect> {
  source.list().unwrap_or_else(|e| {
    tracing::warn!("listing windows: {e:#}");
    Vec::new()
  })
}

/// pairs window rects with ext toplevel identifiers in two passes
///
/// a rect whose compositor already reported its identifier keeps it, and
/// its toplevel pairs with no other rect. each pass commits a match only
/// when it's 1-to-1 on both sides, so same-app windows never pair by
/// arbitrary iteration order:
///
/// 1. exact `(app_id, title)`, when the pair appears exactly once on each
///    side
/// 2. `app_id` alone, when it appears in exactly one unmatched rect and
///    one unmatched toplevel. covers hyprctl reporting a live page title
///    ("X - Mozilla Firefox") while the ext Title is the bare window name
///
/// remaining ambiguity stays unmatched and keeps only its compositor's own
/// key, so recording falls back to the region the window covers.
/// wayland can't tell same-(app_id, title) windows apart, so an arbitrary
/// match could capture the wrong one
#[cfg(target_os = "linux")]
pub(crate) fn merge_identifiers(
  mut rects: Vec<WindowRect>,
  toplevels: Vec<yip_capture::ToplevelInfo>,
) -> Vec<WindowRect> {
  tracing::debug!(
    rects = rects.len(),
    toplevels = toplevels.len(),
    "merging window identifiers",
  );
  // `Option` so take() removes consumed entries without resizing the vec.
  // a toplevel a rect already names is taken, so no other rect pairs with it
  let mut unconsumed: Vec<Option<yip_capture::ToplevelInfo>> = toplevels
    .into_iter()
    .map(|t| {
      let named = rects
        .iter()
        .filter_map(|r| r.handle.as_ref()?.ext_identifier())
        .any(|id| id == t.identifier);
      (!named).then_some(t)
    })
    .collect();

  match_unique_pass(
    &mut rects,
    &mut unconsumed,
    |r, anchor| r.app_id == anchor.app_id && r.title == anchor.title,
    |t, anchor| t.app_id == anchor.app_id && t.title == anchor.title,
  );

  // pass 1's matches can leave a previously ambiguous app_id unique
  match_unique_pass(
    &mut rects,
    &mut unconsumed,
    |r, anchor| r.app_id == anchor.app_id,
    |t, anchor| t.app_id == anchor.app_id,
  );

  if tracing::enabled!(tracing::Level::TRACE) {
    for r in &rects {
      tracing::trace!(
          app_id = %r.app_id,
          title = %r.title,
          handle = ?r.handle,
          "rect match",
      );
    }
    for t in unconsumed.iter().flatten() {
      tracing::trace!(
          app_id = %t.app_id,
          title = %t.title,
          identifier = %t.identifier,
          "unmatched toplevel",
      );
    }
  }
  rects
}

/// pairs each unmatched rect with its one matching toplevel
///
/// the match is the one unconsumed toplevel sharing its key, made only when
/// both sides have exactly one candidate. only handles with an empty ext
/// identifier slot take part
#[cfg(target_os = "linux")]
fn match_unique_pass(
  rects: &mut [WindowRect],
  unconsumed: &mut [Option<yip_capture::ToplevelInfo>],
  rect_matches: impl Fn(&WindowRect, &WindowRect) -> bool,
  toplevel_matches: impl Fn(&yip_capture::ToplevelInfo, &WindowRect) -> bool,
) {
  fn unmatched(r: &WindowRect) -> bool {
    r.handle
      .as_ref()
      .is_some_and(WindowHandle::awaits_identifier)
  }
  for i in 0..rects.len() {
    let anchor = &rects[i];
    if !unmatched(anchor) {
      continue;
    }
    let rect_count = rects
      .iter()
      .filter(|r| unmatched(r) && rect_matches(r, anchor))
      .count();
    if rect_count != 1 {
      continue;
    }
    let mut candidates = unconsumed
      .iter_mut()
      .filter(|t| t.as_ref().is_some_and(|t| toplevel_matches(t, anchor)));
    let (Some(slot), None) = (candidates.next(), candidates.next()) else {
      // zero or more than one candidate toplevel: ambiguous, leave it
      continue;
    };
    let toplevel = slot.take().expect("the filter only yields filled slots");
    if let Some(handle) = &mut rects[i].handle {
      handle.fill_identifier(toplevel.identifier);
    }
  }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
  use super::*;
  use yip_capture::ToplevelInfo;

  fn rect(app: &str, title: &str) -> WindowRect {
    WindowRect {
      rect: yip_capture::Rect::from_xywh(0.0, 0.0, 100.0, 100.0),
      app_id: app.into(),
      title: title.into(),
      handle: Some(WindowHandle::Hyprland {
        address: "0x1".into(),
        identifier: None,
      }),
    }
  }

  fn identifier(r: &WindowRect) -> Option<&str> {
    r.handle.as_ref().and_then(WindowHandle::ext_identifier)
  }

  fn top(app: &str, title: &str, id: &str) -> ToplevelInfo {
    ToplevelInfo {
      identifier: id.into(),
      title: title.into(),
      app_id: app.into(),
    }
  }

  #[test]
  fn merge_identifiers_matches_by_app_id_and_title() {
    let rects = vec![rect("kitty", "vim"), rect("firefox", "news")];
    let tops = vec![
      top("firefox", "news", "fx-1"),
      top("kitty", "vim", "kitty-1"),
    ];
    let out = merge_identifiers(rects, tops);
    assert_eq!(identifier(&out[0]), Some("kitty-1"));
    assert_eq!(identifier(&out[1]), Some("fx-1"));
  }

  fn sway(app: &str, title: &str, id: &str) -> WindowRect {
    WindowRect {
      handle: Some(WindowHandle::Sway {
        con_id: 1,
        identifier: Some(id.into()),
      }),
      ..rect(app, title)
    }
  }

  #[test]
  fn merge_identifiers_never_swaps_a_reported_identifier() {
    // a snapshot taken before "b" mapped. "a" must not land on it too
    let rects = vec![sway("foot", "foot", "a"), sway("foot", "foot", "b")];
    let tops = vec![top("foot", "foot", "a")];
    let out = merge_identifiers(rects, tops);
    assert_eq!(identifier(&out[0]), Some("a"));
    assert_eq!(identifier(&out[1]), Some("b"));
  }

  #[test]
  fn merge_identifiers_skips_toplevels_a_rect_already_names() {
    // the sway rect names "a", so the hyprland-style rect must not pair
    // with it by app_id
    let rects = vec![sway("foot", "vim", "a"), rect("foot", "htop")];
    let tops = vec![top("foot", "vim", "a")];
    let out = merge_identifiers(rects, tops);
    assert_eq!(identifier(&out[0]), Some("a"));
    assert!(identifier(&out[1]).is_none());
  }

  #[test]
  fn merge_identifiers_leaves_unmatched_none() {
    // a rect with no wayland toplevel (e.g. xwayland, or missing from
    // ext-foreign-toplevel-list-v1) stays unmatched
    let rects = vec![rect("xterm", "shell")];
    let tops = vec![top("firefox", "news", "fx-1")];
    let out = merge_identifiers(rects, tops);
    assert!(identifier(&out[0]).is_none());
  }

  #[test]
  fn merge_identifiers_refuses_same_pair_on_both_sides() {
    // no-arbitrary-matching invariant: two windows sharing
    // (app_id, title) on both sides are indistinguishable, so both
    // stay unmatched
    let rects = vec![rect("kitty", "shell"), rect("kitty", "shell")];
    let tops = vec![top("kitty", "shell", "a"), top("kitty", "shell", "b")];
    let out = merge_identifiers(rects, tops);
    assert!(identifier(&out[0]).is_none());
    assert!(identifier(&out[1]).is_none());
  }

  #[test]
  fn merge_identifiers_refuses_arbitrary_pass1_match_then_unique_pass2() {
    // two Firefox windows. wayland reports both with the same bare
    // title. pass 1 must not consume one arbitrarily and let pass 2
    // pair the leftover, since both pairings would be arbitrary. both
    // stay unmatched
    let rects = vec![
      rect("firefox", "Mozilla Firefox"),
      rect("firefox", "GitHub — Mozilla Firefox"),
    ];
    let tops = vec![
      top("firefox", "Mozilla Firefox", "fx-a"),
      top("firefox", "Mozilla Firefox", "fx-b"),
    ];
    let out = merge_identifiers(rects, tops);
    assert!(identifier(&out[0]).is_none());
    assert!(identifier(&out[1]).is_none());
  }

  #[test]
  fn merge_identifiers_falls_back_to_app_id_when_title_differs() {
    // hyprctl's title is the live tab/page name while the ext Title is
    // the bare window name, so exact (app_id, title) misses. with one
    // window per app_id on each side, app_id alone disambiguates
    let rects = vec![
      rect(
        "firefox",
        "Forza Horizon 6 vs Samson - YouTube — Mozilla Firefox",
      ),
      rect("codium", "fart.png - yip - VSCodium"),
    ];
    let tops = vec![
      top("firefox", "Mozilla Firefox", "fx-1"),
      top("codium", "VSCodium", "codium-1"),
    ];
    let out = merge_identifiers(rects, tops);
    assert_eq!(identifier(&out[0]), Some("fx-1"));
    assert_eq!(identifier(&out[1]), Some("codium-1"));
  }

  #[test]
  fn merge_identifiers_app_id_fallback_skips_ambiguous_multi_window() {
    // two same-app_id windows with diverging titles on both sides are
    // indistinguishable, so both stay unmatched
    let rects = vec![rect("kitty", "vim:foo.rs"), rect("kitty", "shell:~/work")];
    let tops = vec![top("kitty", "kitty", "a"), top("kitty", "kitty", "b")];
    let out = merge_identifiers(rects, tops);
    assert!(identifier(&out[0]).is_none());
    assert!(identifier(&out[1]).is_none());
  }

  #[test]
  fn merge_identifiers_exact_match_wins_over_app_id_fallback() {
    // one app, two windows. one title matches across both sources.
    // pass 1 takes the exact match, freeing pass 2 to app_id-match the
    // remaining one-to-one pair
    let rects = vec![rect("kitty", "vim"), rect("kitty", "shell:dynamic")];
    let tops = vec![
      top("kitty", "kitty-default", "shell-id"),
      top("kitty", "vim", "vim-id"),
    ];
    let out = merge_identifiers(rects, tops);
    assert_eq!(identifier(&out[0]), Some("vim-id"));
    assert_eq!(identifier(&out[1]), Some("shell-id"));
  }
}
