//! drawing for the on-screen chrome: the recording panel and picker tooltip
//!
//! one embedded font, one palette and one rasterizer (tiny-skia) for every
//! shape and glyph. text is sized by digit height, so a size reads as how tall
//! the numbers stand

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};

use ab_glyph::{Font as _, FontRef, OutlineCurve};
use tiny_skia::{
  BlendMode, FillRule, LineCap, Paint, PathBuilder, Pixmap, PixmapMut, PixmapPaint, Rect, Stroke,
  Transform,
};

/// the chrome's colors, in sRGB
pub mod palette {
  use super::Rgba;

  /// fully transparent, for erasing
  pub const CLEAR: Rgba = Rgba::new(0, 0, 0, 0);
  pub const WHITE: Rgba = Rgba::opaque(0xFF_FFFF);
  /// where the countdown ring's color ends up
  pub const LIGHT_BLUE: Rgba = Rgba::opaque(0x7A_B8F5);
  /// the ring while recording
  pub const GREEN: Rgba = Rgba::opaque(0x34_C759);
  pub const PANEL_BG: Rgba = Rgba::opaque(0x1C_1C1E);
  pub const PANEL_OUTLINE: Rgba = Rgba::opaque(0x3F_3F44);
  /// a hovered panel button's background
  pub const HOVER: Rgba = Rgba::opaque(0x34_3438);
  pub const TEXT: Rgba = Rgba::opaque(0xF2_F2F2);
  /// disabled controls and secondary text
  pub const GRAY: Rgba = Rgba::opaque(0x6A_6A6A);
  pub const RED: Rgba = Rgba::opaque(0xE0_5050);
  pub const TOOLTIP_BG: Rgba = Rgba::new(0, 0, 0, 217);
  /// the picker's shade over everything outside the selection
  pub const DIM: Rgba = Rgba::new(0, 0, 0, 166);
}

/// an sRGB color with straight alpha
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct Rgba {
  pub r: u8,
  pub g: u8,
  pub b: u8,
  pub a: u8,
}

impl Rgba {
  pub const fn new(r: u8, g: u8, b: u8, a: u8) -> Self {
    Self { r, g, b, a }
  }

  /// returns the opaque color of a 0xRRGGBB value
  pub const fn opaque(rgb: u32) -> Self {
    Self::new((rgb >> 16) as u8, (rgb >> 8) as u8, rgb as u8, 0xFF)
  }

  /// blends toward `other` by `t` in 0..1, per channel
  #[must_use]
  pub fn lerp(self, other: Self, t: f32) -> Self {
    let ch = |a: u8, b: u8| (f32::from(a) + (f32::from(b) - f32::from(a)) * t) as u8;
    Self::new(
      ch(self.r, other.r),
      ch(self.g, other.g),
      ch(self.b, other.b),
      ch(self.a, other.a),
    )
  }

  /// returns linear-light RGB and straight alpha in 0..1, for shader uniforms
  pub(crate) fn to_linear(self) -> [f32; 4] {
    let lin = |c: u8| {
      let c = f32::from(c) / 255.0;
      if c <= 0.04045 {
        c / 12.92
      } else {
        ((c + 0.055) / 1.055).powf(2.4)
      }
    };
    [
      lin(self.r),
      lin(self.g),
      lin(self.b),
      f32::from(self.a) / 255.0,
    ]
  }
}

/// the embedded face and the digit height that text sizes are given in
struct Font {
  face: FontRef<'static>,
  /// top of the digit 0 above the baseline, in font units
  digit_top: f32,
}

// DejaVu Sans cut down by `just subset-font`. its default figures are
// tabular, so a ticking readout keeps its width
static FONT: LazyLock<Font> = LazyLock::new(|| {
  let face = FontRef::try_from_slice(include_bytes!("../assets/fonts/DejaVuSans-subset.ttf"))
    .expect("the embedded font parses");
  let digit_top = face
    .outline(face.glyph_id('0'))
    .expect("the embedded font has a 0")
    .bounds
    .min
    .y;
  Font { face, digit_top }
});

