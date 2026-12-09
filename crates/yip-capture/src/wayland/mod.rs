//! Wayland capture backend
//!
//! split across sibling modules:
//! - `mod.rs` (here): shared state types ([`State`], [`SessionState`],
//!   [`WaylandOutput`], [`Bindings`]), the [`WaylandCapturer`] handle, and
//!   the [`crate::Capturer`] trait impl that routes a request to
//!   the best protocol path
//! - `setup.rs`: connection bootstrap + global binding
//! - `dispatch.rs`: the protocol `Dispatch` event handlers
//! - `toplevel.rs` / `hyprland.rs`: per-window capture (ext-portable and
//!   hyprland-native respectively)
//! - `shm.rs` / `dmabuf.rs`: the two ext-image-copy-capture buffer paths,
//!   serving both output and window sessions
//! - `kwin.rs`: output and window stills over KWin's ScreenShot2 D-Bus
//!   interface, for KWin without ext-image-copy-capture
//! - `mutter.rs`: output stills and casts over mutter's ScreenCast D-Bus
//!   interface, for GNOME
//! - `stream.rs` / `screencast.rs`: recording feeds, an ext-image-copy-capture
//!   session or a PipeWire node from KWin's screencast protocol or mutter
//! - `pipewire.rs`: reading frames from a PipeWire node

use std::collections::HashMap;

use anyhow::{Context, Result};
use smithay_client_toolkit::foreign_toplevel_list::ForeignToplevelList;
use smithay_client_toolkit::output::{Mode, OutputState};
use smithay_client_toolkit::registry::RegistryState;
use smithay_client_toolkit::shm::Shm;
use wayland_client::{
  Connection, EventQueue, Proxy, QueueHandle,
  globals::GlobalList,
  protocol::{wl_output, wl_shm},
};
use wayland_protocols::ext::foreign_toplevel_list::v1::client::{
  ext_foreign_toplevel_handle_v1::ExtForeignToplevelHandleV1,
  ext_foreign_toplevel_list_v1::ExtForeignToplevelListV1,
};
use wayland_protocols::ext::image_capture_source::v1::client::{
  ext_foreign_toplevel_image_capture_source_manager_v1::ExtForeignToplevelImageCaptureSourceManagerV1,
  ext_image_capture_source_v1::ExtImageCaptureSourceV1,
  ext_output_image_capture_source_manager_v1::ExtOutputImageCaptureSourceManagerV1,
};
use wayland_protocols::ext::image_copy_capture::v1::client::{
  ext_image_copy_capture_frame_v1::FailureReason,
  ext_image_copy_capture_manager_v1::{ExtImageCopyCaptureManagerV1, Options},
  ext_image_copy_capture_session_v1::ExtImageCopyCaptureSessionV1,
};
use wayland_protocols::wp::linux_dmabuf::zv1::client::zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1;
use wayland_protocols_hyprland::toplevel_export::v1::client::hyprland_toplevel_export_manager_v1::HyprlandToplevelExportManagerV1;
use wayland_protocols_plasma::screencast::v1::client::zkde_screencast_unstable_v1::ZkdeScreencastUnstableV1;

pub(crate) mod dbus;
mod dispatch;
mod dmabuf;
mod hyprland;
mod kwin;
pub(crate) mod mutter;
pub(crate) mod pipewire;
pub(crate) mod pw_thread;
pub(crate) mod screencast;
mod setup;
pub(crate) mod shm;
pub(crate) mod stream;
mod toplevel;
pub(crate) mod wait;

use crate::{BufferTransform, Picture};
use crate::{OutputCapture, OutputInfo, ToplevelInfo};

/// in-flight capture session shared by the shm and dmabuf paths
///
/// the session id (u32) is also the user-data key on the inner protocol
/// proxies, so it indexes [`State::sessions`]
///
/// output captures use the `wl_output` global_name as the id. toplevel
/// captures use [`TOPLEVEL_SESSION_ID`]. capture calls run sequentially
/// and clear the map at teardown, so the two never collide
pub(super) type CaptureSession = (u32, ExtImageCaptureSourceV1, ExtImageCopyCaptureSessionV1);

