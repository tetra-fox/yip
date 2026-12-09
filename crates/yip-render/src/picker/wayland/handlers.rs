//! sctk handler impls routing wayland events into the picker

use smithay_client_toolkit::{
  compositor::CompositorHandler,
  delegate_compositor, delegate_keyboard, delegate_layer, delegate_output, delegate_pointer,
  delegate_registry, delegate_seat, delegate_shm, delegate_xdg_shell, delegate_xdg_window,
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
    wlr_layer::{LayerShellHandler, LayerSurface, LayerSurfaceConfigure},
    xdg::window::{Window as XdgWindow, WindowConfigure, WindowHandler},
  },
  shm::{Shm, ShmHandler},
};
use wayland_client::{
  Connection, Dispatch, Proxy, QueueHandle, delegate_noop,
  protocol::{
    wl_keyboard::WlKeyboard, wl_output::WlOutput, wl_pointer::WlPointer, wl_seat::WlSeat,
    wl_surface::WlSurface,
  },
};
use wayland_protocols::wp::fractional_scale::v1::client::{
  wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1,
  wp_fractional_scale_v1::{self, WpFractionalScaleV1},
};
use wayland_protocols::wp::pointer_warp::v1::client::wp_pointer_warp_v1::WpPointerWarpV1;
use wayland_protocols::wp::viewporter::client::{
  wp_viewport::WpViewport, wp_viewporter::WpViewporter,
};
use wayland_protocols_plasma::fake_input::client::org_kde_kwin_fake_input::OrgKdeKwinFakeInput;
use wayland_protocols_wlr::virtual_pointer::v1::client::{
  zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1,
  zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1,
};

use super::magnifier::request_mag_capture;
use super::{AppState, Scaling, WaylandWarp, apply_scaling_change, route_input};
use crate::picker::app::PickerOutcome;
use crate::picker::geom::Modifiers;
use crate::picker::input::{PickerButton, PickerInput, PickerKey};

/// maps an xkb keysym to a picker key, `None` for keys the picker ignores
const fn map_keysym(sym: Keysym) -> Option<PickerKey> {
  match sym {
    Keysym::Escape => Some(PickerKey::Escape),
    Keysym::space => Some(PickerKey::Space),
    Keysym::Up => Some(PickerKey::ArrowUp),
    Keysym::Down => Some(PickerKey::ArrowDown),
    Keysym::Left => Some(PickerKey::ArrowLeft),
    Keysym::Right => Some(PickerKey::ArrowRight),
    Keysym::Tab => Some(PickerKey::Tab),
    _ => None,
  }
}

impl CompositorHandler for AppState {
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
  fn frame(&mut self, _: &Connection, _: &QueueHandle<Self>, surface: &WlSurface, _: u32) {
    // a frame callback from pump_dirty or the magnifier
    // resolved. the window may render again, tick_tween marks windows
    // stale and dirty, and pump_dirty after this batch renders them and
    // asks for the next callback
    if let Some(&idx) = self.surface_to_window.get(&surface.id()) {
      tracing::trace!(window = idx, "picker frame callback");
      self.windows[idx].frame_pending = false;
      if let Some(mag) = self.mag.as_mut() {
        mag.painted(idx);
      }
    }
    if let Some(picker) = self.picker.as_mut() {
      crate::picker::app::tick_tween(picker);
    }
    // the compositor painted: the magnified pixels may have changed
    request_mag_capture(self);
  }
  fn surface_enter(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlSurface, _: &WlOutput) {}
  fn surface_leave(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlSurface, _: &WlOutput) {}
}

impl OutputHandler for AppState {
  fn output_state(&mut self) -> &mut OutputState {
    &mut self.output
  }
  fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: WlOutput) {}
  fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: WlOutput) {}
  fn output_destroyed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: WlOutput) {}
}

