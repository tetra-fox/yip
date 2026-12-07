//! picker state shared by input handling, rendering and the backends

use std::time::{Duration, Instant};

use yip_capture::{OutputCapture, Rect};

use super::geom::{Modifiers, selection_corners};
use super::render::WindowState;

/// slide time of the snap-mode rect to the next hovered target
///
/// applies in window and display mode. ease-out-cubic
const TWEEN_DURATION: Duration = Duration::from_millis(150);

/// how long the whole overlay takes to fade in at open, on Windows only
///
/// compositors elsewhere animate the window themselves. ease-out-cubic
const FADE_DURATION: Duration = Duration::from_millis(250);

/// running tween between two snap-mode rects
///
/// live only in a snap mode (window or display) while the rect is
/// mid-flight. cleared once it settles
pub(super) struct Tween {
  start: Rect,
  end: Rect,
  started: Instant,
}

impl Tween {
  fn at(&self, now: Instant) -> Rect {
    let elapsed = now.duration_since(self.started);
    if elapsed >= TWEEN_DURATION {
      return self.end;
    }
    let t = elapsed.as_secs_f64() / TWEEN_DURATION.as_secs_f64();
    // ease-out-cubic
    let e = 1.0 - (1.0 - t).powi(3);
    let lerp = |a: f64, b: f64| a + (b - a) * e;
    Rect {
      min_x: lerp(self.start.min_x, self.end.min_x),
      min_y: lerp(self.start.min_y, self.end.min_y),
      max_x: lerp(self.start.max_x, self.end.max_x),
      max_y: lerp(self.start.max_y, self.end.max_y),
    }
  }

  fn done(&self, now: Instant) -> bool {
    now.duration_since(self.started) >= TWEEN_DURATION
  }
}

/// backend hook that moves the OS pointer along with arrow-key nudges
///
/// wayland implements it with wlr-virtual-pointer-v1 `motion` or KWin's
/// fake input `pointer_motion` (both wl_fixed deltas), Windows with
/// `SetCursorPos`. `PickerState::cursor_warp` stays
/// `None` without one: cursor_vd still updates and the rect and magnifier
/// respond, but the OS crosshair doesn't follow arrow keys
pub(crate) trait OsCursorWarp {
  /// moves the OS pointer by `(dx, dy)` in VD pixels
  ///
  /// VD pixels are compositor logical pixels on wayland, which passes
  /// fractions through as wl_fixed, and desktop pixels on Windows, which
  /// rounds each delta to whole pixels
  fn warp_relative(&self, dx: f64, dy: f64);
}