/// returns the width of `text` set with digits `height` px tall
pub fn text_width(text: &str, height: f32) -> f32 {
  let font = &*FONT;
  let scale = height / font.digit_top;
  text
    .chars()
    .map(|c| font.face.h_advance_unscaled(font.face.glyph_id(c)))
    .sum::<f32>()
    * scale
}

/// a rect in a canvas's drawing units
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct Area {
  pub x: f32,
  pub y: f32,
  pub w: f32,
  pub h: f32,
}

impl Area {
  /// returns the rect shrunk by `by` on every side
  #[must_use]
  pub fn inset(self, by: f32) -> Self {
    Self {
      x: self.x + by,
      y: self.y + by,
      w: self.w - 2.0 * by,
      h: self.h - 2.0 * by,
    }
  }
}

/// the byte order of a canvas's pixels
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum PixelOrder {
  Rgba,
  /// a wl_shm Argb8888 buffer as it sits in little-endian memory
  Bgra,
}

/// a premultiplied pixel buffer the chrome draws into
///
/// shape coordinates are scaled by `scale` on the way in, so a caller can
/// draw in its own units over a buffer of another density
pub struct Canvas<'a> {
  pixmap: PixmapMut<'a>,
  order: PixelOrder,
  scale: f64,
}

impl<'a> Canvas<'a> {
  /// wraps `data`, `width` by `height` pixels at 4 bytes each, no row padding
  ///
  /// `None` when the size is zero or `data` is too short for it
  pub fn new(
    data: &'a mut [u8],
    width: u32,
    height: u32,
    order: PixelOrder,
    scale: f64,
  ) -> Option<Self> {
    Some(Self {
      pixmap: PixmapMut::from_bytes(data, width, height)?,
      order,
      scale,
    })
  }

