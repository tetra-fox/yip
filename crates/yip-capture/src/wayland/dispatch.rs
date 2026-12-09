//! Wayland `Dispatch` event handlers for [`super::State`]
//!
//! each handler folds one protocol's events into the matching `State` field
//! (capture-session progress, hyprland frame state, KWin screencast
//! replies). the capture drivers and recording feeds read those
//! fields between blocking dispatches. the registry, output layout,
//! toplevel list and wl_shm go through sctk's handlers

use smithay_client_toolkit::foreign_toplevel_list::{
  ForeignToplevelList, ForeignToplevelListHandler,
};
use smithay_client_toolkit::output::{OutputHandler, OutputState};
use smithay_client_toolkit::registry::{ProvidesRegistryState, RegistryState};
use smithay_client_toolkit::shm::{Shm, ShmHandler};
use smithay_client_toolkit::{
  delegate_foreign_toplevel_list, delegate_output, delegate_registry, delegate_shm,
  registry_handlers,
};
use wayland_client::{
  Connection, Dispatch, QueueHandle, WEnum, delegate_noop,
  protocol::{wl_buffer, wl_output},
};
use wayland_protocols::ext::foreign_toplevel_list::v1::client::ext_foreign_toplevel_handle_v1::ExtForeignToplevelHandleV1;
use wayland_protocols::ext::image_capture_source::v1::client::{
  ext_foreign_toplevel_image_capture_source_manager_v1::ExtForeignToplevelImageCaptureSourceManagerV1,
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
use wayland_protocols_hyprland::toplevel_export::v1::client::{
  hyprland_toplevel_export_frame_v1::{self, HyprlandToplevelExportFrameV1},
  hyprland_toplevel_export_manager_v1::HyprlandToplevelExportManagerV1,
};
use wayland_protocols_plasma::screencast::v1::client::{
  zkde_screencast_stream_unstable_v1::{self, ZkdeScreencastStreamUnstableV1},
  zkde_screencast_unstable_v1::ZkdeScreencastUnstableV1,
};

use super::{SessionState, State};
use crate::BufferTransform;

impl ProvidesRegistryState for State {
  fn registry(&mut self) -> &mut RegistryState {
    &mut self.registry
  }
  registry_handlers!(OutputState);
}

// readiness is read from OutputState on each request, so a change needs no
// bookkeeping here
impl OutputHandler for State {
  fn output_state(&mut self) -> &mut OutputState {
    &mut self.outputs
  }

  fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, output: wl_output::WlOutput) {
    let info = self
      .outputs
      .info(&output)
      .expect("sctk announces outputs after done");
    tracing::debug!(output = info.id, name = ?info.name, "output ready");
  }

  fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, output: wl_output::WlOutput) {
    let info = self
      .outputs
      .info(&output)
      .expect("sctk announces outputs after done");
    tracing::trace!(output = info.id, name = ?info.name, "output updated");
  }

  fn output_destroyed(
    &mut self,
    _: &Connection,
    _: &QueueHandle<Self>,
    output: wl_output::WlOutput,
  ) {
    // an output removed before its first done has no info to name it by
    if let Some(info) = self.outputs.info(&output) {
      tracing::debug!(output = info.id, name = ?info.name, "output removed");
    } else {
      tracing::debug!("output removed before it advertised itself");
    }
  }
}

// lookups scan ForeignToplevelList on each request, so a change needs no
// bookkeeping here
impl ForeignToplevelListHandler for State {
  fn foreign_toplevel_list_state(&mut self) -> &mut ForeignToplevelList {
    &mut self.toplevels
  }