pub(crate) struct PickerState {
  pub(crate) device: wgpu::Device,
  pub(crate) queue: wgpu::Queue,
  pub(super) pipeline: wgpu::RenderPipeline,
  pub(crate) windows: Vec<WindowState>,
  /// output placements in VD pixels
  ///
  /// coords throughout are VD pixels: compositor logical pixels on wayland,
  /// desktop pixels on Windows
  pub(crate) placements: Vec<OutputCapture>,
  /// coordinate space of the tooltip's cursor and size readout
  ///
  /// logical, or physical at the max scale
  pub(super) tooltip_space: yip_capture::CoordinateSpace,
  /// bind group layout of each window's tooltip texture
  pub(super) tooltip_layout: wgpu::BindGroupLayout,
  /// one cached view per placement, parallel to `placements`
  ///
  /// cached so the stitch loop doesn't recreate views per tile per monitor
  pub(super) screenshot_views: Vec<wgpu::TextureView>,
  /// live-magnifier write targets, parallel to `placements`
  ///
  /// the recording picker's otherwise-empty textures, written per
  /// screencopy region capture. `None` per slot on the frozen picker (its
  /// textures are the capture itself)
  #[cfg_attr(
    not(target_os = "linux"),
    expect(dead_code, reason = "only the wayland backend has a live magnifier")
  )]
  pub(crate) live_textures: Vec<Option<wgpu::Texture>>,
  /// whether the backend can source live magnifier pixels
  ///
  /// set by the backend when wlr-screencopy is bound. gates the magnifier
  /// in the live picker
  pub(crate) live_mag: bool,
  /// stitch pipeline, sampler and bind group layout
  ///
  /// `bind_group_layout` is shared with the picker pipeline. the
  /// nearest-neighbor sampler avoids softening at seams
  pub(super) stitch_pipeline: wgpu::RenderPipeline,
  pub(super) stitch_sampler: wgpu::Sampler,
  pub(super) bind_group_layout: wgpu::BindGroupLayout,
  /// staging buffer pool, moved into the `Stitch` on teardown
  ///
  /// shared, so repeat picker invocations don't re-mmap the staging
  /// buffer
  pub(super) staging_pool: std::sync::Arc<crate::gpu::StagingBufferPool>,
  pub(super) drag_start: Option<(f64, f64)>,
  /// cursor in VD coords. `None` until the first `PointerMoved`
  pub(super) cursor_vd: Option<(f64, f64)>,
  pub(super) modifiers: Modifiers,
  /// topmost-first. empty -> window-mode falls back to per-monitor
  pub(super) toplevels: Vec<crate::picker::toplevels::WindowRect>,
  pub(super) mode: PickerMode,
  /// whether the base scene is a frozen capture rather than the live desktop
  ///
  /// true: a frozen capture (screenshots). false: the live desktop shows
  /// through (recording), and implies the recording drag rules
  /// (single-monitor clamp, even snapping), and the magnifier only with
  /// `live_mag`
  pub(super) freeze: bool,
  /// see [`DragClamp`]. `None` outside recording or before a press
  pub(super) drag_clamp: Option<DragClamp>,
  /// one-shot flag for the "no windows to snap to" hint
  pub(super) window_mode_hint_shown: bool,
  /// backend-supplied OS pointer warp, set after `create_picker_state`
  ///
  /// `None` when the platform can't warp (cursor_vd still updates)
  pub(crate) cursor_warp: Option<Box<dyn OsCursorWarp>>,
  /// magnifier source-rect side length in source pixels
  ///
  /// adjusted by scroll wheel and clamped at the input handler
  pub(super) magnifier_viewport_pixels: u32,
  /// whether the tooltip and magnifier show, toggled with tab
  ///
  /// some selections want the pixels underneath unobstructed
  pub(super) hud_visible: bool,
  /// rect last shown in a snap mode, where the next tween starts
  ///
  /// snap mode is window or display. the tween runs when the cursor moves
  /// to a new target. `None` in drag mode or before the first snap-mode
  /// frame
  pub(super) last_window_rect: Option<Rect>,
  /// active rect-slide animation, set only while a tween is in progress
  pub(super) tween: Option<Tween>,
  /// start of the open fade-in
  ///
  /// set by the windows backend once the overlay is shown. `None` on
  /// platforms whose compositor animates the window
  pub(super) fade_start: Option<Instant>,
  /// windows pending redraw
  ///
  /// pushed when a window's uniforms change or its surface needs a repaint,
  /// drained by the backend's render step
  pub(crate) dirty: Vec<usize>,
}

impl PickerState {
  /// returns whether the rect tween is mid-flight
  const fn tween_active(&self) -> bool {
    self.tween.is_some()
  }

  /// returns the open fade-in factor, 0..1
  ///
  /// 1.0 (fully in) once the fade elapses or when no fade is running
  pub(crate) fn fade_value(&self) -> f32 {
    let Some(start) = self.fade_start else {
      return 1.0;
    };
    let elapsed = start.elapsed();
    if elapsed >= FADE_DURATION {
      return 1.0;
    }
    let t = elapsed.as_secs_f32() / FADE_DURATION.as_secs_f32();
    // ease-out-cubic, matching the rect tween's feel
    1.0 - (1.0 - t).powi(3)
  }

