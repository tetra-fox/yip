//! captured-frame output type, shared between backends and the picker.
//! lives here so the `Capturer` trait can name its own return type
//! without depending on the picker

use super::OutputInfo;
#[cfg(target_os = "linux")]
use super::dmabuf::DmabufHandle;
use crate::Picture;

/// per-monitor source pixels: CPU-side RGBA (shm) or a GPU-shared handle
/// imported into wgpu zero-copy. GPU variants are OS-specific (Linux
/// dmabuf today)
pub enum OutputSource {
  Shm(Vec<u8>),
  #[cfg(target_os = "linux")]
  Dmabuf(DmabufHandle),
}

/// how a capture's buffer is rotated or mirrored against the image as it
/// shows on screen, with wl_output.transform's meaning: the buffer holds the
/// on-screen image with this transform applied
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BufferTransform {
  #[default]
  Normal,
  /// 90 degrees counter-clockwise
  Rotate90,
  Rotate180,
  Rotate270,
  /// mirrored around the vertical axis
  Flipped,
  /// mirrored, then rotated 90 degrees counter-clockwise
  Flipped90,
  Flipped180,
  Flipped270,
}

/// a [`BufferTransform`] as the steps that take an on-screen pixel to its
/// buffer pixel: swap x and y, then mirror the buffer's x, then its y
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BufferMapping {
  pub swap_axes: bool,
  pub mirror_x: bool,
  pub mirror_y: bool,
}

impl BufferTransform {
  pub const fn mapping(self) -> BufferMapping {
    let (swap_axes, mirror_x, mirror_y) = match self {
      Self::Normal => (false, false, false),
      Self::Rotate90 => (true, false, true),
      Self::Rotate180 => (false, true, true),
      Self::Rotate270 => (true, true, false),
      Self::Flipped => (false, true, false),
      Self::Flipped90 => (true, false, false),
      Self::Flipped180 => (false, false, true),
      Self::Flipped270 => (true, true, true),
    };
    BufferMapping {
      swap_axes,
      mirror_x,
      mirror_y,
    }
  }

  /// the on-screen size of a buffer of `size`
  #[cfg(target_os = "linux")]
  pub(crate) const fn screen_size(self, size: (u32, u32)) -> (u32, u32) {
    if self.mapping().swap_axes {
      (size.1, size.0)
    } else {
      size
    }
  }

  /// the buffer pixel that shows at on-screen pixel `(x, y)`, for a buffer
  /// of `buffer_size`
  #[cfg(target_os = "linux")]
  pub(crate) const fn buffer_pixel(self, x: u32, y: u32, buffer_size: (u32, u32)) -> (u32, u32) {
    let m = self.mapping();
    let (a, b) = if m.swap_axes { (y, x) } else { (x, y) };
    (
      if m.mirror_x { buffer_size.0 - 1 - a } else { a },
      if m.mirror_y { buffer_size.1 - 1 - b } else { b },
    )
  }
}

pub struct OutputCapture {
  /// capture buffer dimensions in physical pixels
  pub physical_size: (u32, u32),
  /// top-left of the monitor in compositor logical coords (from xdg-output)
  pub logical_origin: (i32, i32),
  /// monitor dimensions in compositor logical coords (from xdg-output)
  pub logical_size: (u32, u32),
  pub name: Option<String>,
  pub source: OutputSource,
  /// how the buffer in `source` is rotated or mirrored against the screen.
  /// shm captures undo it CPU-side during decode, so only the dmabuf path
  /// sets it. `physical_size` is already the on-screen size
  pub transform: BufferTransform,
}

impl OutputCapture {
  pub fn from_shm_frame(info: &OutputInfo, frame: Picture) -> Self {
    Self {
      physical_size: (frame.width, frame.height),
      logical_origin: (info.logical_x, info.logical_y),
      logical_size: (info.logical_width as u32, info.logical_height as u32),
      name: info.name.clone(),
      source: OutputSource::Shm(frame.rgba),
      transform: BufferTransform::Normal,
    }
  }

  /// linux-only because dmabufs are
  #[cfg(target_os = "linux")]
  pub(crate) fn from_dmabuf(
    info: &OutputInfo,
    handle: DmabufHandle,
    transform: BufferTransform,
  ) -> Self {
    Self {
      physical_size: transform.screen_size((handle.width, handle.height)),
      logical_origin: (info.logical_x, info.logical_y),
      logical_size: (info.logical_width as u32, info.logical_height as u32),
      name: info.name.clone(),
      source: OutputSource::Dmabuf(handle),
      transform,
    }
  }

