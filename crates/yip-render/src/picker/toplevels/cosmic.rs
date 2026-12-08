//! COSMIC backend for toplevel enumeration
//!
//! `zcosmic_toplevel_info_v1` extends each ext-foreign-toplevel-list handle
//! with its geometry and state, so every rect pairs with its capture
//! identifier exactly. workspace visibility comes from ext-workspace-v1.
//! the protocol has no stacking order: the activated window goes first and
//! the rest keep protocol order, so overlapping floating windows can snap
//! to the wrong one

use std::collections::HashMap;

use anyhow::{Context, Result, bail};
use cosmic_protocols::toplevel_info::v1::client::{
  zcosmic_toplevel_handle_v1::{self, ZcosmicToplevelHandleV1},
  zcosmic_toplevel_info_v1::{self, ZcosmicToplevelInfoV1},
};
use smithay_client_toolkit::foreign_toplevel_list::{
  ForeignToplevelList, ForeignToplevelListHandler,
};
use smithay_client_toolkit::output::{OutputHandler, OutputState};
use smithay_client_toolkit::registry::{ProvidesRegistryState, RegistryState};
use smithay_client_toolkit::{
  delegate_foreign_toplevel_list, delegate_output, delegate_registry, registry_handlers,
};
use wayland_client::backend::{ObjectId, WaylandError};
use wayland_client::globals::registry_queue_init;
use wayland_client::protocol::wl_output::WlOutput;
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, event_created_child};
use wayland_protocols::ext::foreign_toplevel_list::v1::client::ext_foreign_toplevel_handle_v1::ExtForeignToplevelHandleV1;
use wayland_protocols::ext::workspace::v1::client::{
  ext_workspace_group_handle_v1::{self, ExtWorkspaceGroupHandleV1},
  ext_workspace_handle_v1::{self, ExtWorkspaceHandleV1},
  ext_workspace_manager_v1::{self, ExtWorkspaceManagerV1},
};

use super::{WindowRect, WindowSource};
use yip_capture::WindowHandle;

/// a connection that tracks COSMIC's toplevels
pub struct CosmicSource {
  queue: EventQueue<State>,
  state: State,
}

struct State {
  registry: RegistryState,
  output: OutputState,
  list: ForeignToplevelList,
  info: ZcosmicToplevelInfoV1,
  /// in protocol order
  toplevels: Vec<Toplevel>,
  /// whether each workspace is active, by workspace object
  workspaces: HashMap<ObjectId, bool>,
}

struct Toplevel {
  ext: ExtForeignToplevelHandleV1,
  cosmic: ZcosmicToplevelHandleV1,
  /// output-local logical rect on its latest output
  geometry: Option<(WlOutput, yip_capture::Rect)>,
  minimized: bool,
  activated: bool,
  workspaces: Vec<ObjectId>,
  /// set by the handle's first state event, which COSMIC sends together
  /// with its outputs, geometry and workspaces
  described: bool,
}

impl CosmicSource {
  /// connects and waits until every toplevel's geometry and state are in
  pub fn connect() -> Result<Self> {
    let conn = Connection::connect_to_env().context("connecting to wayland")?;
    let (globals, mut queue) =
      registry_queue_init::<State>(&conn).context("listing wayland globals")?;
    let qh = queue.handle();
    let list = ForeignToplevelList::new(&globals, &qh);
    let info = globals
      .bind(&qh, 2..=3, ())
      .context("binding zcosmic_toplevel_info_v1")?;
    // optional: without it every unminimized window counts as visible
    let workspaces: Option<ExtWorkspaceManagerV1> = globals.bind(&qh, 1..=1, ()).ok();
    tracing::debug!(
      workspaces = workspaces.is_some(),
      "cosmic toplevel info bound"
    );
    let mut state = State {
      registry: RegistryState::new(&globals),
      output: OutputState::new(&globals, &qh),
      list,
      info,
      toplevels: Vec::new(),
      workspaces: HashMap::new(),
    };
    // not the info's done, which COSMIC withholds while any window keeps
    // changing. a handle's first state comes in one batch with its geometry
    // and workspaces, so a roundtrip after the last reads the rest. outputs
    // know their position once xdg-output has sent it
    queue.roundtrip(&mut state).context("listing toplevels")?;
    while !state.toplevels.iter().all(|t| t.described) || !state.outputs_placed() {
      queue
        .blocking_dispatch(&mut state)
        .context("reading toplevel geometry")?;
    }
    queue
      .roundtrip(&mut state)
      .context("reading toplevel geometry")?;
    Ok(Self { queue, state })
  }