impl SeatHandler for AppState {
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
        // themed pointer so we can set the crosshair cursor.
        // `wp_cursor_shape_v1` is the fast path (send an enum). the
        // legacy fallback loads a cursor image from `XCURSOR_THEME`
        let cursor_surface = self.compositor.create_surface(qh);
        match self.seat.get_pointer_with_theme(
          qh,
          &seat,
          self.shm.wl_shm(),
          cursor_surface,
          ThemeSpec::default(),
        ) {
          Ok(p) => {
            tracing::debug!("picker pointer bound");
            self.pointer = Some(p);
          }
          Err(e) => tracing::warn!("themed pointer init failed: {e}"),
        }
      }
      Capability::Keyboard if self.keyboard.is_none() => {
        // get_keyboard_with_repeat installs a calloop timer at the
        // compositor's repeat rate. press_key, repeat_key and the timer
        // all route PickerInput::KeyPressed, the last two as repeats
        let loop_handle = self.loop_handle.clone();
        match self.seat.get_keyboard_with_repeat(
          qh,
          &seat,
          None,
          loop_handle,
          Box::new(|state, _kbd, event| {
            if let Some(key) = map_keysym(event.keysym) {
              route_input(state, PickerInput::KeyPressed { key, repeat: true });
            }
          }),
        ) {
          Ok(k) => {
            tracing::debug!("picker keyboard bound");
            self.keyboard = Some(k);
          }
          Err(e) => tracing::warn!("keyboard init failed: {e}"),
        }
        // same seat gets the virtual pointer for arrow-key nudges, unless
        // a warp is already bound. with no warp at all the picker still
        // works, the OS cursor just doesn't follow arrow keys
        if self.cursor_warp.is_none()
          && let Some(mgr) = &self.virtual_pointer_mgr
        {
          tracing::debug!("picker virtual pointer created for arrow-key nudges");
          let vp = mgr.create_virtual_pointer(Some(&seat), qh, ());
          self.cursor_warp = Some(WaylandWarp::VirtualPointer(vp));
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

impl KeyboardHandler for AppState {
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
  }
  fn press_key(
    &mut self,
    _: &Connection,
    _: &QueueHandle<Self>,
    _: &WlKeyboard,
    _: u32,
    event: KeyEvent,
  ) {
    if let Some(key) = map_keysym(event.keysym) {
      route_input(self, PickerInput::KeyPressed { key, repeat: false });
    }
  }
  // compositor-side key repeats land here, timer repeats in the
  // get_keyboard_with_repeat callback. both nudge the same way
  fn repeat_key(
    &mut self,
    _: &Connection,
    _: &QueueHandle<Self>,
    _: &WlKeyboard,
    _: u32,
    event: KeyEvent,
  ) {
    if let Some(key) = map_keysym(event.keysym) {
      route_input(self, PickerInput::KeyPressed { key, repeat: true });
    }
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
    modifiers: SctkModifiers,
    _: smithay_client_toolkit::seat::keyboard::RawModifiers,
    _: u32,
  ) {
    let mods = Modifiers {
      shift: modifiers.shift,
      ctrl: modifiers.ctrl,
      alt: modifiers.alt,
    };
    if mods != self.modifiers {
      self.modifiers = mods;
      route_input(self, PickerInput::Modifiers { mods });
    }
  }
}

impl PointerHandler for AppState {
  fn pointer_frame(
    &mut self,
    conn: &Connection,
    _: &QueueHandle<Self>,
    _: &WlPointer,
    events: &[PointerEvent],
  ) {
    for ev in events {
      let win_idx = self.surface_to_window.get(&ev.surface.id()).copied();
      match ev.kind {
        PointerEventKind::Enter { serial } => {
          let Some(idx) = win_idx else { continue };
          self.pointer_enter_serial = Some(serial);
          tracing::trace!(window = idx, "picker pointer entered");
          self.pointer_focus = Some(idx);
          // the compositor resets the cursor to default on every
          // surface crossing, so re-set it on each enter
          if let Some(p) = self.pointer.as_ref()
            && let Err(e) = p.set_cursor(conn, CursorIcon::Crosshair)
          {
            tracing::warn!("set_cursor(crosshair) failed: {e}");
          }
          send_pointer_moved(self, idx, ev.position.0, ev.position.1);
        }
        PointerEventKind::Leave { .. } if self.pointer_focus == win_idx => {
          tracing::trace!(window = ?win_idx, "picker pointer left");
          self.pointer_focus = None;
          self.wheel.reset();
        }
        PointerEventKind::Motion { .. } => {
          if let Some(idx) = self.pointer_focus {
            send_pointer_moved(self, idx, ev.position.0, ev.position.1);
          }
        }
        PointerEventKind::Press { button, .. }
          if button == BTN_LEFT && self.pointer_focus.is_some() =>
        {
          route_input(
            self,
            PickerInput::PointerButton {
              button: PickerButton::Left,
              pressed: true,
            },
          );
        }
        PointerEventKind::Release { button, .. }
          if button == BTN_LEFT && self.pointer_focus.is_some() =>
        {
          route_input(
            self,
            PickerInput::PointerButton {
              button: PickerButton::Left,
              pressed: false,
            },
          );
        }
        PointerEventKind::Axis { vertical, .. } => {
          if self.pointer_focus.is_none() {
            continue;
          }
          // prefer high-res `value120`, else the deprecated
          // `discrete` count, else absolute scroll for direction only.
          // wayland's positive is scroll-down, so negate to get up = +1
          // (zoom in)
          let steps = if vertical.value120 != 0 {
            self.wheel.push(-vertical.value120)
          } else if vertical.discrete != 0 {
            -vertical.discrete
          } else if vertical.absolute != 0.0 {
            if vertical.absolute < 0.0 { 1 } else { -1 }
          } else {
            0
          };
          if steps != 0 {
            route_input(self, PickerInput::PointerScroll { delta_steps: steps });
          }
        }
        _ => {}
      }
    }
  }
}

/// sends a pointer move, converting surface-local coords to VD coords
///
/// adds the output's logical_origin to the surface-local logical coords
fn send_pointer_moved(state: &mut AppState, window: usize, surface_x: f64, surface_y: f64) {
  let Some(picker) = state.picker.as_ref() else {
    return;
  };
  let placement = &picker.placements[picker.windows[window].placement_index];
  let position = (
    placement.logical_origin.0 as f64 + surface_x,
    placement.logical_origin.1 as f64 + surface_y,
  );
  tracing::trace!(window, ?position, "picker pointer moved");
  route_input(state, PickerInput::PointerMoved { position });
}

impl AppState {
  /// a compositor closed an overlay, which cancels the pick
  fn overlay_closed(&mut self) {
    tracing::debug!("picker surface closed by the compositor");
    self.outcome = Some(PickerOutcome::Cancelled);
    self.loop_signal.stop();
  }

  /// applies a configure to the window on `surface`, sized `size` in logical
  /// pixels or left to the client
  ///
  /// sctk acks the configure before calling this
  fn overlay_configured(&mut self, surface: &WlSurface, size: Option<(u32, u32)>) {
    let Some(&idx) = self.surface_to_window.get(&surface.id()) else {
      return;
    };
    // an overlay covers its output, so a size left to the client is the output's
    let (w, h) = size.unwrap_or(self.windows[idx].output_size);
    self.windows[idx].logical_w = w.max(1);
    self.windows[idx].logical_h = h.max(1);
    self.windows[idx].configured = true;
    apply_scaling_change(self, idx);
  }
}

impl LayerShellHandler for AppState {
  fn closed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &LayerSurface) {
    self.overlay_closed();
  }
  fn configure(
    &mut self,
    _: &Connection,
    _: &QueueHandle<Self>,
    layer: &LayerSurface,
    configure: LayerSurfaceConfigure,
    _serial: u32,
  ) {
    self.overlay_configured(layer.wl_surface(), Some(configure.new_size));
  }
}

