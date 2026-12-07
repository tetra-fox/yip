//! drawing for the on-screen chrome: the recording panel and picker tooltip
//!
//! one embedded font, one palette and one rasterizer (tiny-skia) for every
//! shape and glyph. text is sized by digit height, so a size reads as how tall
//! the numbers stand

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};

use skrifa::instance::{LocationRef, Size};
use skrifa::outline::{DrawSettings, Engine, HintingInstance, HintingOptions, OutlinePen, Target};
use skrifa::{FontRef, GlyphId, MetadataProvider as _, OutlineGlyphCollection};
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
  pub(crate) const TOOLTIP_BG: Rgba = Rgba::new(0, 0, 0, 217);
  /// the picker's shade over everything outside the selection
  pub(crate) const DIM: Rgba = Rgba::new(0, 0, 0, 166);
}

/// an sRGB color with straight alpha
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct Rgba {
  r: u8,
  g: u8,
  b: u8,
  a: u8,
}

impl Rgba {
  const fn new(r: u8, g: u8, b: u8, a: u8) -> Self {
    Self { r, g, b, a }
  }

  /// returns the opaque color of a 0xRRGGBB value
  const fn opaque(rgb: u32) -> Self {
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
  outlines: OutlineGlyphCollection<'static>,
  /// ppem per px of digit height: units per em over the top of the digit 0
  em_per_digit: f32,
}

impl Font {
  /// returns the ppem that sets digits `height` px tall
  fn ppem(&self, height: f32) -> f32 {
    height * self.em_per_digit
  }

  fn glyph(&self, c: char) -> GlyphId {
    let id = self.face.charmap().map(c);
    debug_assert!(
      id.is_some(),
      "{c:?} is in the embedded font subset (see `just subset-font`)"
    );
    id.unwrap_or(GlyphId::NOTDEF)
  }
}

// DejaVu Sans cut down by `just subset-font`, with its TrueType hinting. its
// default figures are tabular, so a ticking readout keeps its width
static FONT: LazyLock<Font> = LazyLock::new(|| {
  let face = FontRef::new(include_bytes!("../assets/fonts/DejaVuSans-subset.ttf"))
    .expect("the embedded font parses");
  let unscaled = LocationRef::default();
  let upem = face.metrics(Size::unscaled(), unscaled).units_per_em;
  let zero = face.charmap().map('0').expect("the embedded font has a 0");
  let digit_top = face
    .glyph_metrics(Size::unscaled(), unscaled)
    .bounds(zero)
    .expect("the 0 has bounds")
    .y_max;
  Font {
    outlines: face.outline_glyphs(),
    face,
    em_per_digit: f32::from(upem) / digit_top,
  }
});

/// returns the width of `text` with digits `height` tall, in buffer px
///
/// in whole pixels, from the hinted advances
fn buffer_text_width(text: &str, height: f32) -> f32 {
  let font = &*FONT;
  let ppem = font.ppem(height);
  let mut cache = glyph_cache();
  let width = text
    .chars()
    .map(|c| cache.shape(font, font.glyph(c), ppem).advance)
    .sum();
  drop(cache);
  width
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
    self.fill_unblended(rect, color);
  }

  /// makes every pixel a shape inside `area` can touch transparent
  ///
  /// edges round outward after scaling, so this also covers the antialiased
  /// fringe that [`Canvas::set_rect`], rounding to the nearest pixel, misses
  pub fn clear_under(&mut self, area: Area) {
    let s = self.scale;
    let Some(rect) = Rect::from_ltrb(
      (f64::from(area.x) * s).floor() as f32,
      (f64::from(area.y) * s).floor() as f32,
      (f64::from(area.x + area.w) * s).ceil() as f32,
      (f64::from(area.y + area.h) * s).ceil() as f32,
    ) else {
      return;
    };
    self.fill_unblended(rect, palette::CLEAR);
  }

