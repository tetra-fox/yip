use std::collections::HashMap;

use anyhow::{Context, Result, bail};
use wayland_backend::client::ObjectId;
use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum, delegate_noop,
    event_created_child,
    globals::{GlobalList, GlobalListContents, registry_queue_init},
    protocol::{wl_buffer, wl_output, wl_registry, wl_shm, wl_shm_pool},
};
use wayland_protocols::ext::foreign_toplevel_list::v1::client::{
    ext_foreign_toplevel_handle_v1::{self, ExtForeignToplevelHandleV1},
    ext_foreign_toplevel_list_v1::{self, EVT_TOPLEVEL_OPCODE, ExtForeignToplevelListV1},
};
use wayland_protocols::ext::image_capture_source::v1::client::{
    ext_foreign_toplevel_image_capture_source_manager_v1::ExtForeignToplevelImageCaptureSourceManagerV1,
    ext_image_capture_source_v1::ExtImageCaptureSourceV1,
    ext_output_image_capture_source_manager_v1::ExtOutputImageCaptureSourceManagerV1,
};
use wayland_protocols::ext::image_copy_capture::v1::client::{
    ext_image_copy_capture_frame_v1::{self, ExtImageCopyCaptureFrameV1, FailureReason},
    ext_image_copy_capture_manager_v1::{ExtImageCopyCaptureManagerV1, Options},
    ext_image_copy_capture_session_v1::{self, ExtImageCopyCaptureSessionV1},
};
use wayland_protocols::wp::linux_dmabuf::zv1::client::{
    zwp_linux_buffer_params_v1::{self, ZwpLinuxBufferParamsV1},
    zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1,
};
use wayland_protocols::xdg::xdg_output::zv1::client::{
    zxdg_output_manager_v1::ZxdgOutputManagerV1,
    zxdg_output_v1::{self, ZxdgOutputV1},
};

use wayland_protocols_hyprland::toplevel_export::v1::client::{
    hyprland_toplevel_export_frame_v1::{self, HyprlandToplevelExportFrameV1},
    hyprland_toplevel_export_manager_v1::HyprlandToplevelExportManagerV1,
};

mod dmabuf;
mod shm;

use crate::capture::{OutputCapture, OutputInfo, ToplevelInfo};
use crate::image::Picture;

/// in-flight capture session as held by both shm and dmabuf paths. The
/// session id (u32) is also the user-data key on the inner protocol
/// proxies, so the same value indexes [`State::sessions`].
///
/// For output captures the id is the `wl_output` global_name; for toplevel
/// captures it's [`TOPLEVEL_SESSION_ID`]. The two never coexist in
/// `state.sessions` because capture calls run sequentially and clear the
/// map at teardown, so id collisions can't happen
pub(super) type CaptureSession = (u32, ExtImageCaptureSourceV1, ExtImageCopyCaptureSessionV1);

/// session id used for toplevel captures. wl_output global_names are small
/// integers from the registry; this picks the top end of the u32 space to
/// stay out of their way even on long-running compositors
pub(super) const TOPLEVEL_SESSION_ID: u32 = u32::MAX;

/// map the cli's --include-cursor bool to the protocol's option flag.
/// shared by every entry point that opens an image-copy-capture session
/// so the three call sites stay in sync
pub(super) fn cursor_opts(include_cursor: bool) -> Options {
    if include_cursor {
        Options::PaintCursors
    } else {
        Options::empty()
    }
}

/// event-queue state. module-private -- outside callers use [`WaylandCapturer`]
#[derive(Default)]
pub(super) struct State {
    pub(super) sessions: HashMap<u32, SessionState>,
    outputs: HashMap<u32, WaylandOutput>,
    xdg_output_mgr: Option<ZxdgOutputManagerV1>,
    /// currently-mapped toplevels, keyed by the handle proxy's ObjectId.
    /// populated by the ext-foreign-toplevel-list-v1 events; entries are
    /// removed when the compositor sends `closed`. Empty when the
    /// compositor doesn't expose the protocol
    toplevels: HashMap<ObjectId, ToplevelEntry>,
    /// in-flight Hyprland-native capture session. there's only ever one
    /// at a time (we run captures sequentially), so a single slot is
    /// enough instead of a session id map
    pub(super) hypr_session: Option<HyprSessionState>,
}

