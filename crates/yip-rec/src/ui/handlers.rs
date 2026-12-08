//! sctk handler impls routing wayland events into the chrome

use std::sync::atomic::Ordering;

use smithay_client_toolkit::{
  compositor::CompositorHandler,
  delegate_compositor, delegate_keyboard, delegate_layer, delegate_output, delegate_pointer,
  delegate_registry, delegate_seat, delegate_shm,
  output::{OutputHandler, OutputState},
  registry::{ProvidesRegistryState, RegistryState},
  registry_handlers,
  seat::{
    Capability, SeatHandler, SeatState,
    keyboard::{KeyEvent, KeyboardHandler, Keysym, Modifiers as SctkModifiers},
    pointer::{BTN_LEFT, CursorIcon, PointerEvent, PointerEventKind, PointerHandler, ThemeSpec},
  },
  shell::{
    WaylandSurface,
    wlr_layer::{KeyboardInteractivity, LayerShellHandler, LayerSurface, LayerSurfaceConfigure},
  },
  shm::{Shm, ShmHandler},
};
use wayland_client::{
  Connection, QueueHandle, delegate_noop,
  protocol::{
    wl_keyboard::WlKeyboard, wl_output::WlOutput, wl_pointer::WlPointer, wl_seat::WlSeat,
    wl_surface::WlSurface,
  },
};
use wayland_protocols::wp::viewporter::client::{
  wp_viewport::WpViewport, wp_viewporter::WpViewporter,
};

use yip_capture::Compositor;

use super::geom::build_geom;
use super::{UiState, drop_surface};
use crate::session::PHASE_RECORDING;

impl CompositorHandler for UiState {
  fn scale_factor_changed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlSurface, _: i32) {
  }
  fn transform_changed(
    &mut self,
    _: &Connection,
    _: &QueueHandle<Self>,
    _: &WlSurface,
    _: wayland_client::protocol::wl_output::Transform,
  ) {
  }
  fn frame(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlSurface, _: u32) {
    self.frame_due = true;
    self.frame_requested = false;
  }
  fn surface_enter(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlSurface, _: &WlOutput) {}
  fn surface_leave(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlSurface, _: &WlOutput) {}
}

impl OutputHandler for UiState {
  fn output_state(&mut self) -> &mut OutputState {
    &mut self.output
  }
  fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: WlOutput) {}
  fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: WlOutput) {}
  fn output_destroyed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: WlOutput) {}
}

impl SeatHandler for UiState {
  fn seat_state(&mut self) -> &mut SeatState {
    &mut self.seat
  }
  fn new_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: WlSeat) {}
  fn new_capability(
    &mut self,
    _: &Connection,
    qh: &QueueHandle<Self>,
    seat: WlSeat,
    capability: Capability,
  ) {
    match capability {
      Capability::Pointer if self.pointer.is_none() => {
        let cursor_surface = self.compositor.create_surface(qh);
        match self.seat.get_pointer_with_theme(
          qh,
          &seat,
          self.shm.wl_shm(),
          cursor_surface,
          ThemeSpec::default(),
        ) {
          Ok(p) => self.pointer = Some(p),
          Err(e) => tracing::debug!("chrome has no pointer: {e}"),
        }
      }
      Capability::Keyboard if self.keyboard.is_none() => {
        match self.seat.get_keyboard(qh, &seat, None) {
          Ok(k) => self.keyboard = Some(k),
          Err(e) => tracing::debug!("chrome has no keyboard: {e}"),
        }
      }
      _ => {}
    }
  }
  fn remove_capability(
    &mut self,
    _: &Connection,
    _: &QueueHandle<Self>,
    _: WlSeat,
    capability: Capability,
  ) {
    match capability {
      Capability::Pointer => self.pointer = None,
      Capability::Keyboard => self.keyboard = None,
      _ => {}
    }
  }
  fn remove_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: WlSeat) {}
}

impl KeyboardHandler for UiState {
  fn enter(
    &mut self,
    _: &Connection,
    _: &QueueHandle<Self>,
    _: &WlKeyboard,
    _: &WlSurface,
    _: u32,
    _: &[u32],
    _: &[Keysym],
  ) {
  }
  fn leave(
    &mut self,
    _: &Connection,
    _: &QueueHandle<Self>,
    _: &WlKeyboard,
    _: &WlSurface,
    _: u32,
  ) {
    if self.spec.compositor == Compositor::Kwin {
      self.set_keyboard_interactivity(KeyboardInteractivity::None);
    }
  }
  fn press_key(
    &mut self,
    _: &Connection,
    _: &QueueHandle<Self>,
    _: &WlKeyboard,
    _: u32,
    event: KeyEvent,
  ) {
    if event.keysym == Keysym::Escape {
      tracing::debug!(phase = self.phase(), "chrome escape pressed");
      self.request_cancel_or_stop();
    }
  }
  fn repeat_key(
    &mut self,
    _: &Connection,
    _: &QueueHandle<Self>,
    _: &WlKeyboard,
    _: u32,
    _: KeyEvent,
  ) {
  }
  fn release_key(
    &mut self,
    _: &Connection,
    _: &QueueHandle<Self>,
    _: &WlKeyboard,
    _: u32,
    _: KeyEvent,
  ) {
  }
  fn update_modifiers(
    &mut self,
    _: &Connection,
    _: &QueueHandle<Self>,
    _: &WlKeyboard,
    _: u32,
    _: SctkModifiers,
    _: smithay_client_toolkit::seat::keyboard::RawModifiers,
    _: u32,
  ) {
  }
}

