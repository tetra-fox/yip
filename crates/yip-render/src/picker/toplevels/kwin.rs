//! KWin backend for toplevel enumeration
//!
//! reads every window's frame geometry, state and desktop/activity
//! membership from `org_kde_plasma_window_management`, then orders them
//! with its `get_stacking_order` snapshot

use std::time::Instant;

use anyhow::{Context, Result, bail};
use wayland_client::{
  Connection, Dispatch, EventQueue, QueueHandle,
  globals::{GlobalList, GlobalListContents, registry_queue_init},
  protocol::wl_registry,
};
use wayland_protocols_plasma::plasma_virtual_desktop::client::{
  org_kde_plasma_virtual_desktop::{self, OrgKdePlasmaVirtualDesktop},
  org_kde_plasma_virtual_desktop_management::{self, OrgKdePlasmaVirtualDesktopManagement},
};
use wayland_protocols_plasma::plasma_window_management::client::{
  org_kde_plasma_stacking_order::{self, OrgKdePlasmaStackingOrder},
  org_kde_plasma_window::{self, OrgKdePlasmaWindow},
  org_kde_plasma_window_management::{self, OrgKdePlasmaWindowManagement, State as WindowState},
};

use super::{WindowRect, WindowSource};
use yip_capture::WindowHandle;
use yip_capture::wait::{self, COMPOSITOR_TIMEOUT};

const WINDOW_MANAGEMENT: &str = "org_kde_plasma_window_management";

pub(super) fn detect() -> Option<Box<dyn WindowSource>> {
  let conn = match Connection::connect_to_env() {
    Ok(conn) => conn,
    Err(e) => {
      tracing::debug!("no wayland connection for the kwin window list: {e}");
      return None;
    }
  };
  let (globals, queue) = match registry_queue_init::<State>(&conn) {
    Ok(init) => init,
    Err(e) => {
      tracing::debug!("no wayland registry for the kwin window list: {e}");
      return None;
    }
  };
  let advertised = globals
    .contents()
    .with_list(|list| list.iter().any(|g| g.interface == WINDOW_MANAGEMENT));
  if !advertised {
    tracing::debug!("no {WINDOW_MANAGEMENT} global, no window source");
    return None;
  }
  tracing::debug!("window source is kwin");
  Some(Box::new(KwinSource {
    conn,
    globals,
    queue,
  }))
}

struct KwinSource {
  conn: Connection,
  globals: GlobalList,
  queue: EventQueue<State>,
}

impl WindowSource for KwinSource {
  fn list(mut self: Box<Self>) -> Result<Vec<WindowRect>> {
    let qh = self.queue.handle();
    // 17 for get_stacking_order. 18 is the newest the crate's xml knows
    let mgr: OrgKdePlasmaWindowManagement = self
      .globals
      .bind(&qh, 17..=18, ())
      .with_context(|| format!("binding {WINDOW_MANAGEMENT}"))?;
    let _desktops: OrgKdePlasmaVirtualDesktopManagement = self
      .globals
      .bind(&qh, 1..=2, ())
      .context("binding org_kde_plasma_virtual_desktop_management")?;

    let mut state = State::default();
    // the first roundtrip delivers window_with_uuid for every mapped window
    // and desktop_created for every desktop. the requests those handlers send
    // need more roundtrips, and windows mapped meanwhile add more
    let deadline = Instant::now() + COMPOSITOR_TIMEOUT;
    loop {
      wait::roundtrip(&self.conn, &mut self.queue, &mut state)
        .context("reading kwin's window list")?;
      if !state.pending() {
        break;
      }
      if Instant::now() >= deadline {
        bail!(
          "kwin's windows were still changing after {}s",
          COMPOSITOR_TIMEOUT.as_secs()
        );
      }
    }

    mgr.get_stacking_order(&qh, ());
    wait::wait_for(
      &mut self.queue,
      &mut state,
      "send its stacking order",
      |state| state.stacking_done,
    )?;
    let activity = if state.windows.iter().any(|w| !w.activities.is_empty()) {
      Some(current_activity()?)
    } else {
      None
    };
    let active_desktops: Vec<&str> = state
      .desktops
      .iter()
      .filter(|d| d.is_active())
      .map(|d| d.id.as_str())
      .collect();
    tracing::debug!(
      windows = state.windows.len(),
      ?active_desktops,
      ?activity,
      "kwin window state read",
    );
    let rects = visible_topmost_first(
      state.windows,
      &state.stacking,
      &active_desktops,
      activity.as_deref(),
    );
    tracing::debug!(count = rects.len(), "kwin windows");
    for r in &rects {
      tracing::trace!(
        app_id = %r.app_id,
        title = %r.title,
        rect = ?r.rect,
        handle = ?r.handle,
        "kwin window",
      );
    }
    Ok(rects)
  }
}

