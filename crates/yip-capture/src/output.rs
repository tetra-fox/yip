//! output metadata and captures: pixels and their place on the desktop

#[cfg(target_os = "linux")]
use super::dmabuf::DmabufHandle;
use crate::{Picture, Rect};

/// a capture's pixels: CPU-side RGBA or a linux dmabuf for zero-copy import
pub enum OutputSource {
  Shm(Vec<u8>),
  #[cfg(target_os = "linux")]
  Dmabuf(DmabufHandle),
}

/// how a capture's buffer is rotated or mirrored against the screen
///
/// same meaning as wl_output.transform: the buffer holds the on-screen image
/// with this transform applied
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

/// a [`BufferTransform`] as steps from an on-screen pixel to its buffer pixel
///
/// in order: swap x and y, then mirror the buffer's x, then its y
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

  /// returns the on-screen size of a buffer of `size`
  #[cfg(target_os = "linux")]
  pub const fn screen_size(self, size: (u32, u32)) -> (u32, u32) {
    if self.mapping().swap_axes {
      (size.1, size.0)
    } else {
      size
    }
  }

  /// returns the buffer pixel that shows at on-screen pixel `(x, y)`
  ///
  /// `buffer_size` is the buffer's own size, before the transform
  #[cfg(target_os = "linux")]
  pub const fn buffer_pixel(self, x: u32, y: u32, buffer_size: (u32, u32)) -> (u32, u32) {
    let m = self.mapping();
    let (a, b) = if m.swap_axes { (y, x) } else { (x, y) };
    (
      if m.mirror_x { buffer_size.0 - 1 - a } else { a },
      if m.mirror_y { buffer_size.1 - 1 - b } else { b },
    )
  }
}

/// one captured output or window: its pixels and desktop placement
pub struct OutputCapture {
  /// on-screen size in physical pixels
  ///
  /// a rotated dmabuf's buffer has the axes swapped
  pub physical_size: (u32, u32),
  /// top-left in compositor logical pixels, (0, 0) for a window
  ///
  /// an output's comes from its [`OutputInfo`]
  pub logical_origin: (i32, i32),
  /// size in compositor logical pixels, equal to `physical_size` for a window
  ///
  /// an output's comes from its [`OutputInfo`]
  pub logical_size: (u32, u32),
  pub name: Option<String>,
  pub source: OutputSource,
  /// how the buffer in `source` is rotated or mirrored against the screen
  ///
  /// shm captures undo it CPU-side during decode, so only the dmabuf path
  /// sets it. `physical_size` is already the on-screen size
  pub transform: BufferTransform,
}

impl OutputCapture {
  pub(crate) fn from_shm_frame(info: &OutputInfo, frame: Picture) -> Self {
    Self {
      physical_size: (frame.width, frame.height),
      logical_origin: (info.logical_x, info.logical_y),
      logical_size: (info.logical_width as u32, info.logical_height as u32),
      name: info.name.clone(),
      source: OutputSource::Shm(frame.rgba),
      transform: BufferTransform::Normal,
    }
  }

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

  /// places a toplevel frame at the origin, logical == physical
  ///
  /// toplevel frames carry no compositor logical geometry. placing them this
  /// way makes a stitch over (0,0)..(w,h) read the buffer back pixel for pixel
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

  /// like [`Self::from_toplevel_frame`], for the dmabuf path
  ///
  /// `transform` comes from the frame's transform event, or its y-invert
  /// flag on Hyprland, and the gpu blit undoes it at upload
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

  /// takes the CPU-side rgba out of an shm capture as a [`Picture`]
  ///
  /// panics on a dmabuf capture, whose pixels stay on the gpu until a stitch
  /// reads them. [`crate::OutputDelivery::Cpu`] always yields shm captures
  pub fn into_shm_picture(self) -> Picture {
    match self.source {
      OutputSource::Shm(rgba) => Picture {
        rgba,
        width: self.physical_size.0,
        height: self.physical_size.1,
      },
      #[cfg(target_os = "linux")]
      OutputSource::Dmabuf(_) => {
        unreachable!("into_shm_picture takes shm captures only")
      }
    }
  }

  /// returns the rect it covers, in compositor logical pixels
  pub const fn logical_rect(&self) -> Rect {
    Rect::from_xywh(
      self.logical_origin.0 as f64,
      self.logical_origin.1 as f64,
      self.logical_size.0 as f64,
      self.logical_size.1 as f64,
    )
  }

