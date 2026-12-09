//! sway IPC backend for toplevel enumeration
//!
//! reads the container tree over `$SWAYSOCK`. sway 1.11 and later report each
//! view's ext-foreign-toplevel-list identifier there, which pairs a rect with
//! its toplevel exactly. capturing that toplevel needs sway 1.12, the first
//! with ext-foreign-toplevel-image-capture-source-manager-v1

use std::os::unix::net::UnixStream;

use anyhow::{Context, Result};
use swayipc::{Connection, Node, NodeType};

use super::{WindowRect, WindowSource};
use yip_capture::WindowHandle;
use yip_capture::wait::COMPOSITOR_TIMEOUT;

/// the running sway instance's IPC socket
pub struct SwaySource {
  conn: Connection,
}

impl SwaySource {
  /// connects to the instance `$SWAYSOCK` names
  pub fn connect() -> Result<Self> {
    let stream: UnixStream = Connection::new()
      .context("connecting to sway's IPC socket")?
      .into();
    stream.set_read_timeout(Some(COMPOSITOR_TIMEOUT))?;
    stream.set_write_timeout(Some(COMPOSITOR_TIMEOUT))?;
    Ok(Self {
      conn: stream.into(),
    })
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
    let views = stacked_views(tree);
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

/// the visible views in `tree`, topmost first
fn stacked_views(tree: Node) -> Vec<Node> {
  let global_fullscreen = tree.iter().any(|n| n.fullscreen_mode == Some(2));
  let mut views = Vec::new();
  collect_views(tree, Layer::Tiled, global_fullscreen, &mut views);
  let total = views.len();
  views.retain(|(_, n)| {
    n.visible == Some(true) && n.window_rect.width > 0 && n.window_rect.height > 0
  });
  // stable, so each layer keeps the focus order
  views.sort_by_key(|&(layer, _)| layer);
  tracing::debug!(total, visible = views.len(), "sway windows");
  views.into_iter().map(|(_, n)| n).collect()
}

/// the layers sway draws views in, topmost first
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Layer {
  /// floating on a workspace that shows a fullscreen view. the only such
  /// views left visible are its dialogs, which sway draws above it
  OverFullscreen,
  Fullscreen,
  Floating,
  Tiled,
}

/// moves the views under `node` into `out` with their layer, in focus order
///
/// siblings go in sway's focus order, most recent first. sway has no
/// stacking order over IPC, so focus stands in for it as on hyprland.
/// `over_fullscreen` is set under a workspace showing a fullscreen view
fn collect_views(
  mut node: Node,
  layer: Layer,
  over_fullscreen: bool,
  out: &mut Vec<(Layer, Node)>,
) {
  let layer = if node.fullscreen_mode.unwrap_or(0) == 0 {
    layer
  } else {
    Layer::Fullscreen
  };
  let is_view = matches!(node.node_type, NodeType::Con | NodeType::FloatingCon)
    && node.nodes.is_empty()
    && node.floating_nodes.is_empty();
  if is_view {
    out.push((layer, node));
    return;
  }
  let over_fullscreen = over_fullscreen
    || (node.node_type == NodeType::Workspace
      && node.iter().any(|n| n.fullscreen_mode.unwrap_or(0) != 0));
  let floating = if over_fullscreen {
    Layer::OverFullscreen
  } else {
    Layer::Floating
  };
  for (mut children, layer) in [
    (std::mem::take(&mut node.floating_nodes), floating),
    (std::mem::take(&mut node.nodes), layer),
  ] {
    children.sort_by_key(|c| {
      node
        .focus
        .iter()
        .position(|&id| id == c.id)
        .unwrap_or(usize::MAX)
    });
    for child in children {
      collect_views(child, layer, over_fullscreen, out);
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  /// a node whose focus order is its tiled children, then its floating ones
  fn node(id: i64, kind: &str, fullscreen: u8, nodes: Vec<Node>, floating: Vec<Node>) -> Node {
    let rect = serde_json::json!({ "x": 0, "y": 0, "width": 100, "height": 100 });
    let focus: Vec<i64> = nodes.iter().chain(&floating).map(|n| n.id).collect();
    let view = nodes.is_empty() && floating.is_empty();
    serde_json::from_value(serde_json::json!({
      "id": id,
      "type": kind,
      "border": "none",
      "current_border_width": 0,
      "layout": "splith",
      "orientation": "none",
      "rect": rect,
      "window_rect": rect,
      "deco_rect": rect,
      "geometry": rect,
      "urgent": false,
      "focused": false,
      "focus": focus,
      "nodes": nodes,
      "floating_nodes": floating,
      "sticky": false,
      "marks": [],
      "fullscreen_mode": fullscreen,
      "visible": view.then_some(true),
    }))
    .expect("a valid sway node")
  }

  fn ids(views: &[Node]) -> Vec<i64> {
    views.iter().map(|n| n.id).collect()
  }

  #[test]
  fn dialogs_stack_over_their_fullscreen_view() {
    // the fullscreen browser has focus over its file dialog, and a floating
    // view on another output reaches onto this one
    let browser = node(10, "con", 1, vec![], vec![]);
    let dialog = node(11, "floating_con", 0, vec![], vec![]);
    let ws1 = node(2, "workspace", 0, vec![browser], vec![dialog]);
    let other = node(21, "floating_con", 0, vec![], vec![]);
    let tiled = node(22, "con", 0, vec![], vec![]);
    let ws2 = node(3, "workspace", 0, vec![tiled], vec![other]);
    let out1 = node(4, "output", 0, vec![ws1], vec![]);
    let out2 = node(5, "output", 0, vec![ws2], vec![]);
    let root = node(1, "root", 0, vec![out1, out2], vec![]);
    assert_eq!(ids(&stacked_views(root)), [11, 10, 21, 22]);
  }
}
