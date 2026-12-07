//! backend-agnostic toplevel enumeration. no portable wayland protocol
//! gives window bounds, so each compositor or host gets its own sibling
//! module here. [`detect`] is the fan-out

use anyhow::Result;

use yip_capture::WindowHandle;

#[cfg(target_os = "linux")]
pub(super) mod hyprland;
#[cfg(target_os = "linux")]
mod kwin;

#[cfg(target_os = "windows")]
mod windows;

/// one window's footprint in compositor VD (logical) pixels
#[derive(Clone, Debug)]
pub(crate) struct WindowRect {
  /// `(x, y, width, height)`. width/height > 0
  pub vd_rect: (f64, f64, f64, f64),
  /// Wayland app_id / X11 WM_CLASS / Win32 window class. with `title`,
  /// the key [`merge_identifiers`] pairs this rect with a wayland toplevel on
  #[cfg_attr(
    not(target_os = "linux"),
    expect(dead_code, reason = "only merge_identifiers reads it")
  )]
  pub app_id: String,
  #[cfg_attr(
    not(target_os = "linux"),
    expect(dead_code, reason = "only merge_identifiers reads it")
  )]
  pub title: String,
  /// what the picker hands to `capture_toplevel` when this rect is
  /// clicked. a hyprland handle's ext identifier starts `None` and
  /// [`merge_identifiers`] fills it
  pub handle: Option<WindowHandle>,
}

impl WindowRect {
  pub(crate) fn contains(&self, x: f64, y: f64) -> bool {
    let (rx, ry, rw, rh) = self.vd_rect;
    x >= rx && x < rx + rw && y >= ry && y < ry + rh
  }
}

/// backends return visible toplevels in z-order, topmost first; hit-tests
/// pick the first match
pub(crate) trait WindowSource {
  /// called once at picker entry; the picker freezes the UI under a
  /// screenshot, so re-querying mid-session is pointless
  fn list(self: Box<Self>) -> Result<Vec<WindowRect>>;
}

/// `None` when no compositor backend matches the env, leaving window-mode
/// on the per-monitor fallback. each linux backend's `detect()` sniffs its
/// own env var or socket. win32 always has a source
#[cfg_attr(
  target_os = "windows",
  expect(
    clippy::unnecessary_wraps,
    reason = "the linux backends can find no compositor"
  )
)]
pub(crate) fn detect() -> Option<Box<dyn WindowSource>> {
  #[cfg(target_os = "linux")]
  {
    hyprland::detect().or_else(kwin::detect)
  }
  #[cfg(target_os = "windows")]
  {
    Some(windows::detect())
  }
}