/// state accumulated while a Hyprland-native capture is in flight.
/// dispatch handlers on `HyprlandToplevelExportFrameV1` populate this
/// as the protocol sends `buffer` / `buffer_done` / `flags` / `ready`
/// / `failed` events
#[derive(Default)]
pub(super) struct HyprSessionState {
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) stride: u32,
    pub(super) format: Option<wl_shm::Format>,
    pub(super) buffer_done: bool,
    pub(super) y_invert: bool,
    pub(super) ready: bool,
    pub(super) failed: bool,
}

/// one mapped toplevel as advertised by ext-foreign-toplevel-list-v1.
/// `identifier` is the compositor-assigned stable string that two
/// independent clients see the same value for; the picker uses it as
/// the cross-connection key when asking the capturer to capture a
/// particular window
pub(super) struct ToplevelEntry {
    pub(super) handle: ExtForeignToplevelHandleV1,
    pub(super) title: String,
    pub(super) app_id: String,
    pub(super) identifier: String,
    /// true once the compositor has emitted the handle's first `done`
    /// event, meaning title/app_id/identifier are populated
    pub(super) ready: bool,
}

impl State {
    /// fully-advertised outputs (wl_output Done + non-zero xdg_output size),
    /// sorted by global_name for stable order
    pub(super) fn ready_outputs(&self) -> Vec<WaylandOutput> {
        let mut o: Vec<WaylandOutput> = self
            .outputs
            .values()
            .filter(|o| o.done && o.logical_width > 0 && o.logical_height > 0)
            .cloned()
            .collect();
        o.sort_by_key(|o| o.global_name);
        o
    }
}

#[derive(Default, Clone)]
pub(super) struct SessionState {
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) formats: Vec<wl_shm::Format>,
    /// `(fourcc, modifiers)` from compositor `DmabufFormat` events.
    /// Empty -> dmabuf path unavailable
    pub(super) dmabuf_formats: Vec<(u32, Vec<u64>)>,
    /// dev_t of the DRM node the compositor wants us to allocate on
    /// (decoded from `DmabufDevice`'s byte payload)
    pub(super) dmabuf_device: Option<u64>,
    pub(super) done: bool,
    pub(super) transform: Option<wl_output::Transform>,
    pub(super) ready: bool,
    pub(super) failed: Option<FailureReason>,
}

/// module-private mirror of [`crate::capture::OutputInfo`] that also
/// holds the live wl_output / xdg_output proxies. Project to neutral
/// via [`WaylandOutput::to_neutral`]
#[derive(Clone)]
pub(super) struct WaylandOutput {
    pub(super) global_name: u32,
    pub(super) name: Option<String>,
    pub(super) logical_x: i32,
    pub(super) logical_y: i32,
    pub(super) logical_width: i32,
    pub(super) logical_height: i32,
    /// panel mode in physical pixels from wl_output.Mode (Current flag).
    /// zero until the event arrives. compared with logical_size to derive
    /// the output's scale pre-capture
    pub(super) physical_width: i32,
    pub(super) physical_height: i32,
    pub(super) output: wl_output::WlOutput,
    /// held to keep the xdg_output proxy alive; events flow into
    /// `logical_*` via Dispatch
    #[allow(dead_code)]
    xdg_output: ZxdgOutputV1,
    done: bool,
}

impl WaylandOutput {
    fn to_neutral(&self) -> OutputInfo {
        OutputInfo {
            id: self.global_name as u64,
            name: self.name.clone(),
            logical_x: self.logical_x,
            logical_y: self.logical_y,
            logical_width: self.logical_width,
            logical_height: self.logical_height,
            physical_width: self.physical_width.max(0) as u32,
            physical_height: self.physical_height.max(0) as u32,
        }
    }
}

impl WaylandOutput {
    fn new(output: wl_output::WlOutput, xdg_output: ZxdgOutputV1, global_name: u32) -> Self {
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
        }
    }
}

/// owned handles to the compositor globals we need. module-private -
/// callers go through [`WaylandCapturer`]
struct Bindings {
    pub(super) shm: wl_shm::WlShm,
    pub(super) source_mgr: ExtOutputImageCaptureSourceManagerV1,
    pub(super) capture_mgr: ExtImageCopyCaptureManagerV1,
    /// `None` if the compositor doesn't expose linux-dmabuf-v1 (-> shm only)
    pub(super) linux_dmabuf: Option<ZwpLinuxDmabufV1>,
    /// `Some` iff the compositor exposes the per-toplevel image-capture
    /// source manager. when `None`, toplevel-mode capture isn't available
    /// and the picker silently falls back to crop-from-desktop
    pub(super) toplevel_source_mgr: Option<ExtForeignToplevelImageCaptureSourceManagerV1>,
    /// `Some` on Hyprland (any version that ships
    /// `hyprland-toplevel-export-v1`). preferred over the ext path when
    /// a hyprctl address is available because it identifies the window
    /// by Hyprland's internal id, avoiding the metadata-matching
    /// ambiguity that the ext path inherits from (app_id, title)
    pub(super) hypr_export_mgr: Option<HyprlandToplevelExportManagerV1>,
    pub(super) qh: QueueHandle<State>,
}