  /// returns the per-axis physical/logical ratio
  ///
  /// x and y match under uniform scaling. both are computed to stay correct
  /// if they ever diverge
  pub fn physical_per_logical(&self) -> (f64, f64) {
    (
      self.physical_size.0 as f64 / self.logical_size.0 as f64,
      self.physical_size.1 as f64 / self.logical_size.1 as f64,
    )
  }

  /// returns the largest horizontal physical/logical ratio across placements
  ///
  /// converts between the physical max-scale space (`-R`, the PNG's pixels)
  /// and the logical space (`-r`, slurp's units). 1.0 for an empty slice
  pub fn global_scale(placements: &[Self]) -> f64 {
    placements
      .iter()
      .map(|p| p.physical_per_logical().0)
      .reduce(f64::max)
      .unwrap_or(1.0)
  }

  /// returns the bounding box of `placements` in compositor logical pixels
  ///
  /// `None` only if the slice is empty
  pub fn bounding_rect(placements: &[Self]) -> Option<Rect> {
    placements
      .iter()
      .map(Self::logical_rect)
      .reduce(|a, b| a.union(&b))
  }

  /// builds a placement for tests, with no real backend
  ///
  /// for this module's tests and the picker's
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

/// backend-neutral output metadata
///
/// placement is in compositor logical pixels, the current mode's on-screen
/// size in physical pixels
#[derive(Clone, Debug)]
pub struct OutputInfo {
  /// opaque id, stable for the session
  ///
  /// the `wl_registry` global name on wayland, the `HMONITOR` on windows.
  /// not comparable across backends or sessions
  pub id: u64,
  pub name: Option<String>,
  pub logical_x: i32,
  pub logical_y: i32,
  pub logical_width: i32,
  pub logical_height: i32,
  /// on-screen width of the current mode in physical pixels
  ///
  /// a 90 or 270 degree transform swaps the mode's sides. zero when the
  /// backend reports no current mode. the scale is then unknown, so
  /// scale-dependent optimizations don't apply
  pub physical_width: u32,
  /// on-screen height of the current mode in physical pixels
  ///
  /// a 90 or 270 degree transform swaps the mode's sides. zero when the
  /// backend reports no current mode
  pub physical_height: u32,
}

impl OutputInfo {
  /// returns the horizontal physical/logical ratio
  ///
  /// `None` without a current mode or a positive logical size
  pub(crate) fn scale(&self) -> Option<f64> {
    if self.physical_width == 0
      || self.physical_height == 0
      || self.logical_width <= 0
      || self.logical_height <= 0
    {
      return None;
    }
    Some(f64::from(self.physical_width) / f64::from(self.logical_width))
  }

  /// like [`OutputCapture::global_scale`], from the outputs' modes
  ///
  /// works before capture. `None` if any output lacks a current mode or a
  /// positive logical size. 1.0 for an empty slice
  pub fn global_scale(infos: &[Self]) -> Option<f64> {
    let mut max: Option<f64> = None;
    for i in infos {
      let s = i.scale()?;
      max = Some(max.map_or(s, |m| m.max(s)));
    }
    Some(max.unwrap_or(1.0))
  }

  /// returns the rect it covers, in compositor logical pixels
  pub const fn logical_rect(&self) -> Rect {
    Rect::from_xywh(
      self.logical_x as f64,
      self.logical_y as f64,
      self.logical_width as f64,
      self.logical_height as f64,
    )
  }

  /// returns the rect it covers in the physical max-scale space
  ///
  /// `scale` is the desktop's global physical/logical ratio. the physical
  /// max-scale space is the unit of `-R` and of the saved PNG's pixels
  pub const fn physical_bounds(&self, scale: f64) -> Rect {
    let r = self.logical_rect();
    Rect::from_xywh(
      r.min_x * scale,
      r.min_y * scale,
      r.width() * scale,
      r.height() * scale,
    )
  }