/// associate hyprctl-style rects with wayland identifiers in two passes.
/// each pass commits a match only when it's 1-to-1 on both sides, so
/// same-app windows never pair by arbitrary iteration order:
///
/// 1. exact `(app_id, title)`, when the pair appears exactly once on each
///    side
/// 2. `app_id` alone, when it appears in exactly one unmatched rect and
///    one unmatched toplevel. covers hyprctl reporting a live page title
///    ("X - Mozilla Firefox") while the ext Title is the bare window name
///
/// remaining ambiguity stays unmatched and falls back to crop: wayland
/// can't distinguish same-(app_id, title) windows, so an arbitrary match
/// could capture the wrong one
#[cfg(target_os = "linux")]
pub(crate) fn merge_identifiers(
  mut rects: Vec<WindowRect>,
  toplevels: Vec<yip_capture::ToplevelInfo>,
) -> Vec<WindowRect> {
  tracing::debug!(
    rects = rects.len(),
    toplevels = toplevels.len(),
    "merge_identifiers",
  );
  // `Option` so take() removes consumed entries without resizing the vec
  let mut unconsumed: Vec<Option<yip_capture::ToplevelInfo>> =
    toplevels.into_iter().map(Some).collect();

  // pass 1: exact (app_id, title), only when the pair is 1-to-1 on both sides
  match_unique_pass(
    &mut rects,
    &mut unconsumed,
    |r, anchor| r.app_id == anchor.app_id && r.title == anchor.title,
    |t, anchor| t.app_id == anchor.app_id && t.title == anchor.title,
  );

  // pass 2: app_id alone, only when 1-to-1 among the still-unmatched
  // entries. covers hyprctl reporting a live page title while the ext
  // Title is the bare window name. pass 1's matches already narrowed the
  // field, so a previously-ambiguous app_id can now be unique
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

/// one matching pass over the still-unmatched rects. `rect_matches` counts
/// how many unmatched rects share an anchor rect's key, `toplevel_matches`
/// finds the unconsumed toplevels with that key; a rect is paired only when
/// both sides have exactly one candidate, so same-key windows never pair by
/// arbitrary iteration order. matched toplevels are `take`n out of
/// `unconsumed` so later rects (and the next pass) can't reuse them.
/// only hyprland rects without an identifier take part, since the ext
/// identifier only has a slot in that handle
#[cfg(target_os = "linux")]
fn match_unique_pass(
  rects: &mut [WindowRect],
  unconsumed: &mut [Option<yip_capture::ToplevelInfo>],
  rect_matches: impl Fn(&WindowRect, &WindowRect) -> bool,
  toplevel_matches: impl Fn(&yip_capture::ToplevelInfo, &WindowRect) -> bool,
) {
  const fn unmatched(r: &WindowRect) -> bool {
    matches!(
      r.handle,
      Some(WindowHandle::Hyprland {
        identifier: None,
        ..
      })
    )
  }
  for i in 0..rects.len() {
    // snapshot the anchor so the counting iteration below can borrow
    // `rects` immutably without conflicting with the `rects[i]` read.
    // its handle moves out so a match can write it back with the identifier
    let mut anchor = rects[i].clone();
    let Some(WindowHandle::Hyprland {
      address,
      identifier: None,
    }) = anchor.handle.take()
    else {
      continue;
    };
    let rect_count = rects
      .iter()
      .filter(|r| unmatched(r) && rect_matches(r, &anchor))
      .count();
    if rect_count != 1 {
      continue;
    }
    let mut candidates = unconsumed
      .iter_mut()
      .filter(|t| t.as_ref().is_some_and(|t| toplevel_matches(t, &anchor)));
    let (Some(slot), None) = (candidates.next(), candidates.next()) else {
      // zero or more than one candidate toplevel: ambiguous, leave it
      continue;
    };
    rects[i].handle = Some(WindowHandle::Hyprland {
      address,
      identifier: Some(slot.take().unwrap().identifier),
    });
  }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
  use super::*;
  use yip_capture::ToplevelInfo;

  fn rect(app: &str, title: &str) -> WindowRect {
    WindowRect {
      vd_rect: (0.0, 0.0, 100.0, 100.0),
      app_id: app.into(),
      title: title.into(),
      handle: Some(WindowHandle::Hyprland {
        address: "0x1".into(),
        identifier: None,
      }),
    }
  }

  fn identifier(r: &WindowRect) -> Option<&str> {
    match &r.handle {
      Some(WindowHandle::Hyprland { identifier, .. }) => identifier.as_deref(),
      other => panic!("expected a hyprland handle, got {other:?}"),
    }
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
    // stay unmatched and fall back to crop
    let rects = vec![rect("kitty", "shell"), rect("kitty", "shell")];
    let tops = vec![top("kitty", "shell", "a"), top("kitty", "shell", "b")];
    let out = merge_identifiers(rects, tops);
    assert!(identifier(&out[0]).is_none());
    assert!(identifier(&out[1]).is_none());
  }

  #[test]
  fn merge_identifiers_refuses_arbitrary_pass1_match_then_unique_pass2() {
    // two Firefox windows; wayland reports both with the same bare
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
    // the bare window name, so exact (app_id, title) misses; with one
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
    // indistinguishable, so both stay unmatched and fall back to crop
    let rects = vec![rect("kitty", "vim:foo.rs"), rect("kitty", "shell:~/work")];
    let tops = vec![top("kitty", "kitty", "a"), top("kitty", "kitty", "b")];
    let out = merge_identifiers(rects, tops);
    assert!(identifier(&out[0]).is_none());
    assert!(identifier(&out[1]).is_none());
  }

  #[test]
  fn merge_identifiers_exact_match_wins_over_app_id_fallback() {
    // one app, two windows; one title matches across both sources.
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