/// Wayland [`crate::capture::Capturer`]. owns the connection, event queue,
/// protocol handles, and per-output state behind the trait
pub struct WaylandCapturer {
    // sctk globals Arc-hold this; must outlive the event queue, so just
    // own it here. not directly dispatched against
    _conn: Connection,
    bindings: Bindings,
    state: State,
    event_queue: EventQueue<State>,
    /// kept alive so toplevel-list events keep flowing across requests.
    /// `None` when the compositor doesn't expose the protocol; the
    /// diagnostic path in `enumerate_toplevels` distinguishes
    /// list-bound-but-source-mgr-missing from neither-bound
    toplevel_list: Option<ExtForeignToplevelListV1>,
}

impl WaylandCapturer {
    /// connect, bind globals, and roundtrip until outputs are advertised
    pub fn new() -> Result<Self> {
        let conn = Connection::connect_to_env()
            .context("WAYLAND_DISPLAY not set or compositor unreachable")?;
        let (bindings, state, event_queue, toplevel_list) = setup(&conn)?;
        Ok(Self {
            _conn: conn,
            bindings,
            state,
            event_queue,
            toplevel_list,
        })
    }

    /// flush any pending compositor events into `state`. used before a
    /// toplevel snapshot so closed/new toplevels since the last capture
    /// are reflected
    fn roundtrip(&mut self) -> Result<()> {
        self.event_queue.roundtrip(&mut self.state)?;
        Ok(())
    }

    /// neutral id -> wayland record. errors on stale ids (hot-unplug between
    /// `ready_outputs` and capture)
    fn resolve(&self, outputs: &[OutputInfo]) -> Result<Vec<WaylandOutput>> {
        outputs
            .iter()
            .map(|info| {
                self.state
                    .outputs
                    .get(&(info.id as u32))
                    .cloned()
                    .ok_or_else(|| {
                        anyhow::anyhow!(
                            "output id {} not present (hot-unplug between enumerate and capture?)",
                            info.id
                        )
                    })
            })
            .collect()
    }

    /// shm-only capture against
    /// `ext-foreign-toplevel-image-capture-source-manager-v1`. used as
    /// the fallback when the Hyprland-native path isn't available or
    /// the picker only has a wayland identifier
    fn capture_ext_toplevel(&mut self, identifier: &str, include_cursor: bool) -> Result<Picture> {
        // flush any closed events so we don't try to use a stale handle
        self.roundtrip()?;
        let Some(toplevel_source_mgr) = self.bindings.toplevel_source_mgr.as_ref() else {
            anyhow::bail!("compositor does not advertise ext toplevel capture");
        };
        let handle = self
            .state
            .toplevels
            .values()
            .find(|t| t.ready && t.identifier == identifier)
            .map(|t| t.handle.clone())
            .ok_or_else(|| {
                anyhow::anyhow!("toplevel {identifier:?} is no longer mapped or was never seen")
            })?;
        let opts = cursor_opts(include_cursor);
        let id = TOPLEVEL_SESSION_ID;
        // shm-only for toplevels. dmabuf zero-copy is a stitch-side
        // optimization; the toplevel path produces a single Picture
        // straight to the caller, so the GPU readback we'd need just
        // to convert a dmabuf-backed texture back to RGBA wipes out
        // the savings. window buffers are also small enough that the
        // shm decode is in the noise vs. picker UI latency
        self.state.sessions.insert(id, SessionState::default());
        let source = toplevel_source_mgr.create_source(&handle, &self.bindings.qh, ());
        let session =
            self.bindings
                .capture_mgr
                .create_session(&source, opts, &self.bindings.qh, id);
        let sessions = vec![(id, source, session)];
        let mut pictures =
            self.bindings
                .drive_shm_capture(sessions, &mut self.event_queue, &mut self.state)?;
        Ok(pictures.pop().expect("single-session shm capture"))
    }