/// session id for toplevel captures
///
/// wl_output global_names are small registry integers, so this picks the top
/// of the u32 space to stay clear of them
pub(super) const TOPLEVEL_SESSION_ID: u32 = u32::MAX;

/// maps --include-cursor to the protocol's option flag
///
/// shared by every entry point that opens an image-copy-capture session
pub(super) const fn cursor_opts(include_cursor: bool) -> Options {
  if include_cursor {
    Options::PaintCursors
  } else {
    Options::empty()
  }
}

/// how this connection captures outputs
///
/// picked once at setup from what the compositor offers
pub(super) enum OutputPath {
  /// ext-image-copy-capture-v1: shm or dmabuf, stills and recording
  Ext(ExtCapture),
  /// KWin without ext-image-copy-capture: stills over D-Bus
  ///
  /// stills are CPU only, and recording goes through KWin's screencast
  /// global. `screencast` is `None` when KWin doesn't expose that global to
  /// this client
  Kwin {
    stills: kwin::KwinScreenshot,
    screencast: Option<ZkdeScreencastUnstableV1>,
  },
  /// GNOME: stills and recording through mutter's ScreenCast casts
  Mutter(mutter::Mutter),
}

/// the ext-image-capture-source + ext-image-copy-capture globals
pub(super) struct ExtCapture {
  pub(super) source_mgr: ExtOutputImageCaptureSourceManagerV1,
  pub(super) capture_mgr: ExtImageCopyCaptureManagerV1,
  /// per-toplevel image-capture source manager
  ///
  /// `None` -> no ext path for windows. a window with an ext identifier
  /// then records as the region it covers, and a hyprland window's stills
  /// have no fallback
  pub(super) toplevel_source_mgr: Option<ExtForeignToplevelImageCaptureSourceManagerV1>,
}

impl ExtCapture {
  /// opens one image-copy-capture session per output
  ///
  /// sessions are keyed by the wl_output global_name, and each gets a fresh
  /// `SessionState` slot so the Dispatch handlers can fold events in. shared
  /// by the shm and dmabuf output paths, which then drive these sessions
  /// differently
  pub(super) fn open_output_sessions(
    &self,
    outputs: &[WaylandOutput],
    opts: Options,
    qh: &QueueHandle<State>,
    state: &mut State,
  ) -> Vec<CaptureSession> {
    let mut sessions = Vec::with_capacity(outputs.len());
    for output in outputs {
      let id = output.global_name;
      state.sessions.insert(id, SessionState::default());
      let source = self.source_mgr.create_source(&output.output, qh, ());
      let session = self.capture_mgr.create_session(&source, opts, qh, id);
      sessions.push((id, source, session));
    }
    sessions
  }
}

/// event-queue state
///
/// module-private, outside callers use [`WaylandCapturer`]
pub(super) struct State {
  /// not dispatched against. sync requests and teardown flushes go out on it
  pub(super) conn: Connection,
  pub(super) sessions: HashMap<u32, SessionState>,
  pub(super) shm: Shm,
  /// the live global list
  ///
  /// its handler binds hot-plugged outputs
  registry: RegistryState,
  outputs: OutputState,
  /// mapped toplevels from ext-foreign-toplevel-list-v1
  ///
  /// a toplevel shows up after its first `done`. empty when the compositor
  /// doesn't expose the protocol
  toplevels: ForeignToplevelList,
  /// in-flight Hyprland-native capture session
  ///
  /// captures run sequentially, so one slot suffices instead of a session id
  /// map
  pub(super) hypr_session: Option<HyprSessionState>,
  /// dev_t from the most recent session's DmabufDevice event
  ///
  /// hyprland-toplevel-export-v1 never names a DRM device, so its dmabuf path
  /// allocates on the device the preceding output capture negotiated (the
  /// picker always captures outputs first)
  pub(super) last_dmabuf_dev: Option<u64>,
  /// the pending screencast request and KWin's answer to it
  ///
  /// one request is in flight at a time, so one slot suffices
  pub(super) screencast: Option<screencast::Pending>,
}