  /// returns whether the open fade-in is still ramping
  fn fade_active(&self) -> bool {
    self
      .fade_start
      .is_some_and(|start| start.elapsed() < FADE_DURATION)
  }

  /// returns whether an animation (rect tween or open fade) needs another frame
  pub(crate) fn animating(&self) -> bool {
    self.tween_active() || self.fade_active()
  }
}

/// recording-mode drag constraint, captured at mouse-down
///
/// the monitor the drag started on, inset for the recording border, and its
/// physical-per-logical ratios. the drag clamps to this rect and snaps to
/// even physical dimensions
#[derive(Copy, Clone)]
pub(crate) struct DragClamp {
  /// in logical coords
  pub(super) bounds: Rect,
  pub(super) rx: f64,
  pub(super) ry: f64,
}

/// picker sub-mode
///
/// Drag <-> Window toggle with Space. Display is its own entry point (no
/// toggle), launched with -D
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) enum PickerMode {
  /// click-and-drag a rectangle
  Drag,
  /// window snap: the rect tracks the toplevel under the cursor
  ///
  /// falls back to the monitor under the cursor when no toplevel is there
  Window,
  /// display snap: the rect tracks the monitor under the cursor
  ///
  /// skips the toplevel layer
  Display,
}

impl PickerState {
  /// returns the active selection rect after modifiers
  ///
  /// applies the modifier-key constraints (1:1 / from-center). `None` when
  /// nothing should be highlighted (idle Drag mode, or no cursor position
  /// yet)
  pub(super) fn current_rect(&self) -> Option<Rect> {
    match self.mode {
      PickerMode::Drag => {
        let start = self.drag_start?;
        let cursor = self.cursor_vd?;
        let (a, b) = selection_corners(start, cursor, self.modifiers, self.drag_bounds());
        let rect = Rect::from_corners(a, b);
        Some(match self.drag_clamp {
          Some(c) => snap_even_physical(rect, c),
          None => rect,
        })
      }
      PickerMode::Window => self.window_mode_rect_at(self.cursor_vd?),
      PickerMode::Display => self.display_rect_at(self.cursor_vd?),
    }
  }

  /// returns the bounds the drag rect and its anchor stay inside
  ///
  /// the press monitor's clamp when recording, else the desktop. a frozen
  /// rect past the desktop would pad the PNG with pixels the overlay never
  /// showed
  pub(super) fn drag_bounds(&self) -> Rect {
    self
      .drag_clamp
      .map_or_else(|| self.desktop_bounds(), |c| c.bounds)
  }

  /// returns the bounding box around every monitor
  pub(super) fn desktop_bounds(&self) -> Rect {
    OutputCapture::bounding_rect(&self.placements).expect("picker has at least one placement")
  }

  /// returns the monitor rect under the cursor, Display mode's snap target
  ///
  /// in logical coords. skips the toplevel layer, unlike
  /// `window_mode_rect_at`
  pub(super) fn display_rect_at(&self, cursor: (f64, f64)) -> Option<Rect> {
    self.placement_at(cursor).map(OutputCapture::logical_rect)
  }

  /// returns the monitor under `cursor`
  ///
  /// half-open on the right and bottom, so a point on a shared seam belongs
  /// to exactly one monitor
  pub(super) fn placement_at(&self, cursor: (f64, f64)) -> Option<&OutputCapture> {
    self
      .placements
      .iter()
      .find(|p| p.logical_rect().contains(cursor))
  }

  /// returns the rect window mode highlights at `cursor`
  ///
  /// the topmost toplevel containing the cursor, falling back to the monitor
  /// under the cursor. `None` when the cursor is in no monitor, as after a
  /// nudge into a gap of a non-rectangular layout
  pub(super) fn window_mode_rect_at(&self, cursor: (f64, f64)) -> Option<Rect> {
    if let Some(w) = self.toplevel_at(cursor) {
      return Some(w.rect);
    }
    self.display_rect_at(cursor)
  }