  /// returns a solid paint of `c` for this canvas
  fn paint(&self, c: Rgba) -> Paint<'static> {
    let [r, g, b, a] = self.paint_rgba(c);
    let mut paint = Paint::default();
    paint.set_color_rgba8(r, g, b, a);
    paint
  }

  fn transform(&self) -> Transform {
    Transform::from_scale(self.scale as f32, self.scale as f32)
  }

  /// makes every pixel transparent
  pub fn clear(&mut self) {
    self.pixmap.fill(tiny_skia::Color::TRANSPARENT);
  }

  /// sets the whole pixels under a signed rect to `color`, unblended
  ///
  /// edges round to the nearest pixel after scaling and no edge is
  /// antialiased, so the result is the same as filling integer coordinates.
  /// parts off the canvas are skipped
  pub fn set_rect(&mut self, x: i32, y: i32, w: u32, h: u32, color: Rgba) {
    let edge = |v: i64| (v as f64 * self.scale).round() as f32;
    let Some(rect) = Rect::from_ltrb(
      edge(x.into()),
      edge(y.into()),
      edge(i64::from(x) + i64::from(w)),
      edge(i64::from(y) + i64::from(h)),
    ) else {
      return;
    };
    let mut paint = self.paint(color);
    paint.anti_alias = false;
    paint.blend_mode = BlendMode::Source;
    self
      .pixmap
      .fill_rect(rect, &paint, Transform::identity(), None);
  }

  /// fills a rect with corners rounded to `radius`
  pub fn rounded_rect(&mut self, area: Area, radius: f32, color: Rgba) {
    if let Some(path) = rounded_rect_path(area, radius) {
      self.fill(&path, color);
    }
  }

  /// strokes the inside edge of a rounded rect, `width` thick
  pub fn rounded_outline(&mut self, area: Area, radius: f32, width: f32, color: Rgba) {
    // the stroke centers on the path, so the path runs half a width inside
    let half = width / 2.0;
    let Some(path) = rounded_rect_path(area.inset(half), radius - half) else {
      return;
    };
    let stroke = Stroke {
      width,
      ..Stroke::default()
    };
    let paint = self.paint(color);
    let transform = self.transform();
    self
      .pixmap
      .stroke_path(&path, &paint, &stroke, transform, None);
  }

  pub fn circle(&mut self, cx: f32, cy: f32, radius: f32, color: Rgba) {
    if let Some(path) = PathBuilder::from_circle(cx, cy, radius) {
      self.fill(&path, color);
    }
  }

  /// draws an X corner to corner across a `size` square
  pub fn cross(&mut self, x: f32, y: f32, size: f32, color: Rgba) {
    let mut pb = PathBuilder::new();
    pb.move_to(x, y);
    pb.line_to(x + size, y + size);
    pb.move_to(x + size, y);
    pb.line_to(x, y + size);
    let Some(path) = pb.finish() else {
      return;
    };
    let stroke = Stroke {
      width: size / 6.0,
      line_cap: LineCap::Butt,
      ..Stroke::default()
    };
    let paint = self.paint(color);
    let transform = self.transform();
    self
      .pixmap
      .stroke_path(&path, &paint, &stroke, transform, None);
  }

  /// draws `text` from `x`, its digits `height` px tall with their tops at `top`
  ///
  /// glyphs land on a quarter-pixel grid, where the cache keeps them
  pub fn text(&mut self, text: &str, x: f32, top: f32, height: f32, color: Rgba) {
    let font = &*FONT;
    let s = self.scale as f32;
    // everything from here is in buffer px
    let px_height = height * s;
    let units = px_height / font.digit_top;
    let baseline = Quarter::of((top + height) * s);
    let rgba = self.paint_rgba(color);
    let mut pen = x * s;
    // a poisoned lock only means another thread panicked mid-insert. the map
    // holds whole entries or none, so it stays usable
    let mut cache = GLYPHS
      .lock()
      .unwrap_or_else(std::sync::PoisonError::into_inner);
    for c in text.chars() {
      let id = font.face.glyph_id(c);
      debug_assert!(
        id.0 != 0,
        "{c:?} is in the embedded font subset (see `just subset-font`)"
      );
      let at = Quarter::of(pen);
      let key = GlyphKey {
        id: id.0,
        height: px_height.to_bits(),
        rgba,
        sub: (at.sub, baseline.sub),
      };
      let glyph = cache
        .entry(key)
        .or_insert_with(|| CachedGlyph::render(font, id, units, key.sub, rgba));
      if let Some(image) = &glyph.image {
        self.pixmap.draw_pixmap(
          at.whole + glyph.left,
          baseline.whole + glyph.top,
          image.as_ref(),
          &PixmapPaint::default(),
          Transform::identity(),
          None,
        );
      }
      pen += font.face.h_advance_unscaled(id) * units;
    }
    drop(cache);
  }

  /// returns `c` in the byte order this canvas stores
  ///
  /// tiny-skia writes RGBA. fills, AA and glyph coverage all work per channel,
  /// so swapping R and B going in gives exact BGRA
  const fn paint_rgba(&self, c: Rgba) -> [u8; 4] {
    match self.order {
      PixelOrder::Rgba => [c.r, c.g, c.b, c.a],
      PixelOrder::Bgra => [c.b, c.g, c.r, c.a],
    }
  }

  fn fill(&mut self, path: &tiny_skia::Path, color: Rgba) {
    let paint = self.paint(color);
    let transform = self.transform();
    self
      .pixmap
      .fill_path(path, &paint, FillRule::Winding, transform, None);
  }
}

/// a position split into whole pixels and quarters of a pixel
#[derive(Copy, Clone)]
struct Quarter {
  whole: i32,
  /// 0..4
  sub: u8,
}

impl Quarter {
  fn of(v: f32) -> Self {
    let q = (v * 4.0).round() as i32;
    Self {
      whole: q.div_euclid(4),
      sub: q.rem_euclid(4) as u8,
    }
  }

  fn offset(sub: u8) -> f32 {
    f32::from(sub) / 4.0
  }
}