    /// Hyprland-native capture via `hyprland-toplevel-export-v1`.
    /// `handle` is the truncated-to-u32 address that
    /// `parse_hyprland_address` returned. flow:
    /// 1. `capture_toplevel(handle)` creates a frame proxy
    /// 2. compositor sends `buffer` / `buffer_done` (and ignored
    ///    `linux_dmabuf`); we wait for buffer_done before allocating
    /// 3. allocate a memfd-backed wl_shm buffer matching the announced
    ///    format/size and call `frame.copy(buffer, ignore_damage=1)`
    /// 4. wait for `ready` (or `failed`) and decode the buffer to RGBA
    fn capture_hyprland_toplevel(
        &mut self,
        handle: u32,
        include_cursor: bool,
    ) -> Result<Picture> {
        use std::os::fd::AsFd;
        use memmap2::MmapMut;

        let Some(mgr) = self.bindings.hypr_export_mgr.as_ref() else {
            anyhow::bail!("hyprland-toplevel-export-v1 not bound");
        };
        // a previous Hyprland capture should already have cleaned up;
        // this just paves over any half-state from an aborted earlier
        // call so dispatch handlers see a fresh slot
        self.state.hypr_session = Some(HyprSessionState::default());
        let frame = mgr.capture_toplevel(
            if include_cursor { 1 } else { 0 },
            handle,
            &self.bindings.qh,
            (),
        );
        // phase 1: wait for buffer_done (or failure)
        while {
            let s = self.state.hypr_session.as_ref().unwrap();
            !s.buffer_done && !s.failed
        } {
            self.event_queue.blocking_dispatch(&mut self.state)?;
        }
        if self.state.hypr_session.as_ref().unwrap().failed {
            frame.destroy();
            self.state.hypr_session = None;
            anyhow::bail!(
                "hyprland-toplevel-export-v1 rejected window address {handle:#x} \
                 (window may have closed since picker enumeration)"
            );
        }
        let (format, width, height, stride) = {
            let s = self.state.hypr_session.as_ref().unwrap();
            let format = s.format.ok_or_else(|| {
                anyhow::anyhow!(
                    "compositor advertised no wl_shm format for hyprland toplevel export"
                )
            })?;
            if s.width == 0 || s.height == 0 {
                frame.destroy();
                self.state.hypr_session = None;
                anyhow::bail!("compositor advertised zero-sized buffer for hyprland export");
            }
            (format, s.width, s.height, s.stride)
        };
        // phase 2: allocate matching shm buffer + request copy
        let size = (stride as usize) * (height as usize);
        let fd = shm::create_memfd(&format!("{}-hypr-frame", crate::NAME), size)?;
        // SAFETY: `fd` is a freshly-created memfd we own; nothing else
        // maps or writes to it. the resulting MmapMut lives until we
        // drop it after decode, so the address range stays valid
        let mmap = unsafe { MmapMut::map_mut(&fd)? };
        let pool = self
            .bindings
            .shm
            .create_pool(fd.as_fd(), size as i32, &self.bindings.qh, ());
        let buffer = pool.create_buffer(
            0,
            width as i32,
            height as i32,
            stride as i32,
            format,
            &self.bindings.qh,
            (),
        );
        // ignore_damage=1: damage tracking is for incremental
        // screencast, irrelevant for our one-shot capture
        frame.copy(&buffer, 1);
        // phase 3: wait for ready (or failure)
        while {
            let s = self.state.hypr_session.as_ref().unwrap();
            !s.ready && !s.failed
        } {
            self.event_queue.blocking_dispatch(&mut self.state)?;
        }
        let (failed, y_invert) = {
            let s = self.state.hypr_session.as_ref().unwrap();
            (s.failed, s.y_invert)
        };
        frame.destroy();
        buffer.destroy();
        pool.destroy();
        // single roundtrip mirrors the shm path's teardown so the
        // compositor finishes cleanup before the next request lands
        let _ = self.event_queue.roundtrip(&mut self.state);
        self.state.hypr_session = None;
        if failed {
            anyhow::bail!("hyprland-toplevel-export-v1 capture failed during copy");
        }
        let rgba = shm::decode_to_rgba(&mmap[..size], width, height, stride, format, y_invert)?;
        Ok(Picture {
            rgba,
            width,
            height,
        })
    }
}