impl PointerHandler for UiState {
  fn pointer_frame(
    &mut self,
    conn: &Connection,
    _: &QueueHandle<Self>,
    _: &WlPointer,
    events: &[PointerEvent],
  ) {
    let Some(scale) = self.geom.as_ref().map(|g| g.scale) else {
      return;
    };
    for ev in events {
      // events only arrive inside the input region (the panel).
      // positions convert to the chrome's physical space
      let phys = (ev.position.0 * scale, ev.position.1 * scale);
      tracing::trace!(kind = ?ev.kind, x = phys.0, y = phys.1, "chrome pointer event");
      match ev.kind {
        PointerEventKind::Enter { .. } => {
          self.panel_pointer = Some(phys);
          if let Some(p) = self.pointer.as_ref() {
            // best effort. a themeless environment keeps the
            // previous cursor
            let _ = p.set_cursor(conn, CursorIcon::Pointer);
          }
        }
        PointerEventKind::Leave { .. } => self.panel_pointer = None,
        PointerEventKind::Motion { .. } => self.panel_pointer = Some(phys),
        PointerEventKind::Press { button, .. } if button == BTN_LEFT => {
          // presses only land on the panel. on KWin the chrome starts
          // accepting focus here, and KWin focuses it when that commits
          if self.spec.compositor == Compositor::Kwin {
            self.set_keyboard_interactivity(KeyboardInteractivity::OnDemand);
          }
          let Some(geom) = self.geom.as_ref() else {
            continue;
          };
          if geom.stop.contains(phys.0, phys.1) && self.phase() == PHASE_RECORDING {
            tracing::debug!("chrome stop button pressed");
            self.control.stop.store(true, Ordering::Release);
          } else if geom.abort.contains(phys.0, phys.1) {
            tracing::debug!(phase = self.phase(), "chrome abort button pressed");
            self.request_abort();
          }
        }
        _ => {}
      }
    }
  }
}

impl LayerShellHandler for UiState {
  fn closed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &LayerSurface) {
    // the compositor took the surface away. recording continues without
    // chrome, and nothing draws to the dead surface
    tracing::warn!("compositor closed the recording ui surface");
    drop_surface(self);
  }
  fn configure(
    &mut self,
    _: &Connection,
    _: &QueueHandle<Self>,
    layer: &LayerSurface,
    configure: LayerSurfaceConfigure,
    _serial: u32,
  ) {
    let logical = (configure.new_size.0.max(1), configure.new_size.1.max(1));
    if let Some(vp) = &self.viewport {
      vp.set_destination(logical.0 as i32, logical.1 as i32);
    }
    let geom = build_geom(
      &self.spec,
      self.current_output,
      logical,
      self.viewport.is_some(),
    );
    tracing::debug!(
      logical_w = logical.0,
      logical_h = logical.1,
      scale = geom.scale,
      buffer_scale = geom.buffer_scale,
      exact = self.viewport.is_some(),
      panel = ?geom.panel,
      "chrome surface configured"
    );
    // set before the first attach, so no buffer is read at the wrong scale
    layer
      .wl_surface()
      .set_buffer_scale(geom.buffer_scale as i32);
    self.geom = Some(geom);
    // force a repaint even if phase/step haven't moved
    self.drawn = (u8::MAX, u32::MAX);
    self.repaint_all = true;
  }
}

impl ShmHandler for UiState {
  fn shm_state(&mut self) -> &mut Shm {
    &mut self.shm
  }
}

impl ProvidesRegistryState for UiState {
  fn registry(&mut self) -> &mut RegistryState {
    &mut self.registry
  }
  registry_handlers!(OutputState, SeatState);
}

delegate_compositor!(UiState);
delegate_output!(UiState);
delegate_seat!(UiState);
delegate_keyboard!(UiState);
delegate_pointer!(UiState);
delegate_layer!(UiState);
delegate_registry!(UiState);
delegate_shm!(UiState);
delegate_noop!(UiState: WpViewporter);
delegate_noop!(UiState: WpViewport);
