//! what to capture, as the user names it
//!
//! a display, a region and the units the region is in

use std::str::FromStr;

use anyhow::{Result, anyhow, bail};
use postcard_schema::Schema;
use serde::{Deserialize, Serialize};

use super::{OutputInfo, Rect};

/// a display as the user names it on `-d`
///
/// a number parses as `Index`, anything else as `Name`.
/// [`DisplaySelector::resolve`] turns it into an index into `ready_outputs()`
#[derive(Clone, Debug, Serialize, Deserialize, Schema)]
pub enum DisplaySelector {
  /// 0-based position in `ready_outputs()`
  // u32 because usize's wire width depends on the platform
  Index(u32),
  Name(String),
}

impl FromStr for DisplaySelector {
  type Err = String;
  fn from_str(s: &str) -> std::result::Result<Self, String> {
    if let Ok(n) = s.parse::<u32>() {
      Ok(Self::Index(n))
    } else {
      Ok(Self::Name(s.to_string()))
    }
  }
}

impl DisplaySelector {
  /// resolves to a 0-based index into `outputs`, the backend's `ready_outputs()`
  ///
  /// errors on an unknown name or an out-of-range index
  pub fn resolve(&self, outputs: &[OutputInfo]) -> Result<usize> {
    match self {
      Self::Index(i) => {
        let i = *i as usize;
        if i >= outputs.len() {
          bail!(
            "display index {i} out of range: {} display(s) available. \
                         run `yip displays` to see them",
            outputs.len(),
          );
        }
        Ok(i)
      }
      Self::Name(name) => outputs
        .iter()
        .position(|o| o.name.as_deref() == Some(name.as_str()))
        .ok_or_else(|| {
          anyhow!(
            "no display named {name:?}. run `yip displays` to \
                         see available displays"
          )
        }),
    }
  }
}

/// a region as `x,y wxh`, in the space its flag names
///
/// `-r` gives compositor logical units, `-R` physical pixels at max scale.
/// the screenshot planner and pipeline work in physical pixels at max scale
/// and convert a logical region once outputs are known. parsing rejects a
/// zero width or height
#[derive(Clone, Debug, Serialize, Deserialize, Schema)]
pub struct Region {
  pub x: i32,
  pub y: i32,
  pub w: u32,
  pub h: u32,
}

/// the coordinate space of a region flag
///
/// carried past parsing so the picker tooltip reports numbers in the space
/// the user asked for
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, Schema)]
pub enum CoordinateSpace {
  /// compositor's logical units. slurp / grim / wayshot speak this
  #[default]
  Logical,
  /// physical pixels in the max-scale projection
  ///
  /// one unit is one pixel at the desktop's highest scale. the saved PNG is
  /// at the highest scale among the monitors the capture covers
  Physical,
}

impl Region {
  /// returns the rect it covers, in its own space
  pub fn rect(&self) -> Rect {
    Rect::from_xywh(self.x.into(), self.y.into(), self.w.into(), self.h.into())
  }
}

impl FromStr for Region {
  type Err = String;
  /// parses slurp and grim's region syntax, `"X,Y WxH"`
  ///
  /// accepts leading, trailing and repeated whitespace between the two halves
  fn from_str(s: &str) -> std::result::Result<Self, String> {
    let s = s.trim();
    let mut halves = s.split_whitespace();
    let (Some(origin), Some(size)) = (halves.next(), halves.next()) else {
      return Err(format!("region must be \"x,y wxh\" (got {s:?})"));
    };
    if halves.next().is_some() {
      return Err(format!("region must be \"x,y wxh\" (got {s:?})"));
    }
    let origin_parts: Vec<&str> = origin.split(',').map(str::trim).collect();
    if origin_parts.len() != 2 {
      return Err(format!("region origin must be \"x,y\" (got {origin:?})"));
    }
    let size_parts: Vec<&str> = size.split('x').map(str::trim).collect();
    if size_parts.len() != 2 {
      return Err(format!("region size must be \"wxh\" (got {size:?})"));
    }
    let x = origin_parts[0]
      .parse::<i32>()
      .map_err(|e| format!("x: {e}"))?;
    let y = origin_parts[1]
      .parse::<i32>()
      .map_err(|e| format!("y: {e}"))?;
    let w = size_parts[0]
      .parse::<u32>()
      .map_err(|e| format!("width: {e}"))?;
    let h = size_parts[1]
      .parse::<u32>()
      .map_err(|e| format!("height: {e}"))?;
    if w == 0 || h == 0 {
      return Err(format!("width and height must be positive (got {w}x{h})"));
    }
    Ok(Self { x, y, w, h })
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  fn output(name: &str) -> OutputInfo {
    OutputInfo {
      id: 0,
      name: Some(name.to_owned()),
      logical_x: 0,
      logical_y: 0,
      logical_width: 1920,
      logical_height: 1080,
      physical_width: 1920,
      physical_height: 1080,
    }
  }

  #[test]
  fn a_display_resolves_by_name_or_index_and_misses_are_errors() {
    let outputs = [output("DP-1"), output("HDMI-A-1")];
    let by_name = DisplaySelector::Name("HDMI-A-1".to_owned());
    assert_eq!(by_name.resolve(&outputs).unwrap(), 1);
    assert_eq!(DisplaySelector::Index(0).resolve(&outputs).unwrap(), 0);
    assert!(DisplaySelector::Index(2).resolve(&outputs).is_err());
    let unknown = DisplaySelector::Name("DP-9".to_owned());
    assert!(unknown.resolve(&outputs).is_err());
  }

  #[test]
  fn region_accepts_negative_origin() {
    // pins field order (x,y,w,h not x,y,x2,y2) and i32 sign acceptance
    let r: Region = "-500,-200 1000x800".parse().unwrap();
    assert_eq!((r.x, r.y, r.w, r.h), (-500, -200, 1000, 800));
  }

  #[test]
  fn region_trims_outer_whitespace() {
    // slurp prints strict "X,Y WxH". trimming lets padded or piped input
    // with a trailing newline parse
    let r: Region = "  0,0 100x100\n".parse().unwrap();
    assert_eq!((r.x, r.y, r.w, r.h), (0, 0, 100, 100));
  }

  #[test]
  fn region_matches_slurp_output_exactly() {
    // slurp emits "X,Y WxH" with a single space and no padding -- make
    // sure that exact string parses (drop-in for `-r "$(slurp)"`)
    let r: Region = "783,746 177x251".parse().unwrap();
    assert_eq!((r.x, r.y, r.w, r.h), (783, 746, 177, 251));
  }

  #[test]
  fn region_rejects_old_comma_only_syntax() {
    assert!("0,0,100,100".parse::<Region>().is_err());
  }

  #[test]
  fn region_rejects_malformed_origin_or_size() {
    // origin needs exactly two comma-separated parts. size needs exactly
    // one 'x'
    assert!("0 100x100".parse::<Region>().is_err());
    assert!("0,0 100".parse::<Region>().is_err());
    assert!("0,0,0 100x100".parse::<Region>().is_err());
    assert!("0,0 100x100x100".parse::<Region>().is_err());
  }

  #[test]
  fn region_rejects_zero_dimensions() {
    // both sides of the `w == 0 || h == 0` guard
    assert!("0,0 0x100".parse::<Region>().is_err());
    assert!("0,0 100x0".parse::<Region>().is_err());
  }
}