/// what makes one drawn glyph image differ from another
#[derive(Copy, Clone, PartialEq, Eq, Hash)]
struct GlyphKey {
  id: u16,
  /// pixel height, as f32 bits
  height: u32,
  /// color in the target canvas's byte order
  rgba: [u8; 4],
  /// quarter-pixel offset of the pen and the baseline
  sub: (u8, u8),
}

/// a glyph drawn once, composited wherever it lands again
struct CachedGlyph {
  /// premultiplied, `None` for a glyph with no outline (a space)
  image: Option<Pixmap>,
  /// the image's top-left relative to the pen and baseline pixels
  left: i32,
  top: i32,
}

impl CachedGlyph {
  fn render(font: &Font, id: ab_glyph::GlyphId, units: f32, sub: (u8, u8), rgba: [u8; 4]) -> Self {
    let blank = Self {
      image: None,
      left: 0,
      top: 0,
    };
    let Some(outline) = font.face.outline(id) else {
      return blank;
    };
    let (ox, oy) = (Quarter::offset(sub.0), Quarter::offset(sub.1));
    // bounds.min is the top-left in font units (y-up), so min.y is the top.
    // one spare pixel each side holds the AA fringe
    let b = outline.bounds;
    let left = (ox + b.min.x * units).floor() as i32 - 1;
    let top = (oy - b.min.y * units).floor() as i32 - 1;
    let right = (ox + b.max.x * units).ceil() as i32 + 1;
    let bottom = (oy - b.max.y * units).ceil() as i32 + 1;
    let (Ok(w), Ok(h)) = (u32::try_from(right - left), u32::try_from(bottom - top)) else {
      return blank;
    };
    let Some(mut image) = Pixmap::new(w, h) else {
      return blank;
    };
    let (dx, dy) = (ox - left as f32, oy - top as f32);
    // font units are y-up from the baseline
    let Some(path) = outline_path(&outline, |p| (dx + p.x * units, dy - p.y * units)) else {
      return blank;
    };
    let mut paint = Paint::default();
    paint.set_color_rgba8(rgba[0], rgba[1], rgba[2], rgba[3]);
    image.fill_path(
      &path,
      &paint,
      FillRule::Winding,
      Transform::identity(),
      None,
    );
    Self {
      image: Some(image),
      left,
      top,
    }
  }
}

// the chrome draws a few dozen glyphs at a handful of sizes and colors, so the
// cache stays small without eviction
static GLYPHS: LazyLock<Mutex<HashMap<GlyphKey, CachedGlyph>>> =
  LazyLock::new(|| Mutex::new(HashMap::new()));

/// returns a glyph outline as a path, its points mapped through `at`
fn outline_path(
  outline: &ab_glyph::Outline,
  at: impl Fn(ab_glyph::Point) -> (f32, f32),
) -> Option<tiny_skia::Path> {
  let mut pb = PathBuilder::new();
  let mut end = None;
  for curve in &outline.curves {
    let start = match curve {
      OutlineCurve::Line(p0, _) | OutlineCurve::Quad(p0, ..) | OutlineCurve::Cubic(p0, ..) => *p0,
    };
    // a curve that doesn't continue the last one starts a new contour
    if end != Some(start) {
      if end.is_some() {
        pb.close();
      }
      let (sx, sy) = at(start);
      pb.move_to(sx, sy);
    }
    end = Some(match *curve {
      OutlineCurve::Line(_, p1) => {
        let (x1, y1) = at(p1);
        pb.line_to(x1, y1);
        p1
      }
      OutlineCurve::Quad(_, p1, p2) => {
        let ((x1, y1), (x2, y2)) = (at(p1), at(p2));
        pb.quad_to(x1, y1, x2, y2);
        p2
      }
      OutlineCurve::Cubic(_, p1, p2, p3) => {
        let ((x1, y1), (x2, y2), (x3, y3)) = (at(p1), at(p2), at(p3));
        pb.cubic_to(x1, y1, x2, y2, x3, y3);
        p3
      }
    });
  }
  if end.is_some() {
    pb.close();
  }
  pb.finish()
}

