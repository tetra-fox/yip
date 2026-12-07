//! axis-aligned rects for the logical-pixel geometry

/// an axis-aligned rect, held as its min and max corners
///
/// [`Self::from_corners`] orders the corners, so min <= max on both axes.
/// [`Self::from_xywh`] keeps that only for a non-negative size. the right and
/// bottom edges are exclusive, so rects that share a seam don't overlap
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct Rect {
  pub min_x: f64,
  pub min_y: f64,
  pub max_x: f64,
  pub max_y: f64,
}

impl Rect {
  /// builds the rect with origin `(x, y)` and size `w` x `h`
  pub const fn from_xywh(x: f64, y: f64, w: f64, h: f64) -> Self {
    Self {
      min_x: x,
      min_y: y,
      max_x: x + w,
      max_y: y + h,
    }
  }

  /// builds the rect spanned by two opposite corners, in either order
  pub const fn from_corners(a: (f64, f64), b: (f64, f64)) -> Self {
    Self {
      min_x: a.0.min(b.0),
      min_y: a.1.min(b.1),
      max_x: a.0.max(b.0),
      max_y: a.1.max(b.1),
    }
  }

  pub const fn width(&self) -> f64 {
    self.max_x - self.min_x
  }

  pub const fn height(&self) -> f64 {
    self.max_y - self.min_y
  }

  pub const fn center(&self) -> (f64, f64) {
    (
      f64::midpoint(self.min_x, self.max_x),
      f64::midpoint(self.min_y, self.max_y),
    )
  }

  /// returns whether the point `p` lies inside
  ///
  /// the right and bottom edges are exclusive, so a point on a seam belongs
  /// to the rect that starts there
  pub const fn contains(&self, p: (f64, f64)) -> bool {
    p.0 >= self.min_x && p.0 < self.max_x && p.1 >= self.min_y && p.1 < self.max_y
  }

  /// returns whether `other` lies entirely inside, edges included
  pub const fn contains_rect(&self, other: &Self) -> bool {
    other.min_x >= self.min_x
      && other.min_y >= self.min_y
      && other.max_x <= self.max_x
      && other.max_y <= self.max_y
  }

  /// returns the overlap of two rects, `None` when it has no area
  ///
  /// rects that only touch along an edge don't intersect
  pub const fn intersect(&self, other: &Self) -> Option<Self> {
    let r = Self {
      min_x: self.min_x.max(other.min_x),
      min_y: self.min_y.max(other.min_y),
      max_x: self.max_x.min(other.max_x),
      max_y: self.max_y.min(other.max_y),
    };
    if r.max_x <= r.min_x || r.max_y <= r.min_y {
      return None;
    }
    Some(r)
  }

  /// returns whether the rects overlap with nonzero area
  pub const fn intersects(&self, other: &Self) -> bool {
    self.intersect(other).is_some()
  }

  /// returns the smallest rect covering both
  #[must_use]
  pub(crate) const fn union(&self, other: &Self) -> Self {
    Self {
      min_x: self.min_x.min(other.min_x),
      min_y: self.min_y.min(other.min_y),
      max_x: self.max_x.max(other.max_x),
      max_y: self.max_y.max(other.max_y),
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn touching_edge_does_not_intersect() {
    // the rects share only the edge at x=1000, a zero-area intersection.
    // counting it would pull the neighbouring monitor into the stitch, and
    // its scale into the output size
    let a = Rect::from_xywh(0.0, 0.0, 1000.0, 1000.0);
    let b = Rect::from_xywh(1000.0, 0.0, 1000.0, 1000.0);
    assert_eq!(a.intersect(&b), None);
  }
}