/// state of the in-flight Hyprland-native capture
///
/// accumulated while the capture is in flight, populated by the
/// `HyprlandToplevelExportFrameV1` dispatch handler
#[derive(Default)]
pub(super) struct HyprSessionState {
  pub(super) width: u32,
  pub(super) height: u32,
  pub(super) stride: u32,
  pub(super) format: Option<wl_shm::Format>,
  /// `(fourcc, width, height)` from the frame's LinuxDmabuf event
  ///
  /// `None` when the compositor offered no dmabuf layout
  pub(super) dmabuf: Option<(u32, u32, u32)>,
  pub(super) buffer_done: bool,
  /// Flipped180 when the frame's flags say y-invert
  ///
  /// the protocol has no other transform
  pub(super) transform: BufferTransform,
  pub(super) ready: bool,
  pub(super) failed: bool,
}

impl State {
  /// waits for every bound output to describe itself
  ///
  /// one that never does is left out of the list with a warning, so it
  /// can't hold up captures of the others
  pub(super) fn await_outputs(event_queue: &mut EventQueue<Self>, state: &mut Self) -> Result<()> {
    let deadline = std::time::Instant::now() + wait::COMPOSITOR_TIMEOUT;
    if !wait::dispatch_until(event_queue, state, deadline, Self::all_outputs_ready)? {
      tracing::warn!(
        "an output did not describe itself within {}s, leaving it out",
        wait::COMPOSITOR_TIMEOUT.as_secs()
      );
    }
    Ok(())
  }

  /// lets the compositor finish a teardown before the next request
  ///
  /// a round trip, unless the request failed with `failure` because the
  /// compositor isn't answering. the destroys are only flushed then
  pub(super) fn settle(
    event_queue: &mut EventQueue<Self>,
    state: &mut Self,
    failure: Option<&anyhow::Error>,
  ) -> Result<()> {
    if failure.is_some_and(anyhow::Error::is::<wait::TimedOut>) {
      event_queue.flush()?;
      return Ok(());
    }
    Self::roundtrip(event_queue, state)
  }

  /// a bounded round trip on this state's connection
  pub(super) fn roundtrip(event_queue: &mut EventQueue<Self>, state: &mut Self) -> Result<()> {
    let conn = state.conn.clone();
    wait::roundtrip(&conn, event_queue, state)
  }

  fn new(conn: &Connection, globals: &GlobalList, qh: &QueueHandle<Self>, shm: Shm) -> Self {
    Self {
      conn: conn.clone(),
      sessions: HashMap::new(),
      shm,
      registry: RegistryState::new(globals),
      outputs: OutputState::new(globals, qh),
      toplevels: ForeignToplevelList::new(globals, qh),
      hypr_session: None,
      last_dmabuf_dev: None,
      screencast: None,
    }
  }

  /// returns the mapped toplevel with this ext identifier
  ///
  /// the identifier is the stable string two independent clients agree on,
  /// so the picker uses it as the cross-connection key into the capturer
  pub(super) fn toplevel(&self, identifier: &str) -> Option<ExtForeignToplevelHandleV1> {
    self
      .toplevels
      .toplevels()
      .iter()
      .find(|t| {
        self
          .toplevels
          .info(t)
          .is_some_and(|info| info.identifier == identifier)
      })
      .cloned()
  }

  /// whether the compositor currently advertises the global `I`
  pub(super) fn advertises<I: Proxy>(&self) -> bool {
    let name = I::interface().name;
    self.registry.globals_by_interface(name).next().is_some()
  }

  /// fully-advertised outputs, sorted by global_name for stable order
  pub(super) fn ready_outputs(&self) -> Vec<OutputInfo> {
    let mut o: Vec<OutputInfo> = self
      .outputs
      .outputs()
      .filter_map(|output| ready_info(&self.outputs.info(&output)?))
      .collect();
    o.sort_by_key(|o| o.id);
    o
  }