  /// applies whatever the compositor sent since the last call, without
  /// waiting for more
  fn poll(&mut self) -> Result<()> {
    self
      .queue
      .flush()
      .context("flushing the wayland connection")?;
    if let Some(guard) = self.queue.prepare_read() {
      match guard.read() {
        Ok(_) => {}
        Err(WaylandError::Io(e)) if e.kind() == std::io::ErrorKind::WouldBlock => {}
        Err(e) => return Err(e).context("reading wayland events"),
      }
    }
    self
      .queue
      .dispatch_pending(&mut self.state)
      .context("dispatching wayland events")?;
    Ok(())
  }

  /// returns the current rect of the window with ext identifier
  /// `identifier`, in global logical pixels
  pub fn window_rect(&mut self, identifier: &str) -> Result<yip_capture::Rect> {
    self.poll()?;
    let toplevel = self
      .state
      .toplevels
      .iter()
      .find(|t| {
        self
          .state
          .list
          .info(&t.ext)
          .is_some_and(|i| i.identifier == identifier)
      })
      .with_context(|| format!("COSMIC window {identifier} is gone"))?;
    self
      .state
      .global_rect(toplevel)
      .with_context(|| format!("COSMIC sent no geometry for window {identifier}"))
  }

  /// returns the name of the output the activated window is on
  pub fn active_output(&mut self) -> Result<String> {
    self.poll()?;
    let Some((output, _)) = self
      .state
      .toplevels
      .iter()
      .find(|t| t.activated)
      .and_then(|t| t.geometry.as_ref())
    else {
      bail!("COSMIC has no activated window to place the active output");
    };
    self
      .state
      .output
      .info(output)
      .and_then(|i| i.name)
      .context("the activated window's output has no name")
  }
}

impl State {
  fn outputs_placed(&self) -> bool {
    self.output.outputs().all(|o| {
      self
        .output
        .info(&o)
        .is_some_and(|i| i.logical_position.is_some())
    })
  }

  fn global_rect(&self, t: &Toplevel) -> Option<yip_capture::Rect> {
    let (output, local) = t.geometry.as_ref()?;
    let (ox, oy) = self.output.info(output)?.logical_position?;
    Some(yip_capture::Rect::from_xywh(
      local.min_x + f64::from(ox),
      local.min_y + f64::from(oy),
      local.width(),
      local.height(),
    ))
  }

  fn visible(&self, t: &Toplevel) -> bool {
    !t.minimized
      && (t.workspaces.is_empty()
        || t
          .workspaces
          .iter()
          .any(|w| self.workspaces.get(w).copied().unwrap_or(false)))
  }
}

impl WindowSource for CosmicSource {
  fn list(self: Box<Self>) -> Result<Vec<WindowRect>> {
    let state = &self.state;
    let mut rects: Vec<(bool, WindowRect)> = state
      .toplevels
      .iter()
      .filter(|t| state.visible(t))
      .filter_map(|t| {
        let info = state.list.info(&t.ext)?;
        let rect = state.global_rect(t)?;
        (rect.width() > 0.0 && rect.height() > 0.0).then_some((
          t.activated,
          WindowRect {
            rect,
            app_id: info.app_id,
            title: info.title,
            handle: Some(WindowHandle::Cosmic {
              identifier: info.identifier,
            }),
          },
        ))
      })
      .collect();
    // stable, so the rest keep protocol order
    rects.sort_by_key(|(activated, _)| !activated);
    tracing::debug!(
      total = state.toplevels.len(),
      visible = rects.len(),
      "cosmic windows"
    );
    Ok(rects.into_iter().map(|(_, r)| r).collect())
  }
}

pub(super) fn detect() -> Option<Box<dyn WindowSource>> {
  match CosmicSource::connect() {
    Ok(source) => {
      tracing::debug!("window source is cosmic");
      Some(Box::new(source))
    }
    Err(e) => {
      tracing::debug!("cosmic window list unavailable: {e:#}");
      None
    }
  }
}

impl ForeignToplevelListHandler for State {
  fn foreign_toplevel_list_state(&mut self) -> &mut ForeignToplevelList {
    &mut self.list
  }

  fn new_toplevel(
    &mut self,
    _: &Connection,
    qh: &QueueHandle<Self>,
    ext: ExtForeignToplevelHandleV1,
  ) {
    let cosmic = self.info.get_cosmic_toplevel(&ext, qh, ext.id());
    self.toplevels.push(Toplevel {
      ext,
      cosmic,
      geometry: None,
      minimized: false,
      activated: false,
      workspaces: Vec::new(),
      described: false,
    });
  }

  fn update_toplevel(
    &mut self,
    _: &Connection,
    _: &QueueHandle<Self>,
    _: ExtForeignToplevelHandleV1,
  ) {
  }