/// kactivitymanagerd's `org.kde.ActivityManager.Activities` interface
#[zbus::proxy(
  interface = "org.kde.ActivityManager.Activities",
  default_path = "/ActivityManager/Activities"
)]
trait Activities {
  /// returns the current activity's id
  fn current_activity(&self) -> zbus::Result<String>;
}

/// returns kactivitymanagerd's current activity id
///
/// in the format KWin uses in `activity_entered`
fn current_activity() -> Result<String> {
  const SERVICE: &str = "org.kde.ActivityManager";
  let conn = yip_capture::dbus::session_bus_with(SERVICE)?;
  zbus::block_on(async {
    ActivitiesProxy::new(&conn, SERVICE)
      .await?
      .current_activity()
      .await
  })
  .context("asking kactivitymanagerd for the current activity")
}

/// what one `org_kde_plasma_window` reported up to its `initial_state`
#[derive(Debug, Default)]
struct KwinWindow {
  uuid: String,
  title: String,
  app_id: String,
  flags: u32,
  /// frame rect including decorations, global logical coords
  geometry: (i32, i32, u32, u32),
  desktops: Vec<String>,
  activities: Vec<String>,
  unmapped: bool,
  initial_state: bool,
}

#[derive(Debug, Default)]
struct Desktop {
  id: String,
  active: bool,
  done: bool,
  /// whether KWin removed this desktop, before or after its `done`
  ///
  /// KWin drops a `get_virtual_desktop` for an id it no longer has, so that
  /// proxy never gets `done`
  removed: bool,
}

impl Desktop {
  /// tells whether KWin has nothing more to send at bind
  const fn settled(&self) -> bool {
    self.done || self.removed
  }

  /// tells whether this is a current desktop that still exists
  const fn is_active(&self) -> bool {
    self.active && !self.removed
  }
}

#[derive(Default)]
struct State {
  /// indexed by the `usize` user data on each window proxy
  windows: Vec<KwinWindow>,
  /// indexed by the `usize` user data on each desktop proxy
  desktops: Vec<Desktop>,
  /// uuids as `org_kde_plasma_stacking_order` sent them, bottom first
  stacking: Vec<String>,
  stacking_done: bool,
}

impl State {
  /// records a desktop from `desktop_created` and returns its proxy index
  fn desktop_created(&mut self, id: String) -> usize {
    self.desktops.push(Desktop {
      id,
      ..Default::default()
    });
    self.desktops.len() - 1
  }

  /// marks the desktop with this id removed
  ///
  /// the entry stays because its index is a proxy's user data
  fn desktop_removed(&mut self, id: &str) {
    for d in self.desktops.iter_mut().filter(|d| d.id == id) {
      d.removed = true;
    }
  }

  /// tells whether a window or desktop still owes its initial state
  ///
  /// a window that unmapped first never sends one
  fn pending(&self) -> bool {
    self.windows.iter().any(|w| !w.initial_state && !w.unmapped)
      || self.desktops.iter().any(|d| !d.settled())
  }
}