  /// true once every bound wl_output has finished advertising itself
  pub(super) fn all_outputs_ready(&self) -> bool {
    self.outputs.outputs().all(|output| {
      self
        .outputs
        .info(&output)
        .is_some_and(|info| ready_info(&info).is_some())
    })
  }

  /// resolves neutral output ids to wayland records
  ///
  /// errors on stale ids (hot-unplug between `ready_outputs` and capture)
  pub(super) fn resolve(&self, outputs: &[OutputInfo]) -> Result<Vec<WaylandOutput>> {
    outputs
      .iter()
      .map(|info| {
        self
          .outputs
          .outputs()
          .find_map(|output| {
            let global_name = self.outputs.info(&output)?.id;
            (u64::from(global_name) == info.id).then_some(WaylandOutput {
              global_name,
              output,
            })
          })
          .ok_or_else(|| {
            anyhow::anyhow!(
              "output id {} not present, unplugged since it was listed",
              info.id
            )
          })
      })
      .collect()
  }
}

#[derive(Default, Clone)]
pub(super) struct SessionState {
  pub(super) width: u32,
  pub(super) height: u32,
  pub(super) formats: Vec<wl_shm::Format>,
  /// `(fourcc, modifiers)` from compositor `DmabufFormat` events
  ///
  /// empty -> dmabuf path unavailable
  pub(super) dmabuf_formats: Vec<(u32, Vec<u64>)>,
  /// dev_t of the DRM node to allocate on, decoded from `DmabufDevice`
  pub(super) dmabuf_device: Option<u64>,
  pub(super) done: bool,
  pub(super) transform: Option<wl_output::Transform>,
  pub(super) ready: bool,
  pub(super) failed: Option<FailureReason>,
}

impl SessionState {
  /// the frame's transform. a frame that sent none is untransformed
  pub(super) fn buffer_transform(&self) -> BufferTransform {
    self
      .transform
      .map_or(BufferTransform::Normal, BufferTransform::from)
  }
}

/// the backend-neutral form of a wayland transform
impl From<wl_output::Transform> for BufferTransform {
  fn from(t: wl_output::Transform) -> Self {
    match t {
      wl_output::Transform::_90 => Self::Rotate90,
      wl_output::Transform::_180 => Self::Rotate180,
      wl_output::Transform::_270 => Self::Rotate270,
      wl_output::Transform::Flipped => Self::Flipped,
      wl_output::Transform::Flipped90 => Self::Flipped90,
      wl_output::Transform::Flipped180 => Self::Flipped180,
      wl_output::Transform::Flipped270 => Self::Flipped270,
      _ => Self::Normal,
    }
  }
}

/// a listed output's live wl_output, keyed by its global name
pub(super) struct WaylandOutput {
  pub(super) global_name: u32,
  pub(super) output: wl_output::WlOutput,
}

/// projects sctk's output info to the neutral form once it is ready
///
/// ready means wl_output.done and a non-zero xdg-output logical size have
/// arrived. xdg_output.done is deprecated in v3, so the logical size is the
/// signal that xdg-output finished
fn ready_info(info: &smithay_client_toolkit::output::OutputInfo) -> Option<OutputInfo> {
  let (logical_width, logical_height) = info.logical_size?;
  if logical_width <= 0 || logical_height <= 0 {
    return None;
  }
  // xdg-output sends the position with the size, so a missing one only
  // comes from a compositor that skips it, which reads as the origin
  let (logical_x, logical_y) = info.logical_position.unwrap_or((0, 0));
  let (physical_width, physical_height) = on_screen_mode(&info.modes, info.transform);
  Some(OutputInfo {
    id: u64::from(info.id),
    name: info.name.clone(),
    logical_x,
    logical_y,
    logical_width,
    logical_height,
    physical_width,
    physical_height,
  })
}

