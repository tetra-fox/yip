//! Wayland connection bootstrap: bind the compositor globals the capturer
//! needs and roundtrip until every wl_output has reported its xdg-output
//! logical layout. [`super::WaylandCapturer::new`] calls [`setup`] once at
//! connect; hot-plugged outputs are bound later by the wl_registry Dispatch
//! handler in `dispatch.rs`

use anyhow::{Context, Result, bail};
use wayland_client::{
    Connection, EventQueue, Proxy, QueueHandle,
    globals::{GlobalList, registry_queue_init},
    protocol::{wl_output, wl_shm},
};
use wayland_protocols::ext::foreign_toplevel_list::v1::client::ext_foreign_toplevel_list_v1::ExtForeignToplevelListV1;
use wayland_protocols::ext::image_capture_source::v1::client::ext_output_image_capture_source_manager_v1::ExtOutputImageCaptureSourceManagerV1;
use wayland_protocols::ext::image_capture_source::v1::client::ext_foreign_toplevel_image_capture_source_manager_v1::ExtForeignToplevelImageCaptureSourceManagerV1;
use wayland_protocols::ext::image_copy_capture::v1::client::ext_image_copy_capture_manager_v1::ExtImageCopyCaptureManagerV1;
use wayland_protocols::wp::linux_dmabuf::zv1::client::zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1;
use wayland_protocols::xdg::xdg_output::zv1::client::zxdg_output_manager_v1::ZxdgOutputManagerV1;
use wayland_protocols_hyprland::toplevel_export::v1::client::hyprland_toplevel_export_manager_v1::HyprlandToplevelExportManagerV1;

use super::kwin::KwinScreenshot;
use super::{Bindings, ExtCapture, OutputPath, State, WaylandOutput};

/// bind globals + roundtrip until every wl_output has its xdg-output
/// layout, after which outputs are accessible via [`State::ready_outputs`]
pub(super) fn setup(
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
  // v3 gives `add(fd, plane, offset, stride, mod_hi, mod_lo)`. the
  // per-device format/modifier events (deprecated since v4) go unused;
  // we read the per-session DmabufFormat/DmabufDevice events instead.
  // optional: missing dmabuf-v1 means the shm path
  let linux_dmabuf: Option<ZwpLinuxDmabufV1> = globals.bind(&qh, 3..=4, ()).ok();
  let xdg_output_mgr: ZxdgOutputManagerV1 = globals.bind(&qh, 1..=3, ()).context(
    "compositor does not expose xdg-output-unstable-v1 (needed for accurate \
         logical layout under fractional scaling)",
  )?;
  // optional. window-mode needs it and the ext toplevel source manager,
  // without either it falls back to crop-from-desktop
  let toplevel_list: Option<ExtForeignToplevelListV1> = globals.bind(&qh, 1..=1, ()).ok();
  let output_path = bind_output_path(&globals, &qh, toplevel_list.is_some())?;
  // Hyprland-only, preferred when present (address-based capture has no
  // metadata-matching ambiguity). other compositors use the ext path
  let hypr_export_mgr: Option<HyprlandToplevelExportManagerV1> = globals.bind(&qh, 1..=1, ()).ok();

  let mut state = State::default();
  bind_outputs(&globals, &qh, &xdg_output_mgr, &mut state)?;
  // store the manager so wl_registry dispatch can bind xdg_output for
  // hot-plugged outputs
  state.xdg_output_mgr = Some(xdg_output_mgr);

  while !state.all_outputs_ready() {
    event_queue.blocking_dispatch(&mut state)?;
  }

  Ok((
    Bindings {
      shm,
      output_path,
      linux_dmabuf,
      hypr_export_mgr,
      qh,
    },
    state,
    event_queue,
    toplevel_list,
  ))
}

/// ext-image-copy-capture when the compositor has it, else KWin's D-Bus
/// screenshot interface. the bus is only touched when ext is missing
fn bind_output_path(
  globals: &GlobalList,
  qh: &QueueHandle<State>,
  toplevel_list_bound: bool,
) -> Result<OutputPath> {
  let source_mgr: Option<ExtOutputImageCaptureSourceManagerV1> = globals.bind(qh, 1..=1, ()).ok();
  let capture_mgr: Option<ExtImageCopyCaptureManagerV1> = globals.bind(qh, 1..=1, ()).ok();
  if let (Some(source_mgr), Some(capture_mgr)) = (source_mgr, capture_mgr) {
    let toplevel_source_mgr: Option<ExtForeignToplevelImageCaptureSourceManagerV1> =
      if toplevel_list_bound {
        globals.bind(qh, 1..=1, ()).ok()
      } else {
        None
      };
    return Ok(OutputPath::Ext(ExtCapture {
      source_mgr,
      capture_mgr,
      toplevel_source_mgr,
    }));
  }
  let stills = KwinScreenshot::connect().context(
    "compositor exposes neither ext-image-copy-capture-v1 \
     (ext_output_image_capture_source_manager_v1 + ext_image_copy_capture_manager_v1) \
     nor KWin's org.kde.KWin.ScreenShot2 D-Bus interface",
  )?;
  Ok(OutputPath::Kwin {
    stills,
    // stills don't need it. a missing global only fails a recording, which
    // says so when it asks
    #[cfg(feature = "rec")]
    screencast: globals.bind(qh, 1..=4, ()).ok(),
  })
}

fn bind_outputs(
  globals: &GlobalList,
  qh: &QueueHandle<State>,
  xdg_output_mgr: &ZxdgOutputManagerV1,
  state: &mut State,
) -> Result<()> {
  let iface = wl_output::WlOutput::interface().name;
  let names: Vec<u32> = globals.contents().with_list(|list| {
    list
      .iter()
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
