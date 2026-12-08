//! live magnifier pixels around the cursor
//!
//! wlr-screencopy region captures where the compositor has them, else an
//! ext-image-copy-capture session per output. ext captures whole outputs and
//! wlroots reads all of one back for every frame, while a screencopy region
//! reads back only the magnified square

use std::time::Duration;

use anyhow::{Result, anyhow};
use smithay_client_toolkit::reexports::calloop::LoopHandle;
use smithay_client_toolkit::reexports::calloop::timer::{TimeoutAction, Timer};
use smithay_client_toolkit::shm::slot::SlotPool;
use wayland_client::QueueHandle;
use wayland_client::globals::GlobalList;
use wayland_client::protocol::wl_output::WlOutput;
use wayland_protocols_wlr::screencopy::v1::client::zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1;

use yip_capture::Rect;

use super::AppState;
use crate::picker::app::mark_window_dirty;

mod ext;
mod screencopy;

/// the live magnifier's capture protocol and buffers
pub(super) struct Magnifier {
  source: Source,
  /// shm pool for capture buffers, created on first use
  pool: Option<SlotPool>,
  /// last uploaded region as (window, origin, bytes)
  ///
  /// an unchanged capture skips the upload and redraw, so a static screen
  /// doesn't feed a redraw-paint-capture loop
  prev: Option<(usize, (u32, u32), Vec<u8>)>,
}

enum Source {
  Screencopy(screencopy::Screencopy),
  Ext(ext::Ext),
}

impl Magnifier {
  /// binds the protocol the magnifier captures with, `None` without one
  pub(super) fn bind(globals: &GlobalList, qh: &QueueHandle<AppState>) -> Option<Self> {
    let source = match globals.bind::<ZwlrScreencopyManagerV1, _, _>(qh, 1..=3, ()) {
      Ok(mgr) => Source::Screencopy(screencopy::Screencopy::new(mgr)),
      Err(_) => Source::Ext(ext::Ext::bind(globals, qh)?),
    };
    Some(Self {
      source,
      pool: None,
      prev: None,
    })
  }

  /// the capture protocol, for logs
  pub(super) const fn protocol(&self) -> &'static str {
    match self.source {
      Source::Screencopy(_) => "wlr-screencopy",
      Source::Ext(_) => "ext-image-copy-capture",
    }
  }

  /// notes that the compositor painted `window`
  pub(super) const fn painted(&mut self, window: usize) {
    if let Source::Screencopy(sc) = &mut self.source {
      sc.painted(window);
    }
  }
}

/// period of the magnifier's poll timer
const POLL_INTERVAL: Duration = Duration::from_millis(150);

/// starts the timer that keeps the magnifier tracking changing content
///
/// - screencopy: catches paints that fire no frame callback. frame callbacks
///   give paint-speed updates only when the compositor fires them for the
///   picker's surface, and small damage elsewhere on the output may fire
///   none. unchanged captures are skipped by a byte compare, so an idle poll
///   costs one small region copy
/// - ext: retries after a failed capture's hold or a failed buffer
///   allocation. the capture in flight follows content changes by itself
pub(super) fn start_poll_timer(handle: &LoopHandle<'static, AppState>) -> Result<()> {
  handle
    .insert_source(Timer::from_duration(POLL_INTERVAL), |_, (), state| {
      request_mag_capture(state);
      TimeoutAction::ToDuration(POLL_INTERVAL)
    })
    .map_err(|e| anyhow!("inserting magnifier timer into calloop: {e}"))?;
  Ok(())
}

/// the square around the cursor the magnifier shows
struct Target {
  window: usize,
  wl_output: WlOutput,
  /// output-local logical coords
  region: Rect,
  /// the output's physical pixels per logical pixel
  scale: (f64, f64),
}

impl Target {
  /// physical texel origin the region uploads to
  fn phys_origin(&self) -> (u32, u32) {
    (
      (self.region.min_x * self.scale.0).round() as u32,
      (self.region.min_y * self.scale.1).round() as u32,
    )
  }
}

/// brings the magnifier's pixels up to date around the cursor
///
/// does nothing while the magnifier is hidden or off on the cursor's
/// output. runs after every dispatch batch, on each frame callback and on
/// the poll timer, and each protocol paces its own captures
pub(super) fn request_mag_capture(state: &mut AppState) {
  if state.outcome.is_some() {
    return;
  }
  let Some(target) = target(state) else {
    return;
  };
  match state.mag.as_ref().map(|m| &m.source) {
    Some(Source::Screencopy(_)) => screencopy::request(state, &target),
    Some(Source::Ext(_)) => ext::request(state, &target),
    None => {}
  }
}

