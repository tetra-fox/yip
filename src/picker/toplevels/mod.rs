//! backend-agnostic toplevel enumeration. no portable wayland protocol
//! gives window bounds, so each compositor / host OS gets its own
//! sibling module under here (today: hyprland; future: sway, kwin,
//! windows). [`detect`] is the fan-out; trait-side callers stay neutral

use anyhow::Result;

#[cfg(target_os = "linux")]
mod hyprland;

/// one window's footprint in compositor VD (logical) pixels
#[derive(Clone, Debug)]
pub(crate) struct WindowRect {
    /// `(x, y, width, height)`. width/height > 0
    pub vd_rect: (f64, f64, f64, f64),
    /// Wayland app_id / X11 WM_CLASS / Win32 window class. reserved for
    /// the planned hover tooltip; hit-test only uses `vd_rect` today
    #[allow(dead_code)]
    pub app_id: String,
    #[allow(dead_code)]
    pub title: String,
    /// ext-foreign-toplevel-list-v1 identifier when [`merge_identifiers`]
    /// could match this rect 1-to-1 with a wayland toplevel by
    /// `(app_id, title)`. `None` for unmatched / ambiguous cases
    pub identifier: Option<String>,
    /// compositor-native handle when the backend can provide one.
    /// Hyprland fills this from hyprctl's `address` field; other
    /// backends leave it `None`. Picker hands this through to the
    /// capturer which uses it with `hyprland-toplevel-export-v1`,
    /// bypassing the (app_id, title) matching entirely
    pub hyprland_address: Option<String>,
}

impl WindowRect {
    pub(crate) fn contains(&self, x: f64, y: f64) -> bool {
        let (rx, ry, rw, rh) = self.vd_rect;
        x >= rx && x < rx + rw && y >= ry && y < ry + rh
    }
}

/// backends return visible toplevels in **z-order, topmost first** -
/// hit-tests pick the first match
pub(crate) trait WindowSource {
    /// called once at picker entry (picker freezes the UI under a
    /// screenshot, so re-querying mid-session would be pointless)
    fn list(&self) -> Result<Vec<WindowRect>>;
}

/// returns `None` when no compositor backend matches the current env -
/// window-mode then silently degrades to per-monitor fallback. each
/// backend's own `detect()` is responsible for sniffing whatever env var
/// or socket path tells it whether to claim this session
pub(crate) fn detect() -> Option<Box<dyn WindowSource>> {
    #[cfg(target_os = "linux")]
    {
        if let Some(src) = hyprland::detect() {
            return Some(src);
        }
        // future: sway::detect(), kwin::detect(), gnome::detect() (portal)
    }
    None
}