  /// returns whether the global logical point `(x, y)` lies on this output
  ///
  /// the right and bottom edges are exclusive, so a point on a seam belongs
  /// to the output that starts there
  pub const fn contains_logical(&self, x: f64, y: f64) -> bool {
    self.logical_rect().contains((x, y))
  }
}

/// writes `outputs` to `writer` as a table, one row per output
///
/// columns: index, name, logical position, logical size, scale
/// (physical/logical, `?` without a mode)
///
/// `aligned` pads each column to its widest cell for a terminal. otherwise
/// cells are tab-separated for pipes
pub fn write_display_list<W: std::io::Write>(
  writer: &mut W,
  outputs: &[OutputInfo],
  aligned: bool,
) -> std::io::Result<()> {
  let headers = ["index", "name", "position", "logical", "scale"];
  let rows: Vec<[String; 5]> = outputs
    .iter()
    .enumerate()
    .map(|(i, o)| {
      [
        i.to_string(),
        o.name.as_deref().unwrap_or("?").to_string(),
        format!("{},{}", o.logical_x, o.logical_y),
        format!("{}x{}", o.logical_width, o.logical_height),
        o.scale()
          .map_or_else(|| "?".to_string(), |s| format!("{s:.3}")),
      ]
    })
    .collect();
  if aligned {
    let mut widths = headers.map(str::len);
    for row in &rows {
      for (w, cell) in widths.iter_mut().zip(row) {
        *w = (*w).max(cell.len());
      }
    }
    write_row(writer, &headers, &widths)?;
    for row in &rows {
      let cells: [&str; 5] = std::array::from_fn(|i| row[i].as_str());
      write_row(writer, &cells, &widths)?;
    }
  } else {
    writeln!(writer, "{}", headers.join("\t"))?;
    for row in &rows {
      writeln!(writer, "{}", row.join("\t"))?;
    }
  }
  Ok(())
}

fn write_row<W: std::io::Write>(
  writer: &mut W,
  cells: &[&str; 5],
  widths: &[usize; 5],
) -> std::io::Result<()> {
  // the last cell stays unpadded so lines carry no trailing whitespace
  for (cell, width) in cells[..4].iter().zip(&widths[..4]) {
    write!(writer, "{cell:<width$}  ")?;
  }
  writeln!(writer, "{}", cells[4])
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn bounding_rect_single_returns_that_rect() {
    // pins that the bounds start from the first rect. starting from (0, 0)
    // would pull the origin into offset displays
    let p = vec![OutputCapture::for_test(100, 200, 1920, 1080, 1.0)];
    assert_eq!(
      OutputCapture::bounding_rect(&p),
      Some(Rect::from_corners((100.0, 200.0), (2020.0, 1280.0))),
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
      Some(Rect::from_corners((0.0, 0.0), (3840.0, 1080.0))),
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
      Some(Rect::from_corners((0.0, 0.0), (1500.0, 1500.0))),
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
  fn output_info_global_scale_below_one_is_kept() {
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
    assert_eq!(OutputInfo::global_scale(&[info]), Some(0.5));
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

  fn out(name: &str, lx: i32, ly: i32, lw: i32, lh: i32, pw: u32, ph: u32) -> OutputInfo {
    OutputInfo {
      id: 0,
      name: Some(name.into()),
      logical_x: lx,
      logical_y: ly,
      logical_width: lw,
      logical_height: lh,
      physical_width: pw,
      physical_height: ph,
    }
  }

  #[test]
  fn seam_point_belongs_to_one_output() {
    let left = out("DP-1", 0, 0, 2304, 1296, 3840, 2160);
    let right = out("HDMI-A-3", 2304, 0, 2304, 1296, 3840, 2160);
    assert!(!left.contains_logical(2304.0, 10.0));
    assert!(right.contains_logical(2304.0, 10.0));
  }

  #[test]
  fn aligned_pads_to_widest_cell_per_column() {
    let outputs = vec![
      out("DP-1", 0, 0, 2304, 1296, 3840, 2160),
      out("HDMI-A-3", 2304, 0, 2304, 1296, 3840, 2160),
    ];
    let mut buf = Vec::new();
    write_display_list(&mut buf, &outputs, true).unwrap();
    let s = String::from_utf8(buf).unwrap();
    // name column widens to "HDMI-A-3" (8 chars). position to "2304,0" (6)
    assert_eq!(
      s,
      "index  name      position  logical    scale\n\
             0      DP-1      0,0       2304x1296  1.667\n\
             1      HDMI-A-3  2304,0    2304x1296  1.667\n"
    );
  }

  #[test]
  fn display_list_scale_unknown_without_mode() {
    let outputs = vec![out("DP-1", 0, 0, 2560, 1440, 0, 0)];
    let mut buf = Vec::new();
    write_display_list(&mut buf, &outputs, false).unwrap();
    let s = String::from_utf8(buf).unwrap();
    assert_eq!(s.lines().nth(1), Some("0\tDP-1\t0,0\t2560x1440\t?"));
  }

  #[test]
  fn unaligned_emits_tabs_for_pipes() {
    let outputs = vec![out("DP-1", 0, 0, 2304, 1296, 3840, 2160)];
    let mut buf = Vec::new();
    write_display_list(&mut buf, &outputs, false).unwrap();
    let s = String::from_utf8(buf).unwrap();
    assert_eq!(
      s,
      "index\tname\tposition\tlogical\tscale\n\
             0\tDP-1\t0,0\t2304x1296\t1.667\n"
    );
  }
}