/// parse a hyprctl `address` string (hex, optionally `0x`-prefixed,
/// up to 64 bits) and truncate to the low 32 bits Hyprland's
/// `hyprland-toplevel-export-v1` uses. Hyprland casts its window's
/// CWindow pointer to `uint32_t` internally and the protocol's `uint`
/// arg passes that value verbatim
fn parse_hyprland_address(s: &str) -> Result<u32> {
    let trimmed = s.strip_prefix("0x").unwrap_or(s);
    let full = u64::from_str_radix(trimmed, 16)
        .with_context(|| format!("not a hex integer: {s:?}"))?;
    Ok(full as u32)
}

impl crate::capture::Capturer for WaylandCapturer {
    fn ready_outputs(&mut self) -> Vec<OutputInfo> {
        self.state
            .ready_outputs()
            .iter()
            .map(WaylandOutput::to_neutral)
            .collect()
    }

    fn dmabuf_available(&self) -> bool {
        self.bindings.dmabuf_available()
    }

    fn capture_shm(
        &mut self,
        outputs: &[OutputInfo],
        include_cursor: bool,
    ) -> Result<Vec<Picture>> {
        let resolved = self.resolve(outputs)?;
        self.bindings.capture_outputs(
            &resolved,
            &mut self.event_queue,
            &mut self.state,
            include_cursor,
        )
    }

    fn enumerate_toplevels(&mut self) -> Vec<ToplevelInfo> {
        if self.bindings.toplevel_source_mgr.is_none() {
            tracing::debug!(
                list_bound = self.toplevel_list.is_some(),
                "toplevel capture unavailable: compositor does not advertise \
                 ext-foreign-toplevel-image-capture-source-manager-v1",
            );
            return Vec::new();
        }
        // flush any toplevel/closed events the compositor has queued
        // since the last call so the snapshot reflects current state.
        // failures here just mean we report the older snapshot, which
        // is fine -- the picker will still work, just with a stale list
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
            "enumerate_toplevels",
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
        handles: &crate::capture::WindowHandles,
        include_cursor: bool,
    ) -> Result<Picture> {
        // hyprland-native path first - no metadata-matching, no
        // ambiguity between same-app duplicate windows
        if let (Some(addr_str), Some(_)) =
            (handles.hyprland_address.as_deref(), self.bindings.hypr_export_mgr.as_ref())
        {
            match parse_hyprland_address(addr_str) {
                Ok(handle) => return self.capture_hyprland_toplevel(handle, include_cursor),
                Err(e) => tracing::warn!(
                    "hyprland address {addr_str:?} unparseable ({e}); trying ext path",
                ),
            }
        }
        // ext path: portable across compositors, but the picker's
        // (app_id, title) matcher only gives us an identifier when the
        // pair is unambiguous on both sides
        if let Some(identifier) = handles.wayland_identifier.as_deref() {
            return self.capture_ext_toplevel(identifier, include_cursor);
        }
        anyhow::bail!("no usable toplevel handle (compositor lacks native + ext protocols)");
    }

    fn capture_all(
        &mut self,
        outputs: &[OutputInfo],
        modifier_query: &dyn Fn(u32) -> Vec<u64>,
        include_cursor: bool,
    ) -> Result<Vec<OutputCapture>> {
        let t0 = std::time::Instant::now();
        let resolved = self.resolve(outputs)?;

        if self.bindings.dmabuf_available()
            && let Some(dmabufs) = self.bindings.capture_outputs_dmabuf(
                &resolved,
                &mut self.event_queue,
                &mut self.state,
                modifier_query,
                include_cursor,
            )?
        {
            tracing::debug!(
                outputs = dmabufs.len(),
                elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0,
                "dmabuf capture",
            );
            return Ok(outputs
                .iter()
                .zip(dmabufs)
                .map(|(info, cap)| OutputCapture::from_dmabuf(info, cap.handle, cap.y_invert))
                .collect());
        }

        let frames = self.bindings.capture_outputs(
            &resolved,
            &mut self.event_queue,
            &mut self.state,
            include_cursor,
        )?;
        tracing::debug!(
            outputs = frames.len(),
            elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0,
            "shm capture",
        );
        Ok(outputs
            .iter()
            .zip(frames)
            .map(|(info, frame)| OutputCapture::from_shm_frame(info, frame))
            .collect())
    }
}