/// associate hyprctl-style rects with wayland identifiers. matches in
/// two passes; each pass only commits a match when it's 1-to-1 on both
/// sides, so multiple windows of the same app never get paired by
/// arbitrary iteration order:
///
/// 1. exact `(app_id, title)` pair, when the pair appears exactly once
///    in each list. handles the common case where hyprctl and wayland
///    agree on both fields.
/// 2. `app_id` alone, when the app_id appears in exactly one unmatched
///    rect AND exactly one unmatched toplevel. covers the case where
///    hyprctl reports a live page title ("X - Mozilla Firefox") while
///    `ext-foreign-toplevel-list-v1`'s Title event holds the bare
///    window name ("Mozilla Firefox").
///
/// any remaining ambiguity (two Firefox windows with the same wayland
/// title, two same-(app, title) pairs hyprctl side, etc.) stays
/// unmatched and the pipeline falls back to crop. wayland gives us no
/// way to distinguish same-(app_id, title) windows, so matching one
/// arbitrarily would silently capture the wrong window
pub(crate) fn merge_identifiers(
    rects: Vec<WindowRect>,
    toplevels: Vec<crate::capture::ToplevelInfo>,
) -> Vec<WindowRect> {
    tracing::debug!(
        rects = rects.len(),
        toplevels = toplevels.len(),
        "merge_identifiers",
    );
    let mut rects = rects;
    // `Option` so we can take() entries out as they get consumed without
    // resizing the vec (preserves positional matching)
    let mut unconsumed: Vec<Option<crate::capture::ToplevelInfo>> =
        toplevels.into_iter().map(Some).collect();

    // pass 1: exact (app_id, title), only when 1-to-1
    for i in 0..rects.len() {
        if rects[i].identifier.is_some() {
            continue;
        }
        let rect_pair_count = rects
            .iter()
            .filter(|r| {
                r.identifier.is_none() && r.app_id == rects[i].app_id && r.title == rects[i].title
            })
            .count();
        if rect_pair_count != 1 {
            continue;
        }
        let candidates: Vec<usize> = unconsumed
            .iter()
            .enumerate()
            .filter(|(_, t)| {
                t.as_ref()
                    .is_some_and(|t| t.app_id == rects[i].app_id && t.title == rects[i].title)
            })
            .map(|(idx, _)| idx)
            .collect();
        if candidates.len() != 1 {
            continue;
        }
        rects[i].identifier = Some(unconsumed[candidates[0]].take().unwrap().identifier);
    }

    // pass 2: app_id alone, only when 1-to-1 among the still-unmatched
    // entries on each side. counts are recomputed per rect because
    // earlier matches in this pass can reduce both sides' remaining
    // counts to 1
    for i in 0..rects.len() {
        if rects[i].identifier.is_some() {
            continue;
        }
        let app = rects[i].app_id.clone();
        let rect_count = rects
            .iter()
            .filter(|r| r.identifier.is_none() && r.app_id == app)
            .count();
        if rect_count != 1 {
            continue;
        }
        let candidates: Vec<usize> = unconsumed
            .iter()
            .enumerate()
            .filter(|(_, t)| t.as_ref().is_some_and(|t| t.app_id == app))
            .map(|(idx, _)| idx)
            .collect();
        if candidates.len() != 1 {
            continue;
        }
        rects[i].identifier = Some(unconsumed[candidates[0]].take().unwrap().identifier);
    }

    if tracing::enabled!(tracing::Level::TRACE) {
        for r in &rects {
            tracing::trace!(
                app_id = %r.app_id,
                title = %r.title,
                identifier = ?r.identifier,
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture::ToplevelInfo;

    fn rect(app: &str, title: &str) -> WindowRect {
        WindowRect {
            vd_rect: (0.0, 0.0, 100.0, 100.0),
            app_id: app.into(),
            title: title.into(),
            identifier: None,
            hyprland_address: None,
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
        assert_eq!(out[0].identifier.as_deref(), Some("kitty-1"));
        assert_eq!(out[1].identifier.as_deref(), Some("fx-1"));
    }

    #[test]
    fn merge_identifiers_leaves_unmatched_none() {
        // hyprctl reports a window the wayland list didn't have. happens
        // when the window's xwayland or otherwise missing from
        // ext-foreign-toplevel-list-v1
        let rects = vec![rect("xterm", "shell")];
        let tops = vec![top("firefox", "news", "fx-1")];
        let out = merge_identifiers(rects, tops);
        assert!(out[0].identifier.is_none());
    }

    #[test]
    fn merge_identifiers_refuses_same_pair_on_both_sides() {
        // pins the no-arbitrary-matching invariant: when two windows
        // share the same (app_id, title) AND two wayland toplevels do
        // too, we cannot tell which is which. matching one arbitrarily
        // by iteration order would silently capture the wrong window
        // half the time, so both rects MUST stay unmatched and the
        // pipeline falls back to crop
        let rects = vec![rect("kitty", "shell"), rect("kitty", "shell")];
        let tops = vec![top("kitty", "shell", "a"), top("kitty", "shell", "b")];
        let out = merge_identifiers(rects, tops);
        assert!(out[0].identifier.is_none());
        assert!(out[1].identifier.is_none());
    }

    #[test]
    fn merge_identifiers_refuses_arbitrary_pass1_match_then_unique_pass2() {
        // user-reported: two Firefox windows, one happens to have title
        // "Mozilla Firefox" (matches wayland's bare title) and the other
        // has "GitHub — Mozilla Firefox". the OLD pass-1 greedily
        // consumed an arbitrary toplevel for the exact-matching rect,
        // then pass-2 paired the remaining one with the GitHub rect.
        // both pairings are arbitrary because wayland reports both
        // toplevels with the same title -- so both rects MUST stay
        // unmatched
        let rects = vec![
            rect("firefox", "Mozilla Firefox"),
            rect("firefox", "GitHub — Mozilla Firefox"),
        ];
        let tops = vec![
            top("firefox", "Mozilla Firefox", "fx-a"),
            top("firefox", "Mozilla Firefox", "fx-b"),
        ];
        let out = merge_identifiers(rects, tops);
        assert!(out[0].identifier.is_none());
        assert!(out[1].identifier.is_none());
    }

    #[test]
    fn merge_identifiers_falls_back_to_app_id_when_title_differs() {
        // pins the user-reported bug: hyprctl's `title` field carries
        // the live tab/page name while ext-foreign-toplevel-list-v1's
        // Title holds the bare window name, so exact (app_id, title)
        // misses. with one window per app_id on each side, app_id
        // alone is enough to disambiguate
        let rects = vec![
            rect(
                "firefox",
                "Forza Horizon 6 vs Samson - YouTube — Mozilla Firefox",
            ),
            rect("codium", "fart.png - awrf - VSCodium"),
        ];
        let tops = vec![
            top("firefox", "Mozilla Firefox", "fx-1"),
            top("codium", "VSCodium", "codium-1"),
        ];
        let out = merge_identifiers(rects, tops);
        assert_eq!(out[0].identifier.as_deref(), Some("fx-1"));
        assert_eq!(out[1].identifier.as_deref(), Some("codium-1"));
    }

    #[test]
    fn merge_identifiers_app_id_fallback_skips_ambiguous_multi_window() {
        // two windows of the same app_id with diverging titles on both
        // sides. no way to know which is which, so leave both unmatched
        // and let the crop fallback handle them. picking the wrong one
        // here would silently capture a different window from the user's
        // pointed-at choice
        let rects = vec![rect("kitty", "vim:foo.rs"), rect("kitty", "shell:~/work")];
        let tops = vec![top("kitty", "kitty", "a"), top("kitty", "kitty", "b")];
        let out = merge_identifiers(rects, tops);
        assert!(out[0].identifier.is_none());
        assert!(out[1].identifier.is_none());
    }

    #[test]
    fn merge_identifiers_exact_match_wins_over_app_id_fallback() {
        // one app has two windows; one has matching title across both
        // sources, the other doesn't. pass 1 takes the exact match,
        // freeing pass 2 to do app_id-alone matching on the remaining
        // one-to-one pair
        let rects = vec![rect("kitty", "vim"), rect("kitty", "shell:dynamic")];
        let tops = vec![
            top("kitty", "kitty-default", "shell-id"),
            top("kitty", "vim", "vim-id"),
        ];
        let out = merge_identifiers(rects, tops);
        assert_eq!(out[0].identifier.as_deref(), Some("vim-id"));
        assert_eq!(out[1].identifier.as_deref(), Some("shell-id"));
    }
}
