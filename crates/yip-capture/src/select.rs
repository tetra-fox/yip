//! what to capture, as the user names it: a display, a region and the
//! units the region is in

use std::str::FromStr;

use anyhow::{Result, anyhow, bail};
use postcard_schema::Schema;
use serde::{Deserialize, Serialize};

use super::OutputInfo;

/// how the user named the display on `-d`: numeric goes to `Index`,
/// anything else to `Name`. [`DisplaySelector::resolve`] turns it into an
/// index once `ready_outputs()` returns
#[derive(Clone, Debug, Serialize, Deserialize, Schema)]
pub enum DisplaySelector {
  /// u32 rather than usize, whose wire width depends on the platform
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
  /// resolve against the backend's `ready_outputs()` list, returning
  /// the 0-based index downstream code wants. errors on an unknown
  /// name or out-of-range index. shared by the screenshot planner and
  /// the recording front-end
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

/// explicit region. `-r` is logical (compositor units), `-R` is physical
/// at max-scale. the planner + pipeline work in physical-max-scale;
/// `plan::normalize` converts the logical case after outputs are known.
/// width and height are unsigned: a zero-or-negative-extent rect is not
/// a valid capture target
#[derive(Clone, Debug, Serialize, Deserialize, Schema)]
pub struct Region {
  pub x: i32,
  pub y: i32,
  pub w: u32,
  pub h: u32,
}

/// the two coordinate spaces yip accepts on its region flags. tracked
/// past parse so the picker tooltip can report numbers in whichever
/// space the user asked for
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, Schema)]
pub enum CoordinateSpace {
  /// compositor's logical units. slurp / grim / wayshot speak this
  #[default]
  Logical,
  /// physical pixels in the max-scale projection. one unit = one PNG
  /// pixel in the saved file
  Physical,
}

impl FromStr for Region {
  type Err = String;
  /// parses slurp / grim's region syntax: `"X,Y WxH"`. tolerant of
  /// extra whitespace around any of the separators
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

  #[test]
  fn region_accepts_negative_origin() {
    // pins field order (x,y,w,h not x,y,x2,y2) and i32 sign acceptance
    let r: Region = "-500,-200 1000x800".parse().unwrap();
    assert_eq!((r.x, r.y, r.w, r.h), (-500, -200, 1000, 800));
  }

  #[test]
  fn region_trims_outer_whitespace() {
    // slurp emits strict "X,Y WxH" with no padding; we accept leading
    // / trailing whitespace so e.g. `"$(slurp)"` with a trailing
    // newline still parses cleanly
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
    // the previous "X,Y,W,H" format is no longer accepted; users
    // upgrading should see a clear error
    assert!("0,0,100,100".parse::<Region>().is_err());
  }

  #[test]
  fn region_rejects_malformed_origin_or_size() {
    // origin needs exactly two comma-separated parts; size needs
    // exactly one 'x'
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