  /// toplevel frames carry no compositor logical geometry; place them
  /// at the origin with logical == physical so a stitch over
  /// (0,0)..(w,h) reads the buffer back pixel for pixel
  pub(crate) fn from_toplevel_frame(frame: Picture) -> Self {
    Self {
      physical_size: (frame.width, frame.height),
      logical_origin: (0, 0),
      logical_size: (frame.width, frame.height),
      name: None,
      source: OutputSource::Shm(frame.rgba),
      transform: BufferTransform::Normal,
    }
  }

  /// like [`Self::from_toplevel_frame`] for the dmabuf path. `transform`
  /// comes from the frame's flags/transform and is undone by the gpu
  /// blit at upload
  #[cfg(target_os = "linux")]
  pub(crate) const fn from_toplevel_dmabuf(
    handle: DmabufHandle,
    transform: BufferTransform,
  ) -> Self {
    let size = transform.screen_size((handle.width, handle.height));
    Self {
      physical_size: size,
      logical_origin: (0, 0),
      logical_size: size,
      name: None,
      source: OutputSource::Dmabuf(handle),
      transform,
    }
  }

  /// take the CPU-side rgba out of an shm capture as a [`Picture`]. only
  /// valid on the shm path: the single-output fast path requests
  /// [`super::OutputDelivery::Cpu`], so its captures are always `Shm`.
  /// the dmabuf variant has no CPU pixels to hand back (they live on the
  /// gpu until a stitch reads them), so it's a bug to call this there
  pub fn into_shm_picture(self) -> Picture {
    match self.source {
      OutputSource::Shm(rgba) => Picture {
        rgba,
        width: self.physical_size.0,
        height: self.physical_size.1,
      },
      #[cfg(target_os = "linux")]
      OutputSource::Dmabuf(_) => {
        unreachable!("into_shm_picture called on a dmabuf capture")
      }
    }
  }

  /// (x, y, width, height) in compositor logical coords
  pub const fn logical_rect(&self) -> (f64, f64, f64, f64) {
    (
      self.logical_origin.0 as f64,
      self.logical_origin.1 as f64,
      self.logical_size.0 as f64,
      self.logical_size.1 as f64,
    )
  }

  /// per-axis physical/logical ratio. x and y match under uniform
  /// scaling; both are computed to stay correct if they ever diverge
  pub fn physical_per_logical(&self) -> (f64, f64) {
    (
      self.physical_size.0 as f64 / self.logical_size.0 as f64,
      self.physical_size.1 as f64 / self.logical_size.1 as f64,
    )
  }

  pub fn logical_intersects(&self, min_x: f64, min_y: f64, max_x: f64, max_y: f64) -> bool {
    let (cx, cy, cw, ch) = self.logical_rect();
    cx < max_x && cx + cw > min_x && cy < max_y && cy + ch > min_y
  }

  /// max physical/logical scale across placements: the conversion factor
  /// between the physical max-scale space (`-R`, the PNG's units) and the
  /// logical space (`-r`, slurp's units). 1.0 for an empty slice
  pub fn global_scale(placements: &[Self]) -> f64 {
    placements
      .iter()
      .map(|p| p.physical_per_logical().0)
      .reduce(f64::max)
      .unwrap_or(1.0)
  }

  /// like [`Self::global_scale`] but derived from `OutputInfo`
  /// (wl_output.Mode dimensions), so callers can compute the scale
  /// before capture. `None` if any output is missing mode info, 1.0 for
  /// an empty slice
  pub fn info_global_scale(infos: &[OutputInfo]) -> Option<f64> {
    let mut max: Option<f64> = None;
    for i in infos {
      if i.physical_width == 0
        || i.physical_height == 0
        || i.logical_width <= 0
        || i.logical_height <= 0
      {
        return None;
      }
      let s = i.physical_width as f64 / i.logical_width as f64;
      max = Some(max.map_or(s, |m| m.max(s)));
    }
    Some(max.unwrap_or(1.0))
  }

  /// bounding box `(min_x, min_y, max_x, max_y)` over a slice of placements
  /// in compositor logical coords. `None` only if the slice is empty
  pub fn bounding_rect(placements: &[Self]) -> Option<(f64, f64, f64, f64)> {
    let mut iter = placements.iter();
    let first = iter.next()?;
    let (x, y, w, h) = first.logical_rect();
    let (mut min_x, mut min_y, mut max_x, mut max_y) = (x, y, x + w, y + h);
    for p in iter {
      let (x, y, w, h) = p.logical_rect();
      min_x = min_x.min(x);
      min_y = min_y.min(y);
      max_x = max_x.max(x + w);
      max_y = max_y.max(y + h);
    }
    Some((min_x, min_y, max_x, max_y))
  }

