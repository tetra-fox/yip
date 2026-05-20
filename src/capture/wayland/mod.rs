use std::collections::HashMap;

use anyhow::{Context, Result, bail};
use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum, delegate_noop,
    globals::{GlobalList, GlobalListContents, registry_queue_init},
    protocol::{wl_buffer, wl_output, wl_registry, wl_shm, wl_shm_pool},
};
use wayland_protocols::ext::image_capture_source::v1::client::{
    ext_image_capture_source_v1::ExtImageCaptureSourceV1,
    ext_output_image_capture_source_manager_v1::ExtOutputImageCaptureSourceManagerV1,
};
use wayland_protocols::ext::image_copy_capture::v1::client::{
    ext_image_copy_capture_frame_v1::{self, ExtImageCopyCaptureFrameV1, FailureReason},
    ext_image_copy_capture_manager_v1::ExtImageCopyCaptureManagerV1,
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

mod dmabuf;
mod shm;

use crate::capture::{OutputCapture, OutputInfo};
use crate::image::Picture;

/// event-queue state. module-private -- outside callers use [`WaylandCapturer`]
#[derive(Default)]
pub(super) struct State {
    pub(super) sessions: HashMap<u32, SessionState>,
    outputs: HashMap<u32, WaylandOutput>,
    xdg_output_mgr: Option<ZxdgOutputManagerV1>,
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
}

impl WaylandCapturer {
    /// connect, bind globals, and roundtrip until outputs are advertised
    pub fn new() -> Result<Self> {
        let conn = Connection::connect_to_env()
            .context("WAYLAND_DISPLAY not set or compositor unreachable")?;
        let (bindings, state, event_queue) = setup(&conn)?;
        Ok(Self {
            _conn: conn,
            bindings,
            state,
            event_queue,
        })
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

    fn capture_all(
        &mut self,
        outputs: &[OutputInfo],
        modifier_query: &dyn Fn(u32) -> Vec<u64>,
        include_cursor: bool,
    ) -> Result<Vec<OutputCapture>> {
        let debug = std::env::var_os("AWRF_DEBUG").is_some();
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
            if debug {
                eprintln!(
                    "[diag] dmabuf captured {} output(s) in {:.1}ms",
                    dmabufs.len(),
                    t0.elapsed().as_secs_f64() * 1000.0
                );
            }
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
        if debug {
            eprintln!(
                "[diag] shm captured {} output(s) in {:.1}ms",
                frames.len(),
                t0.elapsed().as_secs_f64() * 1000.0
            );
        }
        Ok(outputs
            .iter()
            .zip(frames)
            .map(|(info, frame)| OutputCapture::from_shm_frame(info, frame))
            .collect())
    }
}

/// bind globals + roundtrip until every wl_output has its xdg-output
/// layout. outputs are then accessible via [`State::ready_outputs`]
fn setup(conn: &Connection) -> Result<(Bindings, State, EventQueue<State>)> {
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
            qh,
        },
        state,
        event_queue,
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
