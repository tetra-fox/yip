//! Wayland `Dispatch` event handlers for [`super::State`]
//!
//! each handler folds one protocol's events into the matching `State` field
//! (output layout, capture-session progress, toplevel list, hyprland frame
//! state, KWin screencast replies). the capture drivers and recording feeds
//! read those fields between blocking dispatches

use wayland_client::{
  Connection, Dispatch, Proxy, QueueHandle, WEnum, delegate_noop, event_created_child,
  globals::GlobalListContents,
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
use wayland_protocols_hyprland::toplevel_export::v1::client::{
  hyprland_toplevel_export_frame_v1::{self, HyprlandToplevelExportFrameV1},
  hyprland_toplevel_export_manager_v1::HyprlandToplevelExportManagerV1,
};
use wayland_protocols_plasma::screencast::v1::client::{
  zkde_screencast_stream_unstable_v1::{self, ZkdeScreencastStreamUnstableV1},
  zkde_screencast_unstable_v1::ZkdeScreencastUnstableV1,
};

use super::{SessionState, State, ToplevelEntry};
use crate::BufferTransform;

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
        name,
        interface,
        version,
      } if interface == wl_output::WlOutput::interface().name => {
        // monitor hot-plugged. bind it so later captures include it.
        // ready_outputs() filters it out until wl_output.done +
        // xdg_output.logical_size arrive
        state.bind_output(registry, name, version, qh);
      }
      wl_registry::Event::GlobalRemove { name } => {
        // monitor unplugged. the lookup is keyed by name, so an
        // unrelated global's removal is a no-op
        if let Some(output) = state.outputs.remove(&name) {
          output.xdg_output.destroy();
          // wl_output has no destructor before v3, so the server keeps
          // the object until disconnect
          if output.output.version() >= 3 {
            output.output.release();
          }
        }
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
    (): &(),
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
      wl_output::Event::Geometry {
        transform: WEnum::Value(t),
        ..
      } => info.transform = super::buffer_transform(t),
      wl_output::Event::Done => info.done = true,
      wl_output::Event::Mode {
        flags,
        width,
        height,
        refresh: _,
      } => {
        // wl_output fires Mode once per supported mode. only the
        // Current one gives the panel's pixel dimensions. v4 still
        // emits these even though logical layout moved to xdg-output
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
      ext_image_copy_capture_session_v1::Event::Done => s.done = true,
      ext_image_copy_capture_session_v1::Event::Stopped => {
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
    (): &(),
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
    (): &(),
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
    _: &ZkdeScreencastStreamUnstableV1,
    event: zkde_screencast_stream_unstable_v1::Event,
    (): &(),
    _: &Connection,
    _: &QueueHandle<Self>,
  ) {
    use super::screencast::Reply;
    state.screencast = Some(match event {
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
