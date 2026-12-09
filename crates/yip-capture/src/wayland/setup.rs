//! Wayland connection bootstrap
//!
//! binds the compositor globals the capturer needs and roundtrips until
//! every wl_output has reported its xdg-output logical layout.
//! [`super::WaylandCapturer::new`] calls [`setup`] once at connect.
//! hot-plugged outputs are bound later by sctk's registry handler, which
//! `dispatch.rs` wires to the output state

use anyhow::{Context, Result, bail};
use smithay_client_toolkit::shm::Shm;
use wayland_client::{
    Connection, EventQueue, Proxy, QueueHandle,
    globals::{GlobalList, registry_queue_init},
    protocol::wl_output,
};
use wayland_protocols::ext::foreign_toplevel_list::v1::client::ext_foreign_toplevel_list_v1::ExtForeignToplevelListV1;
use wayland_protocols::ext::image_capture_source::v1::client::ext_output_image_capture_source_manager_v1::ExtOutputImageCaptureSourceManagerV1;
use wayland_protocols::ext::image_capture_source::v1::client::ext_foreign_toplevel_image_capture_source_manager_v1::ExtForeignToplevelImageCaptureSourceManagerV1;
use wayland_protocols::ext::image_copy_capture::v1::client::ext_image_copy_capture_manager_v1::ExtImageCopyCaptureManagerV1;
use wayland_protocols::wp::linux_dmabuf::zv1::client::zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1;
use wayland_protocols::xdg::xdg_output::zv1::client::zxdg_output_manager_v1::ZxdgOutputManagerV1;
use wayland_protocols_hyprland::toplevel_export::v1::client::hyprland_toplevel_export_manager_v1::HyprlandToplevelExportManagerV1;
use wayland_protocols_plasma::screencast::v1::client::zkde_screencast_unstable_v1::ZkdeScreencastUnstableV1;

use super::kwin::KwinScreenshot;
use super::mutter::Mutter;
use super::{Bindings, ExtCapture, OutputPath, State, wait};
use crate::Compositor;

/// binds globals and waits for every output's layout
///
/// roundtrips until every wl_output has its xdg-output layout, after which
/// outputs are accessible via [`State::ready_outputs`]
pub(super) fn setup(conn: &Connection) -> Result<(Bindings, State, EventQueue<State>)> {
  let (globals, mut event_queue) = registry_queue_init::<State>(conn)?;
  let qh = event_queue.handle();

  let shm = Shm::bind(&globals, &qh).context("compositor does not expose wl_shm")?;
  // v3 gives `add(fd, plane, offset, stride, mod_hi, mod_lo)`. optional:
  // missing dmabuf-v1 means the shm path
  let linux_dmabuf: Option<ZwpLinuxDmabufV1> = globals.bind(&qh, 3..=4, ()).ok();
  let mut state = State::new(conn, &globals, &qh, shm);
  if !state.advertises::<wl_output::WlOutput>() {
    bail!("no wl_output globals available");
  }
  // sctk treats xdg-output as optional, but an output is only ready once
  // xdg-output has sent its logical size
  if !state.advertises::<ZxdgOutputManagerV1>() {
    bail!(
      "compositor does not expose xdg-output-unstable-v1 (needed for accurate \
       logical layout under fractional scaling)"
    );
  }
  // the toplevel list is optional. with the ext toplevel source manager it
  // lets a window be captured by its ext identifier, which hyprland stills
  // fall back to and every ext window recording needs
  let toplevel_list_bound = state.advertises::<ExtForeignToplevelListV1>();
  let compositor = Compositor::detect(conn, &globals);
  let output_path = bind_output_path(&globals, &qh, compositor, toplevel_list_bound)?;
  // Hyprland-only, preferred when present (address-based capture has no
  // metadata-matching ambiguity). other compositors use the ext path
  let hypr_export_mgr: Option<HyprlandToplevelExportManagerV1> = globals.bind(&qh, 1..=1, ()).ok();

  tracing::debug!(
    linux_dmabuf = linux_dmabuf.as_ref().map(Proxy::version),
    hyprland_export = hypr_export_mgr.is_some(),
    toplevel_list = toplevel_list_bound,
    "wayland globals bound",
  );

  wait::wait_for(
    &mut event_queue,
    &mut state,
    "describe every output",
    State::all_outputs_ready,
  )?;
  tracing::debug!(
    outputs = state.ready_outputs().len(),
    "wayland outputs ready"
  );

  Ok((
    Bindings {
      compositor,
      output_path,
      linux_dmabuf,
      hypr_export_mgr,
      qh,
    },
    state,
    event_queue,
  ))
}

/// picks the output capture path the compositor supports
///
/// ext-image-copy-capture when the compositor has it, else KWin's or
/// mutter's D-Bus interfaces. the bus is only touched when ext is missing
fn bind_output_path(
  globals: &GlobalList,
  qh: &QueueHandle<State>,
  compositor: Compositor,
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
    tracing::info!(
      toplevel_source = toplevel_source_mgr.is_some(),
      "capturing over ext-image-copy-capture-v1",
    );
    return Ok(OutputPath::Ext(ExtCapture {
      source_mgr,
      capture_mgr,
      toplevel_source_mgr,
    }));
  }
  match compositor {
    Compositor::Kwin => {}
    Compositor::Gnome => {
      let mutter =
        Mutter::connect().context("GNOME without mutter's ScreenCast D-Bus interface")?;
      tracing::info!("no ext-image-copy-capture-v1, capturing over mutter ScreenCast");
      return Ok(OutputPath::Mutter(mutter));
    }
    Compositor::Hyprland | Compositor::Sway | Compositor::Cosmic | Compositor::Other => bail!(
      "{compositor} exposes no ext-image-copy-capture-v1 \
       (ext_output_image_capture_source_manager_v1 + ext_image_copy_capture_manager_v1)"
    ),
  }
  let stills = KwinScreenshot::connect().context(
    "KWin exposes neither ext-image-copy-capture-v1 nor its ScreenShot2 D-Bus interface",
  )?;
  // stills don't need it. a missing global only fails a recording, which
  // says so when it asks
  let screencast: Option<ZkdeScreencastUnstableV1> = globals.bind(qh, 1..=4, ()).ok();
  tracing::info!(
    screencast = screencast.is_some(),
    "no ext-image-copy-capture-v1, stills over KWin ScreenShot2",
  );
  Ok(OutputPath::Kwin { stills, screencast })
}