  fn toplevel_closed(
    &mut self,
    _: &Connection,
    _: &QueueHandle<Self>,
    ext: ExtForeignToplevelHandleV1,
  ) {
    if let Some(i) = self.toplevels.iter().position(|t| t.ext == ext) {
      self.toplevels.remove(i).cosmic.destroy();
    }
  }
}

impl Dispatch<ZcosmicToplevelInfoV1, ()> for State {
  fn event(
    _: &mut Self,
    _: &ZcosmicToplevelInfoV1,
    _: zcosmic_toplevel_info_v1::Event,
    (): &(),
    _: &Connection,
    _: &QueueHandle<Self>,
  ) {
  }

  // the v1 toplevel event, which a v2 or later binding never gets
  event_created_child!(State, ZcosmicToplevelInfoV1, [
    zcosmic_toplevel_info_v1::EVT_TOPLEVEL_OPCODE => (ZcosmicToplevelHandleV1, ObjectId::null()),
  ]);
}

/// user data: the ext handle's id, which keys the toplevel
impl Dispatch<ZcosmicToplevelHandleV1, ObjectId> for State {
  fn event(
    state: &mut Self,
    _: &ZcosmicToplevelHandleV1,
    event: zcosmic_toplevel_handle_v1::Event,
    ext: &ObjectId,
    _: &Connection,
    _: &QueueHandle<Self>,
  ) {
    use zcosmic_toplevel_handle_v1::Event;
    let Some(t) = state.toplevels.iter_mut().find(|t| t.ext.id() == *ext) else {
      return;
    };
    match event {
      Event::Geometry {
        output,
        x,
        y,
        width,
        height,
      } => {
        let rect = yip_capture::Rect::from_xywh(x.into(), y.into(), width.into(), height.into());
        t.geometry = Some((output, rect));
      }
      Event::State { state: raw } => {
        // an array of native-endian u32 state values
        let states: Vec<u32> = raw
          .as_chunks::<4>()
          .0
          .iter()
          .map(|b| u32::from_ne_bytes(*b))
          .collect();
        t.minimized = states.contains(&(zcosmic_toplevel_handle_v1::State::Minimized as u32));
        t.activated = states.contains(&(zcosmic_toplevel_handle_v1::State::Activated as u32));
        t.described = true;
      }
      Event::ExtWorkspaceEnter { workspace } => t.workspaces.push(workspace.id()),
      Event::ExtWorkspaceLeave { workspace } => t.workspaces.retain(|w| *w != workspace.id()),
      _ => {}
    }
  }
}

impl Dispatch<ExtWorkspaceManagerV1, ()> for State {
  fn event(
    _: &mut Self,
    _: &ExtWorkspaceManagerV1,
    _: ext_workspace_manager_v1::Event,
    (): &(),
    _: &Connection,
    _: &QueueHandle<Self>,
  ) {
  }

  event_created_child!(State, ExtWorkspaceManagerV1, [
    ext_workspace_manager_v1::EVT_WORKSPACE_GROUP_OPCODE => (ExtWorkspaceGroupHandleV1, ()),
    ext_workspace_manager_v1::EVT_WORKSPACE_OPCODE => (ExtWorkspaceHandleV1, ()),
  ]);
}

impl Dispatch<ExtWorkspaceGroupHandleV1, ()> for State {
  fn event(
    _: &mut Self,
    _: &ExtWorkspaceGroupHandleV1,
    _: ext_workspace_group_handle_v1::Event,
    (): &(),
    _: &Connection,
    _: &QueueHandle<Self>,
  ) {
  }
}

impl Dispatch<ExtWorkspaceHandleV1, ()> for State {
  fn event(
    state: &mut Self,
    workspace: &ExtWorkspaceHandleV1,
    event: ext_workspace_handle_v1::Event,
    (): &(),
    _: &Connection,
    _: &QueueHandle<Self>,
  ) {
    use ext_workspace_handle_v1::Event;
    match event {
      Event::State { state: s } => {
        let active = s
          .into_result()
          .is_ok_and(|s| s.contains(ext_workspace_handle_v1::State::Active));
        state.workspaces.insert(workspace.id(), active);
      }
      Event::Removed => {
        state.workspaces.remove(&workspace.id());
      }
      _ => {}
    }
  }
}

impl OutputHandler for State {
  fn output_state(&mut self) -> &mut OutputState {
    &mut self.output
  }
  fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: WlOutput) {}
  fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: WlOutput) {}
  fn output_destroyed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: WlOutput) {}
}

impl ProvidesRegistryState for State {
  fn registry(&mut self) -> &mut RegistryState {
    &mut self.registry
  }
  registry_handlers![OutputState];
}

delegate_output!(State);
delegate_registry!(State);
delegate_foreign_toplevel_list!(State);