  /// returns the topmost toplevel containing the cursor
  ///
  /// window mode highlights and captures it
  pub(super) fn toplevel_at(
    &self,
    cursor: (f64, f64),
  ) -> Option<&crate::picker::toplevels::WindowRect> {
    self.toplevels.iter().find(|w| w.rect.contains(cursor))
  }

  /// returns the selection rect as shown, through the snap-mode tween
  ///
  /// in window and display mode it returns the eased rect, starting or
  /// rebasing a tween as the target moves. in drag mode it passes
  /// `current_rect` through and clears any leftover tween
  pub(super) fn animated_rect(&mut self) -> Option<Rect> {
    let target = self.current_rect();
    if self.mode == PickerMode::Drag {
      // clear any in-flight tween and reset last-shown, so re-entering a
      // snap mode starts fresh on the first hovered rect
      self.tween = None;
      self.last_window_rect = None;
      return target;
    }
    let Some(target) = target else {
      self.tween = None;
      self.last_window_rect = None;
      return None;
    };
    let now = Instant::now();
    let display = match self.tween.take() {
      Some(t) if t.end == target => {
        if t.done(now) {
          target
        } else {
          let here = t.at(now);
          self.tween = Some(t);
          here
        }
      }
      Some(t) => {
        // target moved mid-flight. rebase from the currently-visible
        // position so the rect doesn't jump
        let from = t.at(now);
        self.tween = Some(Tween {
          start: from,
          end: target,
          started: now,
        });
        from
      }
      None => match self.last_window_rect {
        Some(last) if last != target => {
          self.tween = Some(Tween {
            start: last,
            end: target,
            started: now,
          });
          last
        }
        _ => target,
      },
    };
    self.last_window_rect = Some(display);
    Some(display)
  }

  /// drops the picker UI state and keeps only what the stitch needs
  ///
  /// the dropped state is surfaces, pipelines and per-window bindings.
  /// gpu_stitch needs none of it, so the caller can dismiss the overlay
  /// before the slow stitch
  pub(crate) fn into_stitch_assets(self) -> crate::stitch::Stitch {
    crate::stitch::Stitch {
      device: self.device,
      queue: self.queue,
      placements: self.placements,
      screenshot_views: self.screenshot_views,
      stitch_pipeline: self.stitch_pipeline,
      stitch_sampler: self.stitch_sampler,
      bind_group_layout: self.bind_group_layout,
      staging_pool: self.staging_pool,
    }
  }
}

/// shrinks the selection to even physical dimensions
///
/// H.265 4:2:0 encodes even sizes only, and the picker shows what will
/// encode. shrinks toward the min corner so the rect never leaves the monitor
fn snap_even_physical(r: Rect, c: DragClamp) -> Rect {
  let w_even = (r.width() * c.rx).floor() as u64 & !1;
  let h_even = (r.height() * c.ry).floor() as u64 & !1;
  Rect {
    max_x: r.min_x + w_even as f64 / c.rx,
    max_y: r.min_y + h_even as f64 / c.ry,
    ..r
  }
}

/// default magnifier source-rect side in source pixels
///
/// odd so the center is a real pixel under the cursor
pub(super) const DEFAULT_MAGNIFIER_VIEWPORT: u32 = 9;
/// min and max magnifier viewport sizes for scroll-wheel zoom
///
/// they clamp scroll-wheel adjustments. both odd so center-pixel
/// highlighting stays well-defined across the range
pub(super) const MIN_MAGNIFIER_VIEWPORT: u32 = 3;
pub(super) const MAX_MAGNIFIER_VIEWPORT: u32 = 41;
/// physical pixels the live magnifier's capture extends past its square
///
/// the extra region absorbs pointer motion between the request and the
/// copy. chrome placement also clears this much so the tooltip and the
/// magnifier box can't be captured into their own zoom
pub(crate) const MAGNIFIER_REGION_PAD: u32 = 8;