/// returns the current mode's size as it shows on screen
///
/// the mode is in the panel's own orientation, so a rotated output's mode is
/// turned against its logical size. zero when no mode is current
fn on_screen_mode(modes: &[Mode], transform: wl_output::Transform) -> (u32, u32) {
  let (w, h) = modes
    .iter()
    .find(|m| m.current)
    .map_or((0, 0), |m| m.dimensions);
  BufferTransform::from(transform).screen_size((w.max(0) as u32, h.max(0) as u32))
}

/// owned handles to the compositor globals
///
/// holds the globals the backend needs, plus the output capture path.
/// sibling modules in `wayland` reach the fields directly. outside callers go
/// through [`WaylandCapturer`]
pub(super) struct Bindings {
  pub(super) compositor: crate::Compositor,
  pub(super) output_path: OutputPath,
  /// `None` if the compositor doesn't expose linux-dmabuf-v1 (shm only)
  pub(super) linux_dmabuf: Option<ZwpLinuxDmabufV1>,
  /// Hyprland's toplevel export manager, `Some` on Hyprland
  ///
  /// Hyprland ships `hyprland-toplevel-export-v1`. preferred over the ext
  /// path when a hyprctl address is available: it identifies the window by
  /// Hyprland's internal id, with no (app_id, title) matching ambiguity
  pub(super) hypr_export_mgr: Option<HyprlandToplevelExportManagerV1>,
  pub(super) qh: QueueHandle<State>,
}

/// Wayland [`crate::Capturer`]
///
/// owns the connection, event queue, protocol handles, and per-output state
/// behind the trait
pub struct WaylandCapturer {
  pub(super) bindings: Bindings,
  pub(super) state: State,
  pub(super) event_queue: EventQueue<State>,
}

impl WaylandCapturer {
  /// connects, binds globals, and roundtrips until outputs are advertised
  #[tracing::instrument(level = "debug", name = "wayland_connect", skip_all)]
  pub fn new() -> Result<Self> {
    let conn = wait::connect()?;
    let (bindings, state, event_queue) = setup::setup(&conn)?;
    Ok(Self {
      bindings,
      state,
      event_queue,
    })
  }

  /// the compositor this connection detected at setup
  pub const fn compositor(&self) -> crate::Compositor {
    self.bindings.compositor
  }

  /// whether this connection captures a window by its ext identifier
  ///
  /// a compositor can hand out identifiers without the toplevel source
  /// manager, as sway does over ipc
  pub(super) const fn captures_ext_toplevels(&self) -> bool {
    matches!(
      &self.bindings.output_path,
      OutputPath::Ext(ExtCapture {
        toplevel_source_mgr: Some(_),
        ..
      })
    )
  }

  /// flushes pending compositor events into `state`
  ///
  /// a toplevel snapshot then reflects closed/new toplevels since the last
  /// capture
  pub(super) fn roundtrip(&mut self) -> Result<()> {
    State::roundtrip(&mut self.event_queue, &mut self.state)
  }

  /// folds in output events the compositor already sent
  ///
  /// covers hot-plug, unplug and mode changes, without a round trip. a newly
  /// bound output gets dispatched until it has advertised itself, so it shows
  /// up in this request
  fn refresh_outputs(&mut self) -> Result<()> {
    self.event_queue.flush()?;
    // None means events are already queued, dispatch_pending takes them.
    // libwayland reads with MSG_DONTWAIT, so an empty socket returns at once
    if let Some(guard) = self.event_queue.prepare_read() {
      guard.read()?;
    }
    self.event_queue.dispatch_pending(&mut self.state)?;
    if !self.state.all_outputs_ready() {
      tracing::debug!("waiting for a new output to advertise itself");
    }
    State::await_outputs(&mut self.event_queue, &mut self.state)
  }
}

impl crate::Capturer for WaylandCapturer {
  fn ready_outputs(&mut self) -> Result<Vec<OutputInfo>> {
    self
      .refresh_outputs()
      .context("the wayland connection is gone")?;
    Ok(self.state.ready_outputs())
  }