/// drops hidden windows and orders the rest topmost first
///
/// hidden means the user can't see or click it right now. `stacking` is
/// bottom first. `activity` is the current activity, `Some` whenever any
/// window lists activities. a window that lists no activities is on all of
/// them
// TODO: also drop windows flagged exclude_from_capture (window management
// v20) once wayland-protocols-plasma ships plasma-wayland-protocols with it
fn visible_topmost_first(
  windows: Vec<KwinWindow>,
  stacking: &[String],
  active_desktops: &[&str],
  activity: Option<&str>,
) -> Vec<WindowRect> {
  // a window missing from the snapshot closed after its initial_state
  let mut ranked: Vec<(usize, KwinWindow)> = windows
    .into_iter()
    .filter_map(|w| Some((stacking.iter().position(|u| *u == w.uuid)?, w)))
    .collect();
  ranked.sort_by_key(|(pos, _)| std::cmp::Reverse(*pos));
  ranked
    .into_iter()
    .map(|(_, w)| w)
    .filter(|w| {
      let (_, _, width, height) = w.geometry;
      let on_desktop = w.flags & WindowState::OnAllDesktops as u32 != 0
        || w
          .desktops
          .iter()
          .any(|d| active_desktops.contains(&d.as_str()));
      let in_activity =
        w.activities.is_empty() || activity.is_some_and(|a| w.activities.iter().any(|id| id == a));
      !w.unmapped
        && w.flags & WindowState::Minimized as u32 == 0
        && width > 0
        && height > 0
        && on_desktop
        && in_activity
    })
    .map(|w| {
      let (x, y, width, height) = w.geometry;
      WindowRect {
        rect: yip_capture::Rect::from_xywh(x as f64, y as f64, width as f64, height as f64),
        app_id: w.app_id,
        title: w.title,
        handle: Some(WindowHandle::Kwin { uuid: w.uuid }),
      }
    })
    .collect()
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
  fn event(
    _: &mut Self,
    _: &wl_registry::WlRegistry,
    _: wl_registry::Event,
    _: &GlobalListContents,
    _: &Connection,
    _: &QueueHandle<Self>,
  ) {
  }
}

impl Dispatch<OrgKdePlasmaWindowManagement, ()> for State {
  fn event(
    state: &mut Self,
    mgr: &OrgKdePlasmaWindowManagement,
    event: org_kde_plasma_window_management::Event,
    (): &(),
    _: &Connection,
    qh: &QueueHandle<Self>,
  ) {
    if let org_kde_plasma_window_management::Event::WindowWithUuid { uuid, .. } = event {
      // the request takes the uuid by value and the window keeps its own
      mgr.get_window_by_uuid(uuid.clone(), qh, state.windows.len());
      state.windows.push(KwinWindow {
        uuid,
        ..Default::default()
      });
    }
  }
}

impl Dispatch<OrgKdePlasmaWindow, usize> for State {
  fn event(
    state: &mut Self,
    _: &OrgKdePlasmaWindow,
    event: org_kde_plasma_window::Event,
    index: &usize,
    _: &Connection,
    _: &QueueHandle<Self>,
  ) {
    use org_kde_plasma_window::Event;
    let w = &mut state.windows[*index];
    match event {
      Event::TitleChanged { title } => w.title = title,
      Event::AppIdChanged { app_id } => w.app_id = app_id,
      Event::StateChanged { flags } => w.flags = flags,
      Event::Geometry {
        x,
        y,
        width,
        height,
      } => w.geometry = (x, y, width, height),
      Event::VirtualDesktopEntered { id } => w.desktops.push(id),
      Event::VirtualDesktopLeft { is } => w.desktops.retain(|d| *d != is),
      Event::ActivityEntered { id } => w.activities.push(id),
      Event::ActivityLeft { id } => w.activities.retain(|a| *a != id),
      Event::Unmapped => w.unmapped = true,
      Event::InitialState => w.initial_state = true,
      _ => {}
    }
  }
}

impl Dispatch<OrgKdePlasmaStackingOrder, ()> for State {
  fn event(
    state: &mut Self,
    _: &OrgKdePlasmaStackingOrder,
    event: org_kde_plasma_stacking_order::Event,
    (): &(),
    _: &Connection,
    _: &QueueHandle<Self>,
  ) {
    match event {
      org_kde_plasma_stacking_order::Event::Window { uuid } => state.stacking.push(uuid),
      org_kde_plasma_stacking_order::Event::Done => state.stacking_done = true,
      _ => {}
    }
  }
}