/// bind globals + roundtrip until every wl_output has its xdg-output
/// layout. outputs are then accessible via [`State::ready_outputs`]
fn setup(
    conn: &Connection,
) -> Result<(
    Bindings,
    State,
    EventQueue<State>,
    Option<ExtForeignToplevelListV1>,
)> {
    let (globals, mut event_queue) = registry_queue_init::<State>(conn)?;
    let qh = event_queue.handle();

    let shm: wl_shm::WlShm = globals
        .bind(&qh, 1..=1, ())
        .context("compositor does not expose wl_shm")?;
    let source_mgr: ExtOutputImageCaptureSourceManagerV1 = globals.bind(&qh, 1..=1, ()).context(
        "compositor does not expose ext_output_image_capture_source_manager_v1 \
             (ext-image-capture-source-v1)",
    )?;
    let capture_mgr: ExtImageCopyCaptureManagerV1 = globals.bind(&qh, 1..=1, ()).context(
        "compositor does not expose ext_image_copy_capture_manager_v1 \
         (ext-image-copy-capture-v1)",
    )?;
    // v3 gives us `add(fd, plane, offset, stride, mod_hi, mod_lo)` + the
    // (deprecated since v4) per-device format/modifier events we don't need
    // here - the per-session DmabufFormat/DmabufDevice events tell us what
    // we want. Optional: missing dmabuf-v1 just means we use the shm path
    let linux_dmabuf: Option<ZwpLinuxDmabufV1> = globals.bind(&qh, 3..=4, ()).ok();
    let xdg_output_mgr: ZxdgOutputManagerV1 = globals.bind(&qh, 1..=3, ()).context(
        "compositor does not expose xdg-output-unstable-v1 (needed for accurate \
         logical layout under fractional scaling)",
    )?;
    // optional. compositors that don't advertise either of these globals
    // leave window-mode in the picker on the crop-from-desktop fallback
    let toplevel_list: Option<ExtForeignToplevelListV1> = globals.bind(&qh, 1..=1, ()).ok();
    let toplevel_source_mgr: Option<ExtForeignToplevelImageCaptureSourceManagerV1> =
        if toplevel_list.is_some() {
            globals.bind(&qh, 1..=1, ()).ok()
        } else {
            None
        };
    // Hyprland-only. preferred when present because the address-based
    // capture has no metadata-matching ambiguity. fall through to the
    // ext path on other compositors
    let hypr_export_mgr: Option<HyprlandToplevelExportManagerV1> = globals.bind(&qh, 1..=1, ()).ok();

    let mut state = State::default();
    bind_outputs(&globals, &qh, &xdg_output_mgr, &mut state)?;
    // store the manager so wl_registry dispatch can bind xdg_output for
    // hot-plugged outputs without any extra wiring
    state.xdg_output_mgr = Some(xdg_output_mgr);

    // wait for both wl_output.done AND a non-zero logical size from xdg-output.
    // xdg_output.done is deprecated in v3, so we use logical_size arrival as the
    // signal that xdg-output finished sending its events
    while !state
        .outputs
        .values()
        .all(|o| o.done && o.logical_width > 0 && o.logical_height > 0)
    {
        event_queue.blocking_dispatch(&mut state)?;
    }

    Ok((
        Bindings {
            shm,
            source_mgr,
            capture_mgr,
            linux_dmabuf,
            toplevel_source_mgr,
            hypr_export_mgr,
            qh,
        },
        state,
        event_queue,
        toplevel_list,
    ))
}

fn bind_outputs(
    globals: &GlobalList,
    qh: &QueueHandle<State>,
    xdg_output_mgr: &ZxdgOutputManagerV1,
    state: &mut State,
) -> Result<()> {
    let iface = wl_output::WlOutput::interface().name;
    let names: Vec<u32> = globals.contents().with_list(|list| {
        list.iter()
            .filter(|g| g.interface == iface)
            .map(|g| g.name)
            .collect()
    });
    if names.is_empty() {
        bail!("no wl_output globals available");
    }
    let registry = globals.registry();
    for name in names {
        let output = registry.bind::<wl_output::WlOutput, _, _>(name, 4, qh, name);
        let xdg_output = xdg_output_mgr.get_xdg_output(&output, qh, name);
        state
            .outputs
            .insert(name, WaylandOutput::new(output, xdg_output, name));
    }
    Ok(())
}