  /// test placement constructor, for this module's tests and the picker's,
  /// which need an OutputCapture without a real backend
  #[cfg(any(test, feature = "test-util"))]
  pub fn for_test(origin_x: i32, origin_y: i32, w: u32, h: u32, scale: f64) -> Self {
    Self {
      physical_size: ((w as f64 * scale) as u32, (h as f64 * scale) as u32),
      logical_origin: (origin_x, origin_y),
      logical_size: (w, h),
      name: None,
      source: OutputSource::Shm(Vec::new()),
      transform: BufferTransform::Normal,
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn bounding_rect_single_returns_that_rect() {
    // pins that the fold seeds from the first element's rect, not
    // (0, 0); seeding from origin would include it on offset displays
    let p = vec![OutputCapture::for_test(100, 200, 1920, 1080, 1.0)];
    assert_eq!(
      OutputCapture::bounding_rect(&p),
      Some((100.0, 200.0, 2020.0, 1280.0)),
    );
  }

  #[test]
  fn bounding_rect_side_by_side_monitors() {
    let p = vec![
      OutputCapture::for_test(0, 0, 1920, 1080, 1.0),
      OutputCapture::for_test(1920, 0, 1920, 1080, 1.0),
    ];
    assert_eq!(
      OutputCapture::bounding_rect(&p),
      Some((0.0, 0.0, 3840.0, 1080.0)),
    );
  }

  #[test]
  fn bounding_rect_overlapping_returns_union() {
    let p = vec![
      OutputCapture::for_test(0, 0, 1000, 1000, 1.0),
      OutputCapture::for_test(500, 500, 1000, 1000, 1.0),
    ];
    assert_eq!(
      OutputCapture::bounding_rect(&p),
      Some((0.0, 0.0, 1500.0, 1500.0)),
    );
  }

  #[test]
  fn global_scale_returns_max_x_axis_ratio() {
    let p = vec![
      OutputCapture::for_test(0, 0, 1920, 1080, 1.0),
      OutputCapture::for_test(1920, 0, 1920, 1080, 2.0),
    ];
    assert_eq!(OutputCapture::global_scale(&p), 2.0);
  }

  #[test]
  fn global_scale_below_one_is_kept() {
    let p = vec![
      OutputCapture::for_test(0, 0, 3840, 2160, 0.5),
      OutputCapture::for_test(3840, 0, 3840, 2160, 0.5),
    ];
    assert_eq!(OutputCapture::global_scale(&p), 0.5);
  }

  #[test]
  fn info_global_scale_below_one_is_kept() {
    let info = OutputInfo {
      id: 0,
      name: None,
      logical_x: 0,
      logical_y: 0,
      logical_width: 3840,
      logical_height: 2160,
      physical_width: 1920,
      physical_height: 1080,
    };
    assert_eq!(OutputCapture::info_global_scale(&[info]), Some(0.5));
  }

  #[cfg(target_os = "linux")]
  #[test]
  fn buffer_pixel_matches_wlroots() {
    // wlroots maps output-local coords to buffer coords with
    // wlr_box_transform(invert(transform)). this is that table for a 1x1 box
    let (w, h) = (4, 3);
    let wlroots = |t: BufferTransform, x: u32, y: u32| match t {
      BufferTransform::Normal => (x, y),
      BufferTransform::Rotate90 => (y, w - 1 - x),
      BufferTransform::Rotate180 => (w - 1 - x, h - 1 - y),
      BufferTransform::Rotate270 => (h - 1 - y, x),
      BufferTransform::Flipped => (w - 1 - x, y),
      BufferTransform::Flipped90 => (y, x),
      BufferTransform::Flipped180 => (x, h - 1 - y),
      BufferTransform::Flipped270 => (h - 1 - y, w - 1 - x),
    };
    for t in [
      BufferTransform::Normal,
      BufferTransform::Rotate90,
      BufferTransform::Rotate180,
      BufferTransform::Rotate270,
      BufferTransform::Flipped,
      BufferTransform::Flipped90,
      BufferTransform::Flipped180,
      BufferTransform::Flipped270,
    ] {
      let swapped = t.mapping().swap_axes;
      let buffer_size = if swapped { (h, w) } else { (w, h) };
      assert_eq!(t.screen_size(buffer_size), (w, h));
      for y in 0..h {
        for x in 0..w {
          assert_eq!(
            t.buffer_pixel(x, y, buffer_size),
            wlroots(t, x, y),
            "{t:?} ({x}, {y})"
          );
        }
      }
    }
  }

  #[test]
  fn logical_intersects_touching_edge_false() {
    // share a single edge at x=1000; zero-area intersection -> false.
    // off-by-one here would include the neighbouring monitor in
    // single-output fast-path detection
    let p = OutputCapture::for_test(0, 0, 1000, 1000, 1.0);
    assert!(!p.logical_intersects(1000.0, 0.0, 2000.0, 1000.0));
  }
}