  /// sets every pixel under a device-space rect to `color`
  fn fill_unblended(&mut self, rect: Rect, color: Rgba) {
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
  fn rounded_outline(&mut self, area: Area, radius: f32, width: f32, color: Rgba) {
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

  /// returns the width `text` draws at with digits `height` tall
  ///
  /// in canvas units, from the hinted advances at this canvas's scale, the
  /// same ones [`Canvas::text`] lays the glyphs out by
  pub fn text_width(&self, text: &str, height: f32) -> f32 {
    let s = self.scale as f32;
    buffer_text_width(text, height * s) / s
  }

  /// draws `text` from `x`, its digits `height` px tall with their tops at `top`
  ///
  /// each glyph starts on a whole pixel, where its hinting snaps to the grid
  pub fn text(&mut self, text: &str, x: f32, top: f32, height: f32, color: Rgba) {
    let font = &*FONT;
    let s = self.scale as f32;
    // everything from here is in buffer px
    let ppem = font.ppem(height * s);
    let baseline = ((top + height) * s).round() as i32;
    let rgba = self.paint_rgba(color);
    let mut pen = x * s;
    let mut cache = glyph_cache();
    for c in text.chars() {
      let id = font.glyph(c);
      let advance = cache.shape(font, id, ppem).advance;
      let image = cache.image(font, id, ppem, rgba);
      if let Some(pixmap) = &image.pixmap {
        self.pixmap.draw_pixmap(
          pen.round() as i32 + image.left,
          baseline + image.top,
          pixmap.as_ref(),
          &PixmapPaint::default(),
          Transform::identity(),
          None,
        );
      }
      pen += advance;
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

/// a glyph's hinted outline at one size
struct Shape {
  /// y-down from the pen on the baseline, `None` for a blank glyph (a space)
  path: Option<tiny_skia::Path>,
  advance: f32,
}

/// a hinted glyph drawn in one color, composited wherever it lands again
struct Image {
  /// premultiplied, `None` for a blank glyph
  pixmap: Option<Pixmap>,
  /// the image's top-left relative to the pen on the baseline
  left: i32,
  top: i32,
}

/// hinting instances, outlines and drawn glyphs, by size
///
/// the chrome draws a few dozen glyphs at a handful of sizes and colors, so
/// it stays small without eviction
#[derive(Default)]
struct GlyphCache {
  /// by ppem bits
  hinters: HashMap<u32, HintingInstance>,
  /// by glyph and ppem bits
  shapes: HashMap<(u32, u32), Shape>,
  /// by glyph, ppem bits and color in the canvas's byte order
  images: HashMap<(u32, u32, [u8; 4]), Image>,
}

static GLYPHS: LazyLock<Mutex<GlyphCache>> = LazyLock::new(Mutex::default);

fn glyph_cache() -> std::sync::MutexGuard<'static, GlyphCache> {
  // a poisoned lock only means another thread panicked mid-insert. the maps
  // hold whole entries or none, so they stay usable
  GLYPHS
    .lock()
    .unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl GlyphCache {
  fn shape(&mut self, font: &Font, id: GlyphId, ppem: f32) -> &Shape {
    let Self {
      hinters, shapes, ..
    } = self;
    shapes
      .entry((id.to_u32(), ppem.to_bits()))
      .or_insert_with(|| {
        let hinter = hinters
          .entry(ppem.to_bits())
          .or_insert_with(|| hinter(font, ppem));
        Shape::draw(font, id, ppem, hinter)
      })
  }

  fn image(&mut self, font: &Font, id: GlyphId, ppem: f32, rgba: [u8; 4]) -> &Image {
    let key = (id.to_u32(), ppem.to_bits(), rgba);
    if !self.images.contains_key(&key) {
      let image = Image::draw(self.shape(font, id, ppem), rgba);
      self.images.insert(key, image);
    }
    &self.images[&key]
  }
}

/// returns a hinting instance running the font's own TrueType instructions
///
/// the full (mono) target, though the result is antialiased: it snaps stems
/// to whole pixels both ways. the smooth target runs the v40 interpreter,
/// which leaves vertical stems straddling pixels and reads soft at these sizes
fn hinter(font: &Font, ppem: f32) -> HintingInstance {
  tracing::trace!(ppem, "ui font hinter built");
  let size = Size::new(ppem);
  let options = |engine| HintingOptions {
    engine,
    target: Target::Mono,
  };
  HintingInstance::new(
    &font.outlines,
    size,
    LocationRef::default(),
    options(Engine::Interpreter),
  )
  .or_else(|e| {
    tracing::warn!("ui font hinting failed at {ppem} ppem, autohinting it: {e}");
    HintingInstance::new(
      &font.outlines,
      size,
      LocationRef::default(),
      options(Engine::Auto(None)),
    )
  })
  .expect("the autohinter takes any glyf font")
}

impl Shape {
  fn draw(font: &Font, id: GlyphId, ppem: f32, hinter: &HintingInstance) -> Self {
    const IN_FONT: &str = "Font::glyph ids are in the font";
    let glyph = font.outlines.get(id).expect(IN_FONT);
    let linear = || {
      font
        .face
        .glyph_metrics(Size::new(ppem), LocationRef::default())
        .advance_width(id)
        .expect(IN_FONT)
    };
    let mut pen = PathPen(PathBuilder::new());
    let drawn = glyph
      .draw(DrawSettings::hinted(hinter, false), &mut pen)
      .or_else(|e| {
        tracing::warn!("hinting ui glyph {id} at {ppem} ppem, drawing it unhinted: {e}");
        // a failed draw can leave part of the outline in the pen
        pen = PathPen(PathBuilder::new());
        let unhinted = DrawSettings::unhinted(Size::new(ppem), LocationRef::default());
        glyph.draw(unhinted, &mut pen)
      });
    match drawn {
      Ok(metrics) => Self {
        path: pen.0.finish(),
        advance: metrics.advance_width.unwrap_or_else(linear),
      },
      Err(e) => {
        tracing::warn!("drawing ui glyph {id} at {ppem} ppem, leaving it blank: {e}");
        Self {
          path: None,
          advance: linear().round(),
        }
      }
    }
  }
}

impl Image {
  fn draw(shape: &Shape, rgba: [u8; 4]) -> Self {
    let blank = Self {
      pixmap: None,
      left: 0,
      top: 0,
    };
    let Some(path) = &shape.path else {
      return blank;
    };
    // one spare pixel each side holds the AA fringe
    let b = path.bounds();
    let left = b.left().floor() as i32 - 1;
    let top = b.top().floor() as i32 - 1;
    let w = (b.right().ceil() as i32 + 1 - left) as u32;
    let h = (b.bottom().ceil() as i32 + 1 - top) as u32;
    let Some(mut pixmap) = Pixmap::new(w, h) else {
      return blank;
    };
    let mut paint = Paint::default();
    paint.set_color_rgba8(rgba[0], rgba[1], rgba[2], rgba[3]);
    pixmap.fill_path(
      path,
      &paint,
      FillRule::Winding,
      Transform::from_translate(-left as f32, -top as f32),
      None,
    );
    Self {
      pixmap: Some(pixmap),
      left,
      top,
    }
  }
}

/// collects a glyph outline into a tiny-skia path, flipped to y-down
struct PathPen(PathBuilder);

impl OutlinePen for PathPen {
  fn move_to(&mut self, x: f32, y: f32) {
    self.0.move_to(x, -y);
  }
  fn line_to(&mut self, x: f32, y: f32) {
    self.0.line_to(x, -y);
  }
  fn quad_to(&mut self, cx0: f32, cy0: f32, x: f32, y: f32) {
    self.0.quad_to(cx0, -cy0, x, -y);
  }
  fn curve_to(&mut self, cx0: f32, cy0: f32, cx1: f32, cy1: f32, x: f32, y: f32) {
    self.0.cubic_to(cx0, -cy0, cx1, -cy1, x, -y);
  }
  fn close(&mut self) {
    self.0.close();
  }
}

/// returns a rect path with circular corners, `None` when it has no area
fn rounded_rect_path(area: Area, radius: f32) -> Option<tiny_skia::Path> {
  let Area { x, y, w, h } = area;
  // also rejects NaN. an inset can leave a negative side, which clamp below
  // would panic on
  if !(w > 0.0 && h > 0.0) {
    return None;
  }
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
    // the canvas below is unscaled, so buffer px are its units
    .map(|l| buffer_text_width(l, digit))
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
  fn rounded_shapes_skip_areas_with_no_size() {
    let mut data = vec![0; 8 * 8 * 4];
    let mut c = Canvas::new(&mut data, 8, 8, PixelOrder::Rgba, 1.0).expect("8x8 fits its data");
    let small = Area {
      x: 2.0,
      y: 2.0,
      w: 1.0,
      h: 1.0,
    };
    // the inset half-width leaves the stroke path a negative size
    c.rounded_outline(small, 0.5, 2.0, palette::WHITE);
    c.rounded_rect(small.inset(1.0), 0.5, palette::WHITE);
    assert!(rounded_rect_path(Area { w: 0.0, ..small }, 0.5).is_none());
    assert!(
      rounded_rect_path(
        Area {
          h: f32::NAN,
          ..small
        },
        0.5
      )
      .is_none()
    );
    assert!(data.iter().all(|&b| b == 0));
  }

  #[test]
  fn text_width_matches_what_text_draws() {
    // without a viewport the rec chrome draws on a canvas scaled by a
    // fractional ratio and centers text by this width. so a word drawn after
    // another at its measured width has to land where the whole line puts it
    let (w, h) = (640, 80);
    for scale in [1.0, 1.142_7, 1.6, 2.0] {
      for height in [14.0, 18.0, 25.0] {
        let mut whole = vec![0; w * h * 4];
        let mut c = Canvas::new(&mut whole, w as u32, h as u32, PixelOrder::Rgba, scale)
          .expect("canvas fits its data");
        c.text("CTRL-C TO STOP", 0.0, 0.0, height, palette::WHITE);
        let mut split = vec![0; w * h * 4];
        let mut c = Canvas::new(&mut split, w as u32, h as u32, PixelOrder::Rgba, scale)
          .expect("canvas fits its data");
        let x = c.text_width("CTRL-C", height);
        c.text("CTRL-C", 0.0, 0.0, height, palette::WHITE);
        c.text(" TO STOP", x, 0.0, height, palette::WHITE);
        assert!(whole == split, "{height} px at scale {scale}");
      }
    }
  }

  #[test]
  fn digits_share_one_width() {
    // the recording timer and the picker readout tick in place only while
    // every figure has the same hinted advance. the sweep covers every digit
    // height to 200 px in 1/8 px steps, which reaches every whole ppem the
    // font hints at up to 200 px
    for eighths in 4 * 8..=200 * 8 {
      let height = eighths as f32 / 8.0;
      let w = buffer_text_width("0", height);
      for d in '1'..='9' {
        assert_eq!(
          buffer_text_width(&d.to_string(), height),
          w,
          "digit {d} at {height} px"
        );
      }
    }
  }
}
