//! per-window capture via PrintWindow
//!
//! renders the window, including DWM/GPU-composited content
//! (PW_RENDERFULLCONTENT), into a top-down 32-bit DIB, then crops to the
//! visible frame bounds and reorders BGRA to RGBA. unlike a desktop crop this
//! captures the window's own pixels even where another window overlaps it.
//! some hardware-accelerated apps render black through PrintWindow. on failure
//! the caller falls back to cropping the desktop

use anyhow::{Context, Result, bail};
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Dwm::{DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute};
use windows::Win32::Graphics::Gdi::{
  BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS,
  DeleteDC, DeleteObject, GdiFlush, HGDIOBJ, SelectObject,
};
use windows::Win32::Storage::Xps::{PRINT_WINDOW_FLAGS, PrintWindow};
use windows::Win32::UI::WindowsAndMessaging::{GetWindowRect, PW_RENDERFULLCONTENT};

use crate::Picture;

pub(super) fn capture_window(hwnd: HWND) -> Result<Picture> {
  let wr = window_rect(hwnd)?;
  // the visible frame with no drop shadow, matching the picker highlight
  let fb = frame_bounds(hwnd).unwrap_or_else(|| {
    tracing::debug!("no dwm frame bounds, cropping to the window rect");
    wr
  });
  tracing::debug!(
    window = ?(wr.left, wr.top, wr.right, wr.bottom),
    frame = ?(fb.left, fb.top, fb.right, fb.bottom),
    "PrintWindow capture",
  );
  let ww = wr.right - wr.left;
  let wh = wr.bottom - wr.top;
  if ww <= 0 || wh <= 0 {
    bail!("window has non-positive size");
  }

  // SAFETY: None yields a memory DC compatible with the screen
  let mem_dc = unsafe { CreateCompatibleDC(None) };
  if mem_dc.0.is_null() {
    bail!("CreateCompatibleDC failed");
  }

  let bmi = BITMAPINFO {
    bmiHeader: BITMAPINFOHEADER {
      biSize: size_of::<BITMAPINFOHEADER>() as u32,
      biWidth: ww,
      // negative height selects top-down rows, matching our RGBA layout
      biHeight: -wh,
      biPlanes: 1,
      biBitCount: 32,
      biCompression: BI_RGB.0,
      ..Default::default()
    },
    ..Default::default()
  };

  let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
  // SAFETY: bmi describes a valid 32-bit top-down DIB, and bits receives the
  // pixel pointer owned by the returned bitmap
  let created = unsafe { CreateDIBSection(Some(mem_dc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0) };
  let hbmp = match created {
    Ok(h) if !bits.is_null() => h,
    _ => {
      // SAFETY: mem_dc is a valid DC we created. DeleteDC only fails on a
      // handle that isn't a live DC, which this is
      let _ = unsafe { DeleteDC(mem_dc) };
      bail!("CreateDIBSection failed");
    }
  };

  // SAFETY: hbmp and mem_dc are live handles created above
  let old = unsafe { SelectObject(mem_dc, HGDIOBJ(hbmp.0)) };
  // SAFETY: hwnd is a live window and mem_dc has the DIB selected as its target
  let ok = unsafe { PrintWindow(hwnd, mem_dc, PRINT_WINDOW_FLAGS(PW_RENDERFULLCONTENT)) };
  // GDI may batch the drawing, and the DIB bits are only current after a flush
  // SAFETY: no preconditions
  if !unsafe { GdiFlush() }.as_bool() {
    tracing::warn!("GdiFlush failed, the window capture may be incomplete");
  }

  let picture = if ok.as_bool() {
    // SAFETY: bits is the non-null pixel memory of the ww x wh DIB, and
    // frame_crop keeps the crop inside it
    Ok(unsafe { crop_bgra_to_rgba(bits.cast::<u8>(), ww, &frame_crop(&wr, &fb)) })
  } else {
    Err(anyhow::anyhow!("PrintWindow returned false"))
  };

  // SAFETY: restore the DC and free the objects we created. both deletes
  // only fail on a handle that isn't a live GDI object, which these are
  unsafe {
    SelectObject(mem_dc, old);
    let _ = DeleteObject(HGDIOBJ(hbmp.0));
    let _ = DeleteDC(mem_dc);
  }
  picture
}

/// a crop of the window bitmap, in pixels from its top-left
#[derive(Debug, PartialEq, Eq)]
struct Crop {
  x: i32,
  y: i32,
  w: i32,
  h: i32,
}

/// returns the visible frame `fb` as a crop of the PrintWindow bitmap
///
/// the bitmap is the one PrintWindow drew for the window rect `wr`. the two
/// rects come from different apis and can disagree (a minimized window, a
/// process that isn't per-monitor-v2 aware), so the crop is their
/// intersection, or the whole bitmap when they don't overlap
fn frame_crop(wr: &RECT, fb: &RECT) -> Crop {
  let left = fb.left.max(wr.left);
  let top = fb.top.max(wr.top);
  let right = fb.right.min(wr.right);
  let bottom = fb.bottom.min(wr.bottom);
  if right <= left || bottom <= top {
    return Crop {
      x: 0,
      y: 0,
      w: wr.right - wr.left,
      h: wr.bottom - wr.top,
    };
  }
  Crop {
    x: left - wr.left,
    y: top - wr.top,
    w: right - left,
    h: bottom - top,
  }
}

/// copies `crop` out of the window bitmap as packed opaque RGBA
///
/// reorders BGRA to RGBA. `crop` lies within the `win_w`-wide bitmap, as
/// [`frame_crop`] guarantees
///
/// `src` must point at a top-down bitmap of at least `crop.y + crop.h` rows
/// of `win_w * 4` bytes
unsafe fn crop_bgra_to_rgba(src: *const u8, win_w: i32, crop: &Crop) -> Picture {
  let (win_w, ox, oy, fw, fh) = (
    win_w as usize,
    crop.x as usize,
    crop.y as usize,
    crop.w as usize,
    crop.h as usize,
  );
  let stride = win_w * 4;
  let out_row = fw * 4;
  let mut rgba = vec![0u8; out_row * fh];
  for y in 0..fh {
    // SAFETY: the caller guarantees crop.y + crop.h rows of `stride` bytes,
    // and the crop lies within each row
    let s = unsafe { std::slice::from_raw_parts(src.add((oy + y) * stride + ox * 4), out_row) };
    let d = &mut rgba[y * out_row..(y + 1) * out_row];
    for (sp, dp) in s.as_chunks::<4>().0.iter().zip(d.as_chunks_mut::<4>().0) {
      dp[0] = sp[2];
      dp[1] = sp[1];
      dp[2] = sp[0];
      dp[3] = 0xff;
    }
  }
  Picture {
    rgba,
    width: fw as u32,
    height: fh as u32,
  }
}

fn window_rect(hwnd: HWND) -> Result<RECT> {
  let mut r = RECT::default();
  // SAFETY: r is a valid RECT out-param
  unsafe { GetWindowRect(hwnd, &mut r) }.context("GetWindowRect")?;
  Ok(r)
}

fn frame_bounds(hwnd: HWND) -> Option<RECT> {
  let mut r = RECT::default();
  // SAFETY: r is a valid RECT out-param, cbAttribute matches its size
  let hr = unsafe {
    DwmGetWindowAttribute(
      hwnd,
      DWMWA_EXTENDED_FRAME_BOUNDS,
      std::ptr::from_mut(&mut r).cast(),
      size_of::<RECT>() as u32,
    )
  };
  hr.is_ok().then_some(r)
}

#[cfg(test)]
mod tests {
  use windows::Win32::Foundation::RECT;

  use super::{Crop, frame_crop};

  const fn rect(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
    RECT {
      left,
      top,
      right,
      bottom,
    }
  }

  #[test]
  fn frame_crop_trims_the_shadow() {
    let crop = frame_crop(&rect(100, 100, 520, 420), &rect(110, 100, 510, 410));
    assert_eq!(
      crop,
      Crop {
        x: 10,
        y: 0,
        w: 400,
        h: 310
      }
    );
  }

  #[test]
  fn frame_crop_falls_back_to_the_window_when_bounds_miss_it() {
    // a minimized window's rect sits at -32000 while dwm reports elsewhere
    let crop = frame_crop(&rect(-32000, -32000, -31840, -31972), &rect(0, 0, 160, 28));
    assert_eq!(
      crop,
      Crop {
        x: 0,
        y: 0,
        w: 160,
        h: 28
      }
    );
  }

  #[test]
  fn frame_crop_clips_bounds_past_the_window() {
    let crop = frame_crop(&rect(0, 0, 100, 100), &rect(50, -20, 150, 80));
    assert_eq!(
      crop,
      Crop {
        x: 50,
        y: 0,
        w: 50,
        h: 80
      }
    );
  }
}
