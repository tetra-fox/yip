//! cursor compositing for screenshots
//!
//! optional. DXGI Desktop Duplication omits the OS cursor, so with `--cursor`
//! the current cursor is drawn onto the monitor it sits over. GetCursorInfo
//! gives the live position + handle, which is reliable for a single grab
//! (unlike the frame-tied DDA pointer info), and DrawIconEx renders every
//! cursor format (monochrome, color, masked) alpha-blended over the captured
//! pixels

use windows::Win32::Graphics::Gdi::{
  BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS,
  DeleteDC, DeleteObject, GdiFlush, HGDIOBJ, SelectObject,
};
use windows::Win32::UI::WindowsAndMessaging::{
  CURSOR_SHOWING, CURSORINFO, DI_NORMAL, DrawIconEx, GetCursorInfo, GetIconInfo, HICON, ICONINFO,
};

use crate::OutputInfo;
use crate::Picture;

/// draws the OS cursor into `pic` when it sits over `info`'s monitor
///
/// no-op when the cursor is hidden or over another monitor. windows keeps
/// logical == physical (per-monitor-v2 dpi), so the monitor origin is
/// `logical_x/y` and one capture-buffer pixel is one virtual-desktop pixel
pub(super) fn composite(pic: &mut Picture, info: &OutputInfo) {
  let mut ci = CURSORINFO {
    cbSize: size_of::<CURSORINFO>() as u32,
    ..Default::default()
  };
  // SAFETY: ci is a valid out-param with cbSize set
  if let Err(e) = unsafe { GetCursorInfo(&mut ci) } {
    tracing::warn!("GetCursorInfo failed, the screenshot has no cursor: {e}");
    return;
  }
  if ci.flags.0 & CURSOR_SHOWING.0 == 0 || ci.hCursor.is_invalid() {
    tracing::debug!("cursor hidden, nothing to draw");
    return;
  }

  let (w, h) = (pic.width as i32, pic.height as i32);
  // cursor position in this monitor's capture-buffer pixels
  let rel_x = ci.ptScreenPos.x - info.logical_x;
  let rel_y = ci.ptScreenPos.y - info.logical_y;
  // reject cursors well outside this monitor. a cursor straddling the edge
  // still draws its visible part, so keep a cursor-sized margin
  const MARGIN: i32 = 128;
  if rel_x < -MARGIN || rel_y < -MARGIN || rel_x >= w + MARGIN || rel_y >= h + MARGIN {
    tracing::trace!(monitor = ?info.name, "cursor not over this monitor");
    return;
  }
  tracing::debug!(monitor = ?info.name, x = rel_x, y = rel_y, "drawing the cursor");

  // DrawIconEx positions the icon's top-left, and the cursor's hotspot sits
  // at the reported position, so offset back by it. GetIconInfo also
  // allocates the mask/color bitmaps, freed right after
  let mut ii = ICONINFO::default();
  // SAFETY: hCursor is live and ii is a valid out-param
  if let Err(e) = unsafe { GetIconInfo(HICON(ci.hCursor.0), &mut ii) } {
    tracing::warn!("GetIconInfo failed, the screenshot has no cursor: {e}");
    return;
  }
  let draw_x = rel_x - ii.xHotspot as i32;
  let draw_y = rel_y - ii.yHotspot as i32;
  // SAFETY: these bitmaps came from GetIconInfo and are ours to free. a
  // monochrome cursor has no color bitmap. DeleteObject only fails on a
  // handle that isn't a live GDI object, which these are
  unsafe {
    let _ = DeleteObject(HGDIOBJ(ii.hbmMask.0));
    if !ii.hbmColor.is_invalid() {
      let _ = DeleteObject(HGDIOBJ(ii.hbmColor.0));
    }
  }

  // DrawIconEx needs a GDI DC holding the background to blend over, so
  // round-trip the capture through a DIB
  // SAFETY: None yields a screen-compatible memory DC
  let dc = unsafe { CreateCompatibleDC(None) };
  if dc.0.is_null() {
    tracing::warn!("CreateCompatibleDC failed, the screenshot has no cursor");
    return;
  }
  let bmi = BITMAPINFO {
    bmiHeader: BITMAPINFOHEADER {
      biSize: size_of::<BITMAPINFOHEADER>() as u32,
      biWidth: w,
      // negative height selects top-down rows, matching our rgba layout
      biHeight: -h,
      biPlanes: 1,
      biBitCount: 32,
      biCompression: BI_RGB.0,
      ..Default::default()
    },
    ..Default::default()
  };
  let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
  // SAFETY: bmi describes a valid top-down 32bpp DIB, and bits receives the
  // pixel pointer owned by the returned bitmap
  let hbmp = match unsafe { CreateDIBSection(Some(dc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0) } {
    Ok(h) if !bits.is_null() => Some(h),
    Ok(_) => {
      tracing::warn!("CreateDIBSection gave no pixel memory, the screenshot has no cursor");
      None
    }
    Err(e) => {
      tracing::warn!("CreateDIBSection failed, the screenshot has no cursor: {e}");
      None
    }
  };
  let Some(hbmp) = hbmp else {
    // SAFETY: dc is a DC we created. DeleteDC only fails on a handle that
    // isn't a live DC, which this is
    let _ = unsafe { DeleteDC(dc) };
    return;
  };
  // SAFETY: hbmp and dc are live handles created above
  let old = unsafe { SelectObject(dc, HGDIOBJ(hbmp.0)) };

  let dib_len = (w * h * 4) as usize;
  // SAFETY: bits is non-null and the DIB holds w*h*4 bytes of top-down
  // pixels. no GDI call runs while this slice lives
  let dib = unsafe { std::slice::from_raw_parts_mut(bits.cast::<u8>(), dib_len) };
  // load the capture into the DIB, reordering our RGBA to the DIB's BGRA.
  // the fourth byte of a BI_RGB DIB is reserved and GDI doesn't keep it
  for (d, s) in dib
    .as_chunks_mut::<4>()
    .0
    .iter_mut()
    .zip(pic.rgba.as_chunks::<4>().0)
  {
    d[0] = s[2];
    d[1] = s[1];
    d[2] = s[0];
  }
  // SAFETY: dc has the DIB selected and hCursor is a live cursor. 0 sizes
  // draw the cursor at its native dimensions
  let drawn = unsafe {
    DrawIconEx(
      dc,
      draw_x,
      draw_y,
      HICON(ci.hCursor.0),
      0,
      0,
      0,
      None,
      DI_NORMAL,
    )
  };
  if let Err(e) = drawn {
    tracing::warn!("DrawIconEx failed, the screenshot has no cursor: {e}");
  }
  // GDI may batch DrawIconEx, and the DIB bits are only current after a flush
  // SAFETY: no preconditions
  if !unsafe { GdiFlush() }.as_bool() {
    tracing::warn!("GdiFlush failed, the screenshot cursor may be incomplete");
  }
  // SAFETY: bits is non-null and the DIB holds w*h*4 bytes of top-down
  // pixels. GDI finished writing them at the flush above and no GDI call
  // runs while this slice lives
  let dib = unsafe { std::slice::from_raw_parts(bits.cast::<u8>(), dib_len) };
  // read the composited pixels back, reordering BGRA to our RGBA. the
  // reserved byte comes back zeroed wherever DrawIconEx blitted, and every
  // capture is opaque anyway
  for (s, d) in dib
    .as_chunks::<4>()
    .0
    .iter()
    .zip(pic.rgba.as_chunks_mut::<4>().0)
  {
    d[0] = s[2];
    d[1] = s[1];
    d[2] = s[0];
    d[3] = 0xff;
  }

  // SAFETY: restore the DC and free what we created. both deletes only
  // fail on a handle that isn't a live GDI object, which these are
  unsafe {
    SelectObject(dc, old);
    let _ = DeleteObject(HGDIOBJ(hbmp.0));
    let _ = DeleteDC(dc);
  }
}