fn target(state: &AppState) -> Option<Target> {
  let picker = state.picker.as_ref()?;
  if !picker.live_mag || !picker.hud_visible {
    return None;
  }
  let cv = picker.cursor_vd?;
  let window = picker
    .placements
    .iter()
    .position(|p| p.logical_rect().contains(cv))?;
  if state.windows[window].mag_off
    || !picker
      .live_textures
      .get(window)
      .is_some_and(Option::is_some)
  {
    return None;
  }
  let placement = &picker.placements[window];
  let mon = placement.logical_rect();
  let scale = placement.physical_per_logical();
  // region: the source square plus the hole pad, in output-local
  // logical coords snapped outward to integers. fractional scale can
  // shift the upload by under a pixel relative to the true grid. the
  // magnifier is a framing aid and the tooltip's readout stays exact
  let half_l =
    f64::from(picker.magnifier_viewport_pixels / 2 + crate::picker::state::MAGNIFIER_REGION_PAD)
      / scale.0.min(scale.1);
  let (cx, cy) = (cv.0 - mon.min_x, cv.1 - mon.min_y);
  let square = Rect {
    min_x: (cx - half_l).floor(),
    min_y: (cy - half_l).floor(),
    max_x: (cx + half_l).ceil(),
    max_y: (cy + half_l).ceil(),
  };
  let region = square.intersect(&Rect::from_xywh(0.0, 0.0, mon.width(), mon.height()))?;
  let wl_output = state
    .output
    .outputs()
    .find(|o| state.output.info(o).and_then(|i| i.name).as_deref() == placement.name.as_deref())?;
  Some(Target {
    window,
    wl_output,
    region,
    scale,
  })
}

/// writes a decoded `w`x`h` region into its placement texture at
/// `phys_origin`
fn upload(
  state: &mut AppState,
  window: usize,
  phys_origin: (u32, u32),
  (w, h): (u32, u32),
  rgba: Vec<u8>,
) {
  let (Some(mag), Some(picker)) = (state.mag.as_mut(), state.picker.as_mut()) else {
    return;
  };
  // unchanged pixels: skip the upload and the redraw it would force,
  // so our own commit doesn't turn a static screen into a
  // paint-capture-paint loop
  if mag
    .prev
    .as_ref()
    .is_some_and(|(i, o, prev)| (*i, *o, prev) == (window, phys_origin, &rgba))
  {
    tracing::trace!("magnifier capture unchanged");
    return;
  }
  let Some(Some(texture)) = picker.live_textures.get(window) else {
    return;
  };
  // clip to the texture (rounding at fractional scale can poke one
  // texel past the edge)
  let tw = texture.width();
  let th = texture.height();
  if phys_origin.0 >= tw || phys_origin.1 >= th {
    return;
  }
  picker.queue.write_texture(
    wgpu::TexelCopyTextureInfo {
      texture,
      mip_level: 0,
      origin: wgpu::Origin3d {
        x: phys_origin.0,
        y: phys_origin.1,
        z: 0,
      },
      aspect: wgpu::TextureAspect::All,
    },
    &rgba,
    wgpu::TexelCopyBufferLayout {
      offset: 0,
      bytes_per_row: Some(w * 4),
      rows_per_image: Some(h),
    },
    wgpu::Extent3d {
      width: w.min(tw - phys_origin.0),
      height: h.min(th - phys_origin.1),
      depth_or_array_layers: 1,
    },
  );
  mark_window_dirty(&mut picker.dirty, window);
  mag.prev = Some((window, phys_origin, rgba));
}

/// the shared shm pool, created on first use with room for `size` bytes
///
/// `None` turns the magnifier off on every output, since no capture could
/// get a buffer
fn pool(state: &mut AppState, size: usize) -> Option<&mut SlotPool> {
  let mag = state.mag.as_mut()?;
  if mag.pool.is_none() {
    match SlotPool::new(size.max(4096), &state.shm) {
      Ok(pool) => mag.pool = Some(pool),
      Err(e) => {
        tracing::warn!("live magnifier off: creating its shm pool: {e}");
        for window in &mut state.windows {
          window.mag_off = true;
        }
        return None;
      }
    }
  }
  state.mag.as_mut()?.pool.as_mut()
}