  #[tracing::instrument(
    level = "debug",
    name = "capture_outputs",
    skip_all,
    fields(outputs = request.outputs.len(), cursor = request.include_cursor)
  )]
  fn capture_outputs(&mut self, request: crate::OutputRequest<'_>) -> Result<Vec<OutputCapture>> {
    use crate::OutputDelivery;
    let crate::OutputRequest {
      outputs,
      delivery,
      include_cursor,
    } = request;
    match (&self.bindings.output_path, delivery) {
      // kwin only hands back CPU pixels, so a gpu request uploads them
      (OutputPath::Kwin { stills, .. }, _) => {
        tracing::debug!("capturing outputs over KWin ScreenShot2");
        let frames = stills.capture_outputs(outputs, include_cursor)?;
        Ok(shm_frames_to_captures(outputs, frames))
      }
      // mutter's still frames arrive in memory, so a gpu request uploads them
      (OutputPath::Mutter(mutter), _) => {
        tracing::debug!("capturing outputs over mutter ScreenCast");
        let frames = mutter.capture_outputs(outputs, include_cursor)?;
        Ok(shm_frames_to_captures(outputs, frames))
      }
      (OutputPath::Ext(ext), OutputDelivery::Cpu) => {
        tracing::debug!("capturing outputs over shm, cpu delivery requested");
        let resolved = self.state.resolve(outputs)?;
        let frames = self.bindings.capture_outputs_shm(
          ext,
          &resolved,
          &mut self.event_queue,
          &mut self.state,
          include_cursor,
        )?;
        Ok(shm_frames_to_captures(outputs, frames))
      }
      (OutputPath::Ext(ext), OutputDelivery::GpuPreferred(modifier_query)) => {
        self.bindings.capture_outputs_gpu_preferred(
          ext,
          outputs,
          &mut self.event_queue,
          &mut self.state,
          modifier_query,
          include_cursor,
        )
      }
    }
  }

  fn enumerate_toplevels(&mut self) -> Vec<ToplevelInfo> {
    if !self.captures_ext_toplevels() {
      tracing::debug!(
        list_bound = self.state.advertises::<ExtForeignToplevelListV1>(),
        "no ext toplevels: compositor lacks ext-image-copy-capture-v1, \
         ext-foreign-toplevel-list-v1 or \
         ext-foreign-toplevel-image-capture-source-manager-v1",
      );
      return Vec::new();
    }
    // flush queued toplevel/closed events so the snapshot is current.
    // a failure here just reports the older snapshot. the picker still
    // works with a stale list
    if let Err(e) = self.roundtrip() {
      tracing::warn!("roundtrip during toplevel enumeration: {e}");
    }
    let toplevels = &self.state.toplevels;
    let out: Vec<ToplevelInfo> = toplevels
      .toplevels()
      .iter()
      .filter_map(|t| toplevels.info(t))
      .filter(|t| !t.identifier.is_empty())
      .map(|t| ToplevelInfo {
        identifier: t.identifier,
        title: t.title,
        app_id: t.app_id,
      })
      .collect();
    tracing::debug!(
      mapped = toplevels.toplevels().len(),
      identified = out.len(),
      "enumerated toplevels",
    );
    if tracing::enabled!(tracing::Level::TRACE) {
      for t in &out {
        tracing::trace!(
            app_id = %t.app_id,
            title = %t.title,
            identifier = %t.identifier,
            "toplevel",
        );
      }
    }
    out
  }

  #[tracing::instrument(
    level = "debug",
    name = "capture_toplevel",
    skip_all,
    fields(?handle, cursor = include_cursor)
  )]
  fn capture_toplevel(
    &mut self,
    handle: &crate::WindowHandle,
    delivery: crate::OutputDelivery<'_>,
    include_cursor: bool,
  ) -> Result<OutputCapture> {
    use crate::{OutputDelivery, WindowHandle};
    let modifier_query = match delivery {
      OutputDelivery::Cpu => None,
      OutputDelivery::GpuPreferred(query) => Some(query),
    };
    if let WindowHandle::Kwin { uuid } = handle {
      let OutputPath::Kwin { stills, .. } = &self.bindings.output_path else {
        anyhow::bail!(
          "capturing a KWin window needs KWin's screenshot interface, which yip only uses without ext-image-copy-capture"
        );
      };
      tracing::debug!("capturing window over KWin ScreenShot2");
      return stills
        .capture_window(uuid, include_cursor)
        .map(OutputCapture::from_toplevel_frame);
    }
    // hyprland-native path first: no metadata matching, no ambiguity
    // between same-app duplicate windows
    if let WindowHandle::Hyprland { address, .. } = handle
      && self.bindings.hypr_export_mgr.is_some()
    {
      match hyprland::parse_hyprland_address(address) {
        Ok(toplevel) => {
          tracing::debug!("capturing window over hyprland-toplevel-export-v1");
          return self.capture_hyprland_toplevel(toplevel, modifier_query, include_cursor);
        }
        Err(e) => {
          tracing::warn!("unparseable hyprland address {address:?}, trying ext path: {e}");
        }
      }
    }
    if let Some(identifier) = handle.ext_identifier()
      && self.captures_ext_toplevels()
    {
      tracing::debug!("capturing window over ext-foreign-toplevel image capture");
      return self.capture_ext_toplevel(identifier, modifier_query, include_cursor);
    }
    anyhow::bail!(
      "no way to capture window {handle:?}: it has no ext identifier this compositor captures by, \
       and no compositor-specific window capture applies"
    );
  }
}