  fn new_toplevel(
    &mut self,
    _: &Connection,
    _: &QueueHandle<Self>,
    toplevel: ExtForeignToplevelHandleV1,
  ) {
    let info = self
      .toplevels
      .info(&toplevel)
      .expect("sctk announces toplevels after done");
    tracing::trace!(identifier = %info.identifier, app_id = %info.app_id, "toplevel mapped");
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
    toplevel: ExtForeignToplevelHandleV1,
  ) {
    // a toplevel closed before its first done has no info to name it by
    if let Some(info) = self.toplevels.info(&toplevel) {
      tracing::trace!(identifier = %info.identifier, "toplevel closed");
    } else {
      tracing::trace!("toplevel closed before it advertised itself");
    }
  }
}

impl ShmHandler for State {
  fn shm_state(&mut self) -> &mut Shm {
    &mut self.shm
  }
}

delegate_registry!(State);
delegate_output!(State);
delegate_foreign_toplevel_list!(State);
delegate_shm!(State);

delegate_noop!(State: ignore wl_buffer::WlBuffer);
delegate_noop!(State: ignore ExtOutputImageCaptureSourceManagerV1);
delegate_noop!(State: ignore ExtImageCaptureSourceV1);
delegate_noop!(State: ignore ExtImageCopyCaptureManagerV1);
delegate_noop!(State: ignore ExtForeignToplevelImageCaptureSourceManagerV1);
delegate_noop!(State: ignore HyprlandToplevelExportManagerV1);
delegate_noop!(State: ignore ZkdeScreencastUnstableV1);
// linux-dmabuf-v1's per-device Format/Modifier events (deprecated since
// v4) are ignored. we use the per-session DmabufFormat/DmabufDevice events
// instead
delegate_noop!(State: ignore ZwpLinuxDmabufV1);

impl Dispatch<ZwpLinuxBufferParamsV1, ()> for State {
  fn event(
    _: &mut Self,
    _: &ZwpLinuxBufferParamsV1,
    _event: zwp_linux_buffer_params_v1::Event,
    (): &(),
    _: &Connection,
    _: &QueueHandle<Self>,
  ) {
    // create_immed never sends created. a failed import arrives as a fatal
    // protocol error or as the frame's failed event, which the dmabuf
    // driver turns into the shm fallback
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
    if matches!(
      event,
      ext_image_copy_capture_session_v1::Event::BufferSize { .. }
        | ext_image_copy_capture_session_v1::Event::ShmFormat { .. }
        | ext_image_copy_capture_session_v1::Event::DmabufDevice { .. }
        | ext_image_copy_capture_session_v1::Event::DmabufFormat { .. }
    ) {
      s.constraint_arrived();
    }
    match event {
      ext_image_copy_capture_session_v1::Event::BufferSize { width, height } => {
        tracing::trace!(session = id, width, height, "capture session buffer size");
        s.width = width;
        s.height = height;
      }
      ext_image_copy_capture_session_v1::Event::ShmFormat {
        format: WEnum::Value(f),
      } => {
        s.formats.push(f);
      }
      ext_image_copy_capture_session_v1::Event::DmabufDevice { device } => {
        // device is a packed dev_t. accept only the 8-byte form
        if let Ok(arr) = <[u8; 8]>::try_from(device.as_slice()) {
          let dev = u64::from_ne_bytes(arr);
          tracing::trace!(
            session = id,
            dev = format_args!("{dev:#x}"),
            "capture session dmabuf device"
          );
          s.dmabuf_device = Some(dev);
          state.last_dmabuf_dev = Some(dev);
        }
      }
      ext_image_copy_capture_session_v1::Event::DmabufFormat { format, modifiers } => {
        let mods: Vec<u64> = modifiers
          .as_chunks::<8>()
          .0
          .iter()
          .map(|c| u64::from_ne_bytes(*c))
          .collect();
        s.dmabuf_formats.push((format, mods));
      }
      ext_image_copy_capture_session_v1::Event::Done => {
        tracing::trace!(
          session = id,
          shm_formats = s.formats.len(),
          dmabuf_formats = s.dmabuf_formats.len(),
          "capture session constraints done",
        );
        s.done = true;
      }
      ext_image_copy_capture_session_v1::Event::Stopped => {
        tracing::trace!(session = id, "capture session stopped");
        s.failed = Some(FailureReason::Stopped);
      }
      _ => {}
    }
  }
}