// sctk doesn't ship dispatch impls for these protocols, so they live here

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global {
                name, interface, ..
            } if interface == wl_output::WlOutput::interface().name => {
                // monitor hot-plugged. bind it now so subsequent captures
                // include it; ready_outputs() will filter it out until the
                // wl_output.done + xdg_output.logical_size events arrive
                let output = registry.bind::<wl_output::WlOutput, _, _>(name, 4, qh, name);
                if let Some(mgr) = state.xdg_output_mgr.as_ref() {
                    let xdg_output = mgr.get_xdg_output(&output, qh, name);
                    state
                        .outputs
                        .insert(name, WaylandOutput::new(output, xdg_output, name));
                }
            }
            wl_registry::Event::GlobalRemove { name } => {
                // monitor unplugged (or any other global removed; the lookup
                // is keyed by name so unrelated removes are no-ops)
                state.outputs.remove(&name);
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_shm::WlShm, ()> for State {
    fn event(
        _: &mut Self,
        _: &wl_shm::WlShm,
        _: wl_shm::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_output::WlOutput, u32> for State {
    fn event(
        state: &mut Self,
        _: &wl_output::WlOutput,
        event: wl_output::Event,
        global_name: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(info) = state.outputs.get_mut(global_name) else {
            return;
        };
        match event {
            wl_output::Event::Name { name } => info.name = Some(name),
            wl_output::Event::Done => info.done = true,
            wl_output::Event::Mode {
                flags,
                width,
                height,
                refresh: _,
            } => {
                // wl_output fires Mode once per supported mode; only the
                // Current one matters for figuring out the panel's
                // pixel dimensions. wayland v4 still emits these even
                // though logical layout has moved to xdg-output
                if let WEnum::Value(f) = flags
                    && f.contains(wl_output::Mode::Current)
                {
                    info.physical_width = width;
                    info.physical_height = height;
                }
            }
            _ => {}
        }
    }
}

delegate_noop!(State: ignore wl_shm_pool::WlShmPool);
delegate_noop!(State: ignore wl_buffer::WlBuffer);
delegate_noop!(State: ignore ExtOutputImageCaptureSourceManagerV1);
delegate_noop!(State: ignore ExtImageCaptureSourceV1);
delegate_noop!(State: ignore ExtImageCopyCaptureManagerV1);
delegate_noop!(State: ignore ExtForeignToplevelImageCaptureSourceManagerV1);
delegate_noop!(State: ignore HyprlandToplevelExportManagerV1);
delegate_noop!(State: ignore ZxdgOutputManagerV1);
// linux-dmabuf-v1 sends per-device Format/Modifier events we ignore (the
// per-session DmabufFormat events are what we use); create_params is the
// only request we make, plus create_immed on the resulting params object
delegate_noop!(State: ignore ZwpLinuxDmabufV1);

impl Dispatch<ZwpLinuxBufferParamsV1, ()> for State {
    fn event(
        _: &mut Self,
        _: &ZwpLinuxBufferParamsV1,
        _event: zwp_linux_buffer_params_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        // we use create_immed which is synchronous; Created/Failed events
        // would only fire on the async create() path we don't take
    }
}

impl Dispatch<ZxdgOutputV1, u32> for State {
    fn event(
        state: &mut Self,
        _: &ZxdgOutputV1,
        event: zxdg_output_v1::Event,
        global_name: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(info) = state.outputs.get_mut(global_name) else {
            return;
        };
        match event {
            zxdg_output_v1::Event::LogicalPosition { x, y } => {
                info.logical_x = x;
                info.logical_y = y;
            }
            zxdg_output_v1::Event::LogicalSize { width, height } => {
                info.logical_width = width;
                info.logical_height = height;
            }
            _ => {}
        }
    }
}

impl Dispatch<ExtImageCopyCaptureSessionV1, u32> for State {
    fn event(
        state: &mut Self,
        _: &ExtImageCopyCaptureSessionV1,
        event: ext_image_copy_capture_session_v1::Event,
        id: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(s) = state.sessions.get_mut(id) else {
            return;
        };
        match event {
            ext_image_copy_capture_session_v1::Event::BufferSize { width, height } => {
                s.width = width;
                s.height = height;
            }
            ext_image_copy_capture_session_v1::Event::ShmFormat {
                format: WEnum::Value(f),
            } => {
                s.formats.push(f);
            }
            ext_image_copy_capture_session_v1::Event::DmabufDevice { device } => {
                // device is a packed dev_t (u64 on linux). may be shorter on
                // hypothetical platforms; only accept the expected 8-byte form
                if let Ok(arr) = <[u8; 8]>::try_from(device.as_slice()) {
                    s.dmabuf_device = Some(u64::from_ne_bytes(arr));
                }
            }
            ext_image_copy_capture_session_v1::Event::DmabufFormat { format, modifiers } => {
                let mods: Vec<u64> = modifiers
                    .chunks_exact(8)
                    .map(|c| u64::from_ne_bytes(c.try_into().unwrap()))
                    .collect();
                s.dmabuf_formats.push((format, mods));
            }
            ext_image_copy_capture_session_v1::Event::Done => s.done = true,
            ext_image_copy_capture_session_v1::Event::Stopped => {
                s.failed = Some(FailureReason::Stopped);
            }
            _ => {}
        }
    }
}

impl Dispatch<ExtImageCopyCaptureFrameV1, u32> for State {
    fn event(
        state: &mut Self,
        _: &ExtImageCopyCaptureFrameV1,
        event: ext_image_copy_capture_frame_v1::Event,
        id: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(s) = state.sessions.get_mut(id) else {
            return;
        };
        match event {
            ext_image_copy_capture_frame_v1::Event::Transform {
                transform: WEnum::Value(t),
            } => {
                s.transform = Some(t);
            }
            ext_image_copy_capture_frame_v1::Event::Ready => s.ready = true,
            ext_image_copy_capture_frame_v1::Event::Failed {
                reason: WEnum::Value(r),
            } => {
                s.failed = Some(r);
            }
            _ => {}
        }
    }
}

impl Dispatch<ExtForeignToplevelListV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &ExtForeignToplevelListV1,
        event: ext_foreign_toplevel_list_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let ext_foreign_toplevel_list_v1::Event::Toplevel { toplevel } = event {
            state.toplevels.insert(
                toplevel.id(),
                ToplevelEntry {
                    handle: toplevel,
                    title: String::new(),
                    app_id: String::new(),
                    identifier: String::new(),
                    ready: false,
                },
            );
        }
    }

    event_created_child!(State, ExtForeignToplevelListV1, [
        EVT_TOPLEVEL_OPCODE => (ExtForeignToplevelHandleV1, ()),
    ]);
}

impl Dispatch<ExtForeignToplevelHandleV1, ()> for State {
    fn event(
        state: &mut Self,
        handle: &ExtForeignToplevelHandleV1,
        event: ext_foreign_toplevel_handle_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let id = handle.id();
        match event {
            ext_foreign_toplevel_handle_v1::Event::Closed => {
                if let Some(entry) = state.toplevels.remove(&id) {
                    entry.handle.destroy();
                }
            }
            ext_foreign_toplevel_handle_v1::Event::Done => {
                if let Some(entry) = state.toplevels.get_mut(&id) {
                    entry.ready = true;
                }
            }
            ext_foreign_toplevel_handle_v1::Event::Title { title } => {
                if let Some(entry) = state.toplevels.get_mut(&id) {
                    entry.title = title;
                }
            }
            ext_foreign_toplevel_handle_v1::Event::AppId { app_id } => {
                if let Some(entry) = state.toplevels.get_mut(&id) {
                    entry.app_id = app_id;
                }
            }
            ext_foreign_toplevel_handle_v1::Event::Identifier { identifier } => {
                if let Some(entry) = state.toplevels.get_mut(&id) {
                    entry.identifier = identifier;
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<HyprlandToplevelExportFrameV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &HyprlandToplevelExportFrameV1,
        event: hyprland_toplevel_export_frame_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(s) = state.hypr_session.as_mut() else {
            return;
        };
        match event {
            hyprland_toplevel_export_frame_v1::Event::Buffer {
                format: WEnum::Value(format),
                width,
                height,
                stride,
            } => {
                s.format = Some(format);
                s.width = width;
                s.height = height;
                s.stride = stride;
            }
            hyprland_toplevel_export_frame_v1::Event::BufferDone => {
                s.buffer_done = true;
            }
            hyprland_toplevel_export_frame_v1::Event::Flags { flags } => {
                // bitfield enum; bit 0 = y_invert per the protocol
                if let WEnum::Value(f) = flags {
                    s.y_invert = f.contains(hyprland_toplevel_export_frame_v1::Flags::YInvert);
                }
            }
            hyprland_toplevel_export_frame_v1::Event::Ready { .. } => {
                s.ready = true;
            }
            hyprland_toplevel_export_frame_v1::Event::Failed => {
                s.failed = true;
            }
            // linux_dmabuf / damage: ignored (we use shm)
            _ => {}
        }
    }
}
