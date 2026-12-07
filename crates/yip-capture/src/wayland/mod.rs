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
//! - `shm.rs` / `dmabuf.rs`: the two ext-image-copy-capture output paths
//! - `kwin.rs`: output and window stills over KWin's ScreenShot2 D-Bus
//!   interface, for KWin without ext-image-copy-capture
//! - `stream.rs` / `screencast.rs`: recording feeds, an ext-image-copy-capture
//!   session or a PipeWire node from KWin's screencast protocol

use std::collections::HashMap;

use anyhow::{Context, Result};
use wayland_backend::client::ObjectId;
use wayland_client::{
  Connection, EventQueue, QueueHandle,
  protocol::{wl_output, wl_registry, wl_shm},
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
use wayland_protocols::xdg::xdg_output::zv1::client::zxdg_output_manager_v1::ZxdgOutputManagerV1;
use wayland_protocols::xdg::xdg_output::zv1::client::zxdg_output_v1::ZxdgOutputV1;
use wayland_protocols_hyprland::toplevel_export::v1::client::hyprland_toplevel_export_manager_v1::HyprlandToplevelExportManagerV1;
use wayland_protocols_plasma::screencast::v1::client::zkde_screencast_unstable_v1::ZkdeScreencastUnstableV1;

mod dispatch;
mod dmabuf;
mod hyprland;
pub(crate) mod kwin;
pub(crate) mod screencast;
mod setup;
mod shm;
pub(crate) mod stream;
mod toplevel;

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
}

/// the ext-image-capture-source + ext-image-copy-capture globals
pub(super) struct ExtCapture {
  pub(super) source_mgr: ExtOutputImageCaptureSourceManagerV1,
  pub(super) capture_mgr: ExtImageCopyCaptureManagerV1,
  /// per-toplevel image-capture source manager
  ///
  /// `None` -> no ext path for windows, so a hyprland window can't be
  /// recorded and its stills have no fallback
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
    for info in outputs {
      let id = info.global_name;
      state.sessions.insert(id, SessionState::default());
      let source = self.source_mgr.create_source(&info.output, qh, ());
      let session = self.capture_mgr.create_session(&source, opts, qh, id);
      sessions.push((id, source, session));
    }
    sessions
  }
}

/// event-queue state. module-private, outside callers use [`WaylandCapturer`]
pub(super) struct State {
  pub(super) sessions: HashMap<u32, SessionState>,
  outputs: HashMap<u32, WaylandOutput>,
  /// binds xdg_output for every wl_output, including hot-plugged ones
  xdg_output_mgr: ZxdgOutputManagerV1,
  /// currently-mapped toplevels, keyed by the handle proxy's ObjectId
  ///
  /// populated by ext-foreign-toplevel-list-v1 events, removed on `closed`.
  /// empty when the compositor doesn't expose the protocol
  toplevels: HashMap<ObjectId, ToplevelEntry>,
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
  /// KWin's answer to the pending screencast request
  ///
  /// one request is in flight at a time, so one slot suffices
  pub(super) screencast: Option<screencast::Reply>,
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

/// one mapped toplevel as advertised by ext-foreign-toplevel-list-v1
///
/// `identifier` is the compositor-assigned stable string two independent
/// clients agree on. the picker uses it as the cross-connection key into the
/// capturer
pub(super) struct ToplevelEntry {
  pub(super) handle: ExtForeignToplevelHandleV1,
  pub(super) title: String,
  pub(super) app_id: String,
  pub(super) identifier: String,
  /// true once the handle's first `done` arrived
  ///
  /// title, app_id and identifier are populated by then
  pub(super) ready: bool,
}

impl State {
  fn new(xdg_output_mgr: ZxdgOutputManagerV1) -> Self {
    Self {
      sessions: HashMap::new(),
      outputs: HashMap::new(),
      xdg_output_mgr,
      toplevels: HashMap::new(),
      hypr_session: None,
      last_dmabuf_dev: None,
      screencast: None,
    }
  }