impl Dispatch<OrgKdePlasmaVirtualDesktopManagement, ()> for State {
  fn event(
    state: &mut Self,
    mgr: &OrgKdePlasmaVirtualDesktopManagement,
    event: org_kde_plasma_virtual_desktop_management::Event,
    (): &(),
    _: &Connection,
    qh: &QueueHandle<Self>,
  ) {
    use org_kde_plasma_virtual_desktop_management::Event;
    match event {
      Event::DesktopCreated { desktop_id, .. } => {
        // the request takes the id by value and the desktop keeps its own
        let index = state.desktop_created(desktop_id.clone());
        mgr.get_virtual_desktop(desktop_id, qh, index);
      }
      Event::DesktopRemoved { desktop_id } => state.desktop_removed(&desktop_id),
      _ => {}
    }
  }
}

impl Dispatch<OrgKdePlasmaVirtualDesktop, usize> for State {
  fn event(
    state: &mut Self,
    _: &OrgKdePlasmaVirtualDesktop,
    event: org_kde_plasma_virtual_desktop::Event,
    index: &usize,
    _: &Connection,
    _: &QueueHandle<Self>,
  ) {
    use org_kde_plasma_virtual_desktop::Event;
    let d = &mut state.desktops[*index];
    match event {
      Event::Activated => d.active = true,
      Event::Deactivated => d.active = false,
      Event::Done => d.done = true,
      _ => {}
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  const DESK: &str = "desk-a";
  const ACTIVITY: &str = "act-a";

  fn window(uuid: &str) -> KwinWindow {
    KwinWindow {
      uuid: uuid.into(),
      geometry: (0, 0, 100, 100),
      desktops: vec![DESK.into()],
      initial_state: true,
      ..Default::default()
    }
  }

  fn uuids(rects: &[WindowRect]) -> Vec<&str> {
    rects
      .iter()
      .map(|r| match &r.handle {
        Some(WindowHandle::Kwin { uuid }) => uuid.as_str(),
        other => panic!("expected a kwin handle, got {other:?}"),
      })
      .collect()
  }

  #[test]
  fn orders_topmost_first_from_bottom_first_stacking() {
    let windows = vec![window("b"), window("c"), window("a")];
    let stacking = ["a".into(), "b".into(), "c".into()];
    let out = visible_topmost_first(windows, &stacking, &[DESK], None);
    assert_eq!(uuids(&out), ["c", "b", "a"]);
  }

  #[test]
  fn drops_windows_missing_from_stacking() {
    let windows = vec![window("a"), window("gone")];
    let out = visible_topmost_first(windows, &["a".into()], &[DESK], None);
    assert_eq!(uuids(&out), ["a"]);
  }

  #[test]
  fn drops_what_the_user_cannot_see() {
    let minimized = KwinWindow {
      flags: WindowState::Minimized as u32,
      ..window("minimized")
    };
    let zero = KwinWindow {
      geometry: (10, 10, 0, 50),
      ..window("zero")
    };
    let other_desk = KwinWindow {
      desktops: vec!["desk-b".into()],
      ..window("other-desk")
    };
    let all_desks = KwinWindow {
      flags: WindowState::OnAllDesktops as u32,
      desktops: vec![],
      ..window("all-desks")
    };
    let other_activity = KwinWindow {
      activities: vec!["act-b".into()],
      ..window("other-activity")
    };
    let this_activity = KwinWindow {
      activities: vec!["act-b".into(), ACTIVITY.into()],
      ..window("this-activity")
    };
    let unmapped = KwinWindow {
      unmapped: true,
      ..window("unmapped")
    };
    let windows = vec![
      minimized,
      zero,
      other_desk,
      all_desks,
      other_activity,
      this_activity,
      unmapped,
      window("plain"),
    ];
    let stacking: Vec<String> = windows.iter().map(|w| w.uuid.clone()).collect();
    let out = visible_topmost_first(windows, &stacking, &[DESK], Some(ACTIVITY));
    assert_eq!(uuids(&out), ["plain", "this-activity", "all-desks"]);
  }

  #[test]
  fn desktop_removed_before_done_settles() {
    let mut state = State::default();
    let gone = state.desktop_created("desk-gone".into());
    let kept = state.desktop_created(DESK.into());
    state.desktops[gone].active = true;
    state.desktops[kept].done = true;
    state.desktop_removed("desk-gone");
    assert!(!state.pending());
    assert!(!state.desktops[gone].is_active());
  }
}