impl SessionState {
  /// starts a new constraint batch on the first constraint after done
  ///
  /// the new batch replaces the previous one whole (a resized source, a
  /// window moved to another gpu)
  fn constraint_arrived(&mut self) {
    if self.done {
      self.done = false;
      self.formats.clear();
      self.dmabuf_formats.clear();
      self.dmabuf_device = None;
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
      ext_image_copy_capture_frame_v1::Event::Ready => {
        tracing::trace!(session = id, "capture frame ready");
        s.ready = true;
      }
      ext_image_copy_capture_frame_v1::Event::Failed { reason } => {
        tracing::trace!(session = id, ?reason, "capture frame failed");
        // a reason newer than this build still ends the frame
        s.failed = Some(match reason {
          WEnum::Value(r) => r,
          WEnum::Unknown(_) => FailureReason::Unknown,
        });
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
    (): &(),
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
        tracing::trace!(?format, width, height, stride, "hyprland frame shm buffer");
        s.format = Some(format);
        s.width = width;
        s.height = height;
        s.stride = stride;
      }
      hyprland_toplevel_export_frame_v1::Event::LinuxDmabuf {
        format,
        width,
        height,
      } => {
        tracing::trace!(
          fourcc = format_args!("{format:#x}"),
          width,
          height,
          "hyprland frame dmabuf buffer",
        );
        s.dmabuf = Some((format, width, height));
      }
      hyprland_toplevel_export_frame_v1::Event::BufferDone => {
        s.buffer_done = true;
      }
      hyprland_toplevel_export_frame_v1::Event::Flags {
        flags: WEnum::Value(f),
      } => {
        s.transform = if f.contains(hyprland_toplevel_export_frame_v1::Flags::YInvert) {
          BufferTransform::Flipped180
        } else {
          BufferTransform::Normal
        };
      }
      hyprland_toplevel_export_frame_v1::Event::Ready { .. } => {
        s.ready = true;
      }
      hyprland_toplevel_export_frame_v1::Event::Failed => {
        tracing::trace!("hyprland frame failed");
        s.failed = true;
      }
      // damage is ignored because the whole buffer is read
      _ => {}
    }
  }
}

impl Dispatch<ZkdeScreencastStreamUnstableV1, ()> for State {
  fn event(
    state: &mut Self,
    stream: &ZkdeScreencastStreamUnstableV1,
    event: zkde_screencast_stream_unstable_v1::Event,
    (): &(),
    _: &Connection,
    _: &QueueHandle<Self>,
  ) {
    use super::screencast::Reply;
    tracing::debug!(?event, "KWin screencast reply");
    // an earlier cast's late event isn't the pending request's answer
    let Some(pending) = state.screencast.as_mut().filter(|p| &p.stream == stream) else {
      return;
    };
    pending.reply = Some(match event {
      zkde_screencast_stream_unstable_v1::Event::Created { node } => Reply::Created(node),
      zkde_screencast_stream_unstable_v1::Event::Failed { error } => Reply::Failed(error),
      zkde_screencast_stream_unstable_v1::Event::Closed => Reply::Closed,
      _ => return,
    });
  }
}

#[cfg(test)]
mod tests {
  use super::SessionState;

  #[test]
  fn a_constraint_after_done_replaces_the_batch() {
    let mut s = SessionState::default();
    s.constraint_arrived();
    s.dmabuf_formats.push((1, vec![0]));
    s.dmabuf_device = Some(7);
    s.constraint_arrived();
    s.dmabuf_formats.push((2, vec![0]));
    assert_eq!(s.dmabuf_formats.len(), 2, "one batch accumulates");
    s.done = true;

    s.constraint_arrived();
    assert!(!s.done);
    assert_eq!(s.dmabuf_formats, []);
    assert_eq!(s.dmabuf_device, None);
  }
}