  /// binds a wl_output global and its xdg_output
  ///
  /// keyed by the global name. `version` is the one the global advertised
  fn bind_output(
    &mut self,
    registry: &wl_registry::WlRegistry,
    name: u32,
    version: u32,
    qh: &QueueHandle<Self>,
  ) {
    // binding above the advertised version is a fatal protocol error. below
    // v4 there's no name event and the output stays unnamed
    let version = version.min(4);
    let output = registry.bind::<wl_output::WlOutput, _, _>(name, version, qh, name);
    let xdg_output = self.xdg_output_mgr.get_xdg_output(&output, qh, name);
    self
      .outputs
      .insert(name, WaylandOutput::new(output, xdg_output, name));
  }

  /// fully-advertised outputs, sorted by global_name for stable order
  pub(super) fn ready_outputs(&self) -> Vec<WaylandOutput> {
    let mut o: Vec<WaylandOutput> = self
      .outputs
      .values()
      .filter(|o| o.is_ready())
      .cloned()
      .collect();
    o.sort_by_key(|o| o.global_name);
    o
  }

  /// true once every bound wl_output has finished advertising itself
  pub(super) fn all_outputs_ready(&self) -> bool {
    self.outputs.values().all(WaylandOutput::is_ready)
  }

  /// resolves neutral output ids to wayland records
  ///
  /// errors on stale ids (hot-unplug between `ready_outputs` and capture)
  pub(super) fn resolve(&self, outputs: &[OutputInfo]) -> Result<Vec<WaylandOutput>> {
    outputs
      .iter()
      .map(|info| {
        self.outputs.get(&(info.id as u32)).cloned().ok_or_else(|| {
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
      .map_or(BufferTransform::Normal, buffer_transform)
  }
}

/// the backend-neutral form of a wayland transform
pub(super) const fn buffer_transform(t: wl_output::Transform) -> BufferTransform {
  match t {
    wl_output::Transform::_90 => BufferTransform::Rotate90,
    wl_output::Transform::_180 => BufferTransform::Rotate180,
    wl_output::Transform::_270 => BufferTransform::Rotate270,
    wl_output::Transform::Flipped => BufferTransform::Flipped,
    wl_output::Transform::Flipped90 => BufferTransform::Flipped90,
    wl_output::Transform::Flipped180 => BufferTransform::Flipped180,
    wl_output::Transform::Flipped270 => BufferTransform::Flipped270,
    _ => BufferTransform::Normal,
  }
}

/// an output's info plus its live wl_output and xdg_output
///
/// module-private mirror of [`crate::OutputInfo`] that also holds the live
/// wl_output / xdg_output proxies. project to neutral via
/// `OutputInfo::from(&output)`
#[derive(Clone)]
pub(super) struct WaylandOutput {
  pub(super) global_name: u32,
  pub(super) name: Option<String>,
  pub(super) logical_x: i32,
  pub(super) logical_y: i32,
  pub(super) logical_width: i32,
  pub(super) logical_height: i32,
  /// panel mode in physical pixels, from wl_output.Mode
  ///
  /// taken from the mode with the Current flag, in the panel's own
  /// orientation. zero until the event arrives
  pub(super) physical_width: i32,
  pub(super) physical_height: i32,
  /// wl_output.geometry's transform
  ///
  /// a rotated output's mode is turned against its logical size
  pub(super) transform: BufferTransform,
  pub(super) output: wl_output::WlOutput,
  /// held so an unplug can destroy it. its events flow into `logical_*`
  xdg_output: ZxdgOutputV1,
  done: bool,
}

impl From<&WaylandOutput> for OutputInfo {
  fn from(o: &WaylandOutput) -> Self {
    let (physical_width, physical_height) = o.transform.screen_size((
      o.physical_width.max(0) as u32,
      o.physical_height.max(0) as u32,
    ));
    Self {
      id: o.global_name as u64,
      name: o.name.clone(),
      logical_x: o.logical_x,
      logical_y: o.logical_y,
      logical_width: o.logical_width,
      logical_height: o.logical_height,
      physical_width,
      physical_height,
    }
  }
}

impl WaylandOutput {
  const fn new(output: wl_output::WlOutput, xdg_output: ZxdgOutputV1, global_name: u32) -> Self {
    Self {
      output,
      xdg_output,
      global_name,
      name: None,
      done: false,
      logical_x: 0,
      logical_y: 0,
      logical_width: 0,
      logical_height: 0,
      physical_width: 0,
      physical_height: 0,
      transform: BufferTransform::Normal,
    }
  }

  /// whether wl_output.done and a logical size have arrived
  ///
  /// the logical size is xdg-output's, and must be non-zero. xdg_output.done
  /// is deprecated in v3, so the logical size is the signal that xdg-output
  /// finished
  const fn is_ready(&self) -> bool {
    self.done && self.logical_width > 0 && self.logical_height > 0
  }
}

/// owned handles to the compositor globals
///
/// holds the globals the backend needs, plus the output capture path.
/// sibling modules in `wayland` reach the fields directly. outside callers go
/// through [`WaylandCapturer`]
pub(super) struct Bindings {
  pub(super) shm: wl_shm::WlShm,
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
  // not dispatched against. recording feeds clone it to flush their teardown
  conn: Connection,
  pub(super) bindings: Bindings,
  pub(super) state: State,
  pub(super) event_queue: EventQueue<State>,
  /// toplevel list, kept bound so its events keep flowing
  ///
  /// kept alive so toplevel-list events keep flowing across requests. `None`
  /// when the compositor doesn't expose the protocol. `enumerate_toplevels`
  /// distinguishes list-bound-but-source-mgr-missing from neither-bound
  pub(super) toplevel_list: Option<ExtForeignToplevelListV1>,
}

impl WaylandCapturer {
  /// connects, binds globals, and roundtrips until outputs are advertised
  pub fn new() -> Result<Self> {
    let conn = Connection::connect_to_env().context("connecting to the wayland compositor")?;
    let (bindings, state, event_queue, toplevel_list) = setup::setup(&conn)?;
    Ok(Self {
      conn,
      bindings,
      state,
      event_queue,
      toplevel_list,
    })
  }

  /// flushes pending compositor events into `state`
  ///
  /// a toplevel snapshot then reflects closed/new toplevels since the last
  /// capture
  pub(super) fn roundtrip(&mut self) -> Result<()> {
    self.event_queue.roundtrip(&mut self.state)?;
    Ok(())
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
    while !self.state.all_outputs_ready() {
      self.event_queue.blocking_dispatch(&mut self.state)?;
    }
    Ok(())
  }
}

impl crate::Capturer for WaylandCapturer {
  fn ready_outputs(&mut self) -> Vec<OutputInfo> {
    // a failed read leaves the last known list, which still serves a
    // request on an unchanged desktop
    if let Err(e) = self.refresh_outputs() {
      tracing::warn!("reading output events: {e:#}");
    }
    self
      .state
      .ready_outputs()
      .iter()
      .map(OutputInfo::from)
      .collect()
  }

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
        let frames = stills.capture_outputs(outputs, include_cursor)?;
        Ok(shm_frames_to_captures(outputs, frames))
      }
      (OutputPath::Ext(ext), OutputDelivery::Cpu) => {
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
    if !matches!(
      &self.bindings.output_path,
      OutputPath::Ext(ExtCapture {
        toplevel_source_mgr: Some(_),
        ..
      })
    ) {
      tracing::debug!(
        list_bound = self.toplevel_list.is_some(),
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
    let out: Vec<ToplevelInfo> = self
      .state
      .toplevels
      .values()
      .filter(|t| t.ready && !t.identifier.is_empty())
      .map(|t| ToplevelInfo {
        identifier: t.identifier.clone(),
        title: t.title.clone(),
        app_id: t.app_id.clone(),
      })
      .collect();
    tracing::debug!(
      mapped = self.state.toplevels.len(),
      ready = out.len(),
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
    let (address, identifier) = match handle {
      WindowHandle::Hyprland {
        address,
        identifier,
      } => (address, identifier),
      WindowHandle::Kwin { uuid } => {
        let OutputPath::Kwin { stills, .. } = &self.bindings.output_path else {
          anyhow::bail!(
            "capturing a KWin window needs KWin's screenshot interface, which yip only uses without ext-image-copy-capture"
          );
        };
        return stills
          .capture_window(uuid, include_cursor)
          .map(OutputCapture::from_toplevel_frame);
      }
    };
    // hyprland-native path first: no metadata matching, no ambiguity
    // between same-app duplicate windows
    if self.bindings.hypr_export_mgr.is_some() {
      match hyprland::parse_hyprland_address(address) {
        Ok(toplevel) => {
          return self.capture_hyprland_toplevel(toplevel, modifier_query, include_cursor);
        }
        Err(e) => {
          tracing::warn!("unparseable hyprland address {address:?}, trying ext path: {e}");
        }
      }
    }
    // ext path: portable, but the picker's (app_id, title) matcher
    // only yields an identifier when the pair is unambiguous both sides
    if let Some(identifier) = identifier.as_deref() {
      return self.capture_ext_toplevel(identifier, modifier_query, include_cursor);
    }
    anyhow::bail!(
      "no usable handle for hyprland window {address:?}: hyprland-toplevel-export-v1 is missing \
       or the address didn't parse, and the window matched no ext-foreign-toplevel-list entry"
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
    modifier_query: &dyn Fn(u32) -> Vec<u64>,
    include_cursor: bool,
  ) -> Result<Vec<OutputCapture>> {
    let t0 = std::time::Instant::now();
    let resolved = state.resolve(outputs)?;

    if let Some(linux_dmabuf) = &self.linux_dmabuf {
      let opts = cursor_opts(include_cursor);
      let sessions = ext.open_output_sessions(&resolved, opts, &self.qh, state);
      if let Some(dmabufs) =
        self.drive_dmabuf_capture(linux_dmabuf, sessions, event_queue, state, modifier_query)?
      {
        tracing::debug!(
          outputs = dmabufs.len(),
          elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0,
          "dmabuf capture",
        );
        return Ok(
          outputs
            .iter()
            .zip(dmabufs)
            .map(|(info, cap)| OutputCapture::from_dmabuf(info, cap.handle, cap.transform))
            .collect(),
        );
      }
    }

    let frames = self.capture_outputs_shm(ext, &resolved, event_queue, state, include_cursor)?;
    tracing::debug!(
      outputs = frames.len(),
      elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0,
      "shm capture",
    );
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
  use std::os::unix::net::UnixStream;

  use wayland_backend::client::Backend;
  use wayland_client::Proxy;

  use super::*;

  #[test]
  fn rotated_output_reports_its_on_screen_mode() {
    // inert proxies over a socketpair, since the projection never sends
    let (stream, _peer) = UnixStream::pair().unwrap();
    let backend = Backend::connect(stream).unwrap();
    let mut o = WaylandOutput::new(
      wl_output::WlOutput::inert(backend.downgrade()),
      ZxdgOutputV1::inert(backend.downgrade()),
      1,
    );
    o.logical_width = 1080;
    o.logical_height = 1920;
    o.physical_width = 1920;
    o.physical_height = 1080;
    o.transform = BufferTransform::Rotate90;
    let info = OutputInfo::from(&o);
    assert_eq!((info.physical_width, info.physical_height), (1080, 1920));
  }
}