/// returns a rect path with circular corners, `None` when it has no area
fn rounded_rect_path(area: Area, radius: f32) -> Option<tiny_skia::Path> {
  let Area { x, y, w, h } = area;
  let r = radius.clamp(0.0, w.min(h) / 2.0);
  // control-point distance that makes a cubic quarter circle
  let k = r * 0.552_284_8;
  let (x1, y1) = (x + w, y + h);
  let mut pb = PathBuilder::new();
  pb.move_to(x + r, y);
  pb.line_to(x1 - r, y);
  pb.cubic_to(x1 - r + k, y, x1, y + r - k, x1, y + r);
  pb.line_to(x1, y1 - r);
  pb.cubic_to(x1, y1 - r + k, x1 - r + k, y1, x1 - r, y1);
  pb.line_to(x + r, y1);
  pb.cubic_to(x + r - k, y1, x, y1 - r + k, x, y1 - r);
  pb.line_to(x, y + r);
  pb.cubic_to(x, y + r - k, x + r - k, y, x + r, y);
  pb.close();
  pb.finish()
}

/// the picker's cursor and selection readout, drawn
pub(crate) struct Tooltip {
  pub(crate) width: u32,
  pub(crate) height: u32,
  /// sRGB with straight alpha, rows packed
  pub(crate) rgba: Vec<u8>,
}

// tooltip sizes in logical px, scaled by the display's physical per logical
const TOOLTIP_DIGIT: f32 = 10.5;
const TOOLTIP_PAD: f32 = 6.0;
const TOOLTIP_LINE_GAP: f32 = 1.5;
const TOOLTIP_BORDER: f32 = 1.5;
const TOOLTIP_RADIUS: f32 = 4.0;

/// draws the tooltip box with one text line per entry of `lines`
///
/// `scale` is physical px per logical px. the box is whole physical pixels
pub(crate) fn tooltip(lines: &[&str], scale: f32) -> Tooltip {
  let digit = (TOOLTIP_DIGIT * scale).round();
  let pad = (TOOLTIP_PAD * scale).round();
  let gap = (TOOLTIP_LINE_GAP * scale).round();
  let widest = lines
    .iter()
    .map(|l| text_width(l, digit))
    .fold(0.0, f32::max);
  let n = lines.len() as f32;
  let width = (2.0 * pad + widest).ceil() as u32;
  let height = (2.0 * pad + n * digit + (n - 1.0).max(0.0) * gap) as u32;
  let mut pixmap = Pixmap::new(width.max(1), height.max(1)).expect("the tooltip has an area");
  {
    let mut canvas = Canvas {
      pixmap: pixmap.as_mut(),
      order: PixelOrder::Rgba,
      scale: 1.0,
    };
    let area = Area {
      x: 0.0,
      y: 0.0,
      w: width as f32,
      h: height as f32,
    };
    let radius = TOOLTIP_RADIUS * scale;
    canvas.rounded_rect(area, radius, palette::TOOLTIP_BG);
    let border = (TOOLTIP_BORDER * scale).round().max(1.0);
    canvas.rounded_outline(area, radius, border, palette::WHITE);
    for (i, line) in lines.iter().enumerate() {
      let top = pad + i as f32 * (digit + gap);
      canvas.text(line, pad, top, digit, palette::WHITE);
    }
  }
  let rgba = pixmap
    .pixels()
    .iter()
    .flat_map(|p| {
      let c = p.demultiply();
      [c.red(), c.green(), c.blue(), c.alpha()]
    })
    .collect();
  Tooltip {
    width: pixmap.width(),
    height: pixmap.height(),
    rgba,
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn digits_share_one_width() {
    // the recording timer and the picker readout tick in place only while
    // every figure has the same advance
    let w = text_width("0", 14.0);
    for d in '1'..='9' {
      assert_eq!(text_width(&d.to_string(), 14.0), w, "digit {d}");
    }
  }
}