impl Bindings {
  /// captures outputs over dmabuf, falling back to shm
  ///
  /// the backing for an [`OutputDelivery::GpuPreferred`](crate::OutputDelivery)
  /// request. without linux-dmabuf-v1, or when `drive_dmabuf_capture`
  /// declines, the whole batch goes through shm
  fn capture_outputs_gpu_preferred(
    &self,
    ext: &ExtCapture,
    outputs: &[OutputInfo],
    event_queue: &mut EventQueue<State>,
    state: &mut State,
    modifier_query: crate::ModifierQuery<'_>,
    include_cursor: bool,
  ) -> Result<Vec<OutputCapture>> {
    let resolved = state.resolve(outputs)?;

    if let Some(linux_dmabuf) = &self.linux_dmabuf {
      let opts = cursor_opts(include_cursor);
      let sessions = ext.open_output_sessions(&resolved, opts, &self.qh, state);
      if let Some(dmabufs) =
        self.drive_dmabuf_capture(linux_dmabuf, sessions, event_queue, state, modifier_query)?
      {
        tracing::debug!(outputs = dmabufs.len(), "captured outputs over dmabuf");
        return Ok(
          outputs
            .iter()
            .zip(dmabufs)
            .map(|(info, cap)| OutputCapture::from_dmabuf(info, cap.handle, cap.transform))
            .collect(),
        );
      }
    } else {
      tracing::debug!("compositor lacks linux-dmabuf-v1, capturing over shm");
    }

    let frames = self.capture_outputs_shm(ext, &resolved, event_queue, state, include_cursor)?;
    tracing::debug!(outputs = frames.len(), "captured outputs over shm");
    Ok(shm_frames_to_captures(outputs, frames))
  }
}

/// pairs each requested output with its shm frame
///
/// each pair becomes an `OutputCapture` from the decoded frame. `frames` is
/// in `outputs` order (every capture driver preserves it), so a positional
/// zip is correct
fn shm_frames_to_captures(outputs: &[OutputInfo], frames: Vec<Picture>) -> Vec<OutputCapture> {
  outputs
    .iter()
    .zip(frames)
    .map(|(info, frame)| OutputCapture::from_shm_frame(info, frame))
    .collect()
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn rotated_output_reports_its_on_screen_mode() {
    let modes = [Mode {
      dimensions: (1920, 1080),
      refresh_rate: 60_000,
      current: true,
      preferred: true,
    }];
    assert_eq!(
      on_screen_mode(&modes, wl_output::Transform::_90),
      (1080, 1920)
    );
  }
}