impl WindowHandler for AppState {
  fn request_close(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &XdgWindow) {
    self.overlay_closed();
  }
  fn configure(
    &mut self,
    _: &Connection,
    _: &QueueHandle<Self>,
    window: &XdgWindow,
    configure: WindowConfigure,
    _serial: u32,
  ) {
    let size = match configure.new_size {
      (Some(w), Some(h)) => Some((w.get(), h.get())),
      _ => None,
    };
    self.overlay_configured(window.wl_surface(), size);
  }
}

impl ProvidesRegistryState for AppState {
  fn registry(&mut self) -> &mut RegistryState {
    &mut self.registry
  }
  registry_handlers!(OutputState, SeatState);
}

// wp_fractional_scale_v1 -> PreferredScale (sctk ships no handler). the
// proxy's user-data is the window index, so dispatch resolves without an
// ObjectId lookup
impl Dispatch<WpFractionalScaleV1, usize> for AppState {
  fn event(
    state: &mut Self,
    _: &WpFractionalScaleV1,
    event: wp_fractional_scale_v1::Event,
    idx: &usize,
    _: &Connection,
    _: &QueueHandle<Self>,
  ) {
    let wp_fractional_scale_v1::Event::PreferredScale { scale } = event else {
      return;
    };
    let Some(win) = state.windows.get_mut(*idx) else {
      return;
    };
    if let Scaling::Fractional { scale_120, .. } = &mut win.scaling {
      *scale_120 = Some(scale);
    }
    apply_scaling_change(state, *idx);
  }
}

impl ShmHandler for AppState {
  fn shm_state(&mut self) -> &mut Shm {
    &mut self.shm
  }
}

delegate_compositor!(AppState);
delegate_output!(AppState);
delegate_seat!(AppState);
delegate_keyboard!(AppState);
delegate_pointer!(AppState);
delegate_layer!(AppState);
delegate_xdg_shell!(AppState);
delegate_xdg_window!(AppState);
delegate_registry!(AppState);
delegate_shm!(AppState);

// these interfaces define no events
delegate_noop!(AppState: WpViewporter);
delegate_noop!(AppState: WpViewport);
delegate_noop!(AppState: WpFractionalScaleManagerV1);
delegate_noop!(AppState: WpPointerWarpV1);
// virtual-pointer protocol: no events at the manager or per-pointer object
delegate_noop!(AppState: ZwlrVirtualPointerManagerV1);
delegate_noop!(AppState: ZwlrVirtualPointerV1);
// KWin fake input: requests only, the protocol defines no events
delegate_noop!(AppState: OrgKdeKwinFakeInput);
