//! backend-agnostic toplevel enumeration. no portable wayland protocol
//! gives window bounds, so each compositor/host gets its own sibling
//! module here (today: hyprland). [`detect`] is the fan-out

use anyhow::Result;

#[cfg(target_os = "linux")]
mod hyprland;

/// one window's footprint in compositor VD (logical) pixels
#[derive(Clone, Debug)]
pub(crate) struct WindowRect {
    /// `(x, y, width, height)`. width/height > 0
    pub vd_rect: (f64, f64, f64, f64),
    /// Wayland app_id / X11 WM_CLASS / Win32 window class. reserved for a
    /// planned hover tooltip; the hit-test only uses `vd_rect`
    #[allow(dead_code)]
    pub app_id: String,
    #[allow(dead_code)]
    pub title: String,
    /// ext-foreign-toplevel-list-v1 identifier when [`merge_identifiers`]
    /// matched this rect 1-to-1 with a toplevel by `(app_id, title)`.
    /// `None` for unmatched/ambiguous cases
    pub identifier: Option<String>,
    /// compositor-native handle when the backend can provide one. Hyprland
    /// fills it from hyprctl's `address`; the picker hands it to the
    /// capturer for `hyprland-toplevel-export-v1`, bypassing (app_id,
    /// title) matching
    pub hyprland_address: Option<String>,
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
    fn list(&self) -> Result<Vec<WindowRect>>;
}

/// `None` when no compositor backend matches the env, leaving window-mode
/// on the per-monitor fallback. each backend's `detect()` sniffs its own
/// env var or socket
pub(crate) fn detect() -> Option<Box<dyn WindowSource>> {
    #[cfg(target_os = "linux")]
    {
        if let Some(src) = hyprland::detect() {
            return Some(src);
        }
    }
    None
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
    // `Option` so take() removes consumed entries without resizing the vec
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
    // entries. counts are recomputed per rect since earlier matches in
    // this pass can drop a side's remaining count to 1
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
        // a rect with no wayland toplevel (e.g. xwayland, or missing from
        // ext-foreign-toplevel-list-v1) stays unmatched
        let rects = vec![rect("xterm", "shell")];
        let tops = vec![top("firefox", "news", "fx-1")];
        let out = merge_identifiers(rects, tops);
        assert!(out[0].identifier.is_none());
    }

    #[test]
    fn merge_identifiers_refuses_same_pair_on_both_sides() {
        // no-arbitrary-matching invariant: two windows sharing
        // (app_id, title) on both sides are indistinguishable, so both
        // stay unmatched and fall back to crop
        let rects = vec![rect("kitty", "shell"), rect("kitty", "shell")];
        let tops = vec![top("kitty", "shell", "a"), top("kitty", "shell", "b")];
        let out = merge_identifiers(rects, tops);
        assert!(out[0].identifier.is_none());
        assert!(out[1].identifier.is_none());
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
        assert!(out[0].identifier.is_none());
        assert!(out[1].identifier.is_none());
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
        assert_eq!(out[0].identifier.as_deref(), Some("fx-1"));
        assert_eq!(out[1].identifier.as_deref(), Some("codium-1"));
    }

    #[test]
    fn merge_identifiers_app_id_fallback_skips_ambiguous_multi_window() {
        // two same-app_id windows with diverging titles on both sides are
        // indistinguishable, so both stay unmatched and fall back to crop
        let rects = vec![rect("kitty", "vim:foo.rs"), rect("kitty", "shell:~/work")];
        let tops = vec![top("kitty", "kitty", "a"), top("kitty", "kitty", "b")];
        let out = merge_identifiers(rects, tops);
        assert!(out[0].identifier.is_none());
        assert!(out[1].identifier.is_none());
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
        assert_eq!(out[0].identifier.as_deref(), Some("vim-id"));
        assert_eq!(out[1].identifier.as_deref(), Some("shell-id"));
    }
}
