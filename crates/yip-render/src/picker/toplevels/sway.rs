//! sway IPC backend for toplevel enumeration
//!
//! reads the container tree over `$SWAYSOCK`. sway 1.11 and later report each
//! view's ext-foreign-toplevel-list identifier there, which pairs a rect with
//! its capture source exactly. toplevel capture arrived in sway 1.12, so on
//! 1.11 [`super::merge_identifiers`] drops the identifier and a window
//! records as the region it covers

use anyhow::{Context, Result};
use swayipc::{Connection, Node, NodeType};

use super::{WindowRect, WindowSource};
use yip_capture::WindowHandle;

/// the running sway instance's IPC socket
pub struct SwaySource {
  conn: Connection,
}

impl SwaySource {
  /// connects to the instance `$SWAYSOCK` names
  pub fn connect() -> Result<Self> {
    let conn = Connection::new().context("connecting to sway's IPC socket")?;
    Ok(Self { conn })
  }

  /// returns the current content rect of container `con_id` in global
  /// logical pixels
  pub fn window_rect(&mut self, con_id: i64) -> Result<yip_capture::Rect> {
    let tree = self.conn.get_tree().context("swaymsg get_tree")?;
    tree
      .find(|n| n.id == con_id)
      .map(|n| content_rect(&n))
      .with_context(|| format!("sway container {con_id} is gone"))
  }

  /// returns the name of the focused output
  pub fn focused_output(&mut self) -> Result<String> {
    self
      .conn
      .get_outputs()
      .context("swaymsg get_outputs")?
      .into_iter()
      .find(|o| o.focused)
      .map(|o| o.name)
      .context("sway reports no focused output")
  }
}

pub(super) fn detect() -> Option<Box<dyn WindowSource>> {
  match SwaySource::connect() {
    Ok(source) => {
      tracing::debug!("window source is sway");
      Some(Box::new(source))
    }
    Err(e) => {
      tracing::debug!("sway window list unavailable: {e:#}");
      None
    }
  }
}

/// a view's content box, which is what toplevel capture returns
///
/// `window_rect` is relative to `rect`, which already leaves out the titlebar
fn content_rect(n: &Node) -> yip_capture::Rect {
  yip_capture::Rect::from_xywh(
    (n.rect.x + n.window_rect.x).into(),
    (n.rect.y + n.window_rect.y).into(),
    n.window_rect.width.into(),
    n.window_rect.height.into(),
  )
}

impl WindowSource for SwaySource {
  fn list(mut self: Box<Self>) -> Result<Vec<WindowRect>> {
    let tree = self.conn.get_tree().context("swaymsg get_tree")?;
    let mut views = Vec::new();
    collect_views(tree, &mut views);
    let total = views.len();
    views
      .retain(|n| n.visible == Some(true) && n.window_rect.width > 0 && n.window_rect.height > 0);
    // a fullscreen view covers its workspace, so it goes above the rest.
    // the sort is stable, keeping the focus order within each group
    views.sort_by_key(|n| n.fullscreen_mode.unwrap_or(0) == 0);
    tracing::debug!(total, visible = views.len(), "sway windows");
    Ok(
      views
        .into_iter()
        .map(|n| WindowRect {
          rect: content_rect(&n),
          // xwayland views have a class instead
          app_id: n
            .app_id
            .or_else(|| n.window_properties?.class)
            .unwrap_or_default(),
          title: n.name.unwrap_or_default(),
          handle: Some(WindowHandle::Sway {
            con_id: n.id,
            identifier: n.foreign_toplevel_identifier,
          }),
        })
        .collect(),
    )
  }
}

/// moves the views under `node` into `out`, topmost first
///
/// floating children sit above tiled ones, and siblings go in sway's focus
/// order, most recent first. sway has no stacking order over IPC, so focus
/// stands in for it as on hyprland
fn collect_views(mut node: Node, out: &mut Vec<Node>) {
  let is_view = matches!(node.node_type, NodeType::Con | NodeType::FloatingCon)
    && node.nodes.is_empty()
    && node.floating_nodes.is_empty();
  if is_view {
    out.push(node);
    return;
  }
  for mut children in [
    std::mem::take(&mut node.floating_nodes),
    std::mem::take(&mut node.nodes),
  ] {
    children.sort_by_key(|c| {
      node
        .focus
        .iter()
        .position(|&id| id == c.id)
        .unwrap_or(usize::MAX)
    });
    for child in children {
      collect_views(child, out);
    }
  }
}
