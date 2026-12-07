//! desktop capture via DXGI Desktop Duplication
//!
//! unlike Windows.Graphics.Capture it draws no on-screen security border.
//! capture takes whole monitors and the shared stitch path crops, so DDA's
//! monitor-only scope costs nothing
//!
//! DDA leaves the OS cursor out of the frame. screenshots taken with
//! `--cursor` get it drawn on by `cursor.rs`, and recordings go without it

use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
use windows::Win32::Graphics::Direct3D11::{
  D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ,
  D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
  D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{
  DXGI_MODE_ROTATION, DXGI_MODE_ROTATION_ROTATE90, DXGI_MODE_ROTATION_ROTATE180,
  DXGI_MODE_ROTATION_ROTATE270,
};
use windows::Win32::Graphics::Dxgi::{
  CreateDXGIFactory1, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO, IDXGIAdapter1,
  IDXGIFactory1, IDXGIOutput1, IDXGIResource,
};
use windows::core::Interface;

use crate::Picture;

mod stream;

pub use stream::DuplicationStream;

/// how long to wait for the desktop's first present before giving up
///
/// the present lands in the duplication surface. a live desktop presents
/// within a frame or two. a perfectly static one may not present at all
const FRAME_DEADLINE: Duration = Duration::from_secs(2);

/// per-monitor duplication targets for one capture batch
///
/// built once and reused across the batch. one d3d11 device per adapter,
/// shared by that adapter's outputs
pub(super) struct Duplicator {
  monitors: Vec<MonitorTarget>,
}

struct MonitorTarget {
  /// HMONITOR address, matches `OutputInfo::id`
  hmonitor: u64,
  device: ID3D11Device,
  context: ID3D11DeviceContext,
  output: IDXGIOutput1,
}

impl Duplicator {
  pub(super) fn new() -> Result<Self> {
    // SAFETY: no preconditions. the factory comes back as an owned interface
    let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1() }.context("CreateDXGIFactory1")?;
    let mut monitors = Vec::new();
    for ai in 0u32.. {
      // SAFETY: factory is live, and an index past the last adapter returns
      // DXGI_ERROR_NOT_FOUND, which ends the walk
      let Ok(adapter) = (unsafe { factory.EnumAdapters1(ai) }) else {
        break;
      };
      // collect this adapter's attached outputs before creating a device.
      // most adapters DXGI reports own no monitor: WARP, plus the
      // duplicate entries a multi-monitor nvidia driver emits for the one
      // physical gpu (one per display). a d3d11 device per adapter is
      // wasted work, and creating several concurrently contends with the
      // wgpu prewarm's d3d12 adapter probing on the same driver, so skip
      // adapters that own no output
      let mut outs: Vec<(u64, IDXGIOutput1)> = Vec::new();
      for oi in 0u32.. {
        // SAFETY: adapter is live, and an index past the last output returns
        // DXGI_ERROR_NOT_FOUND, which ends the walk
        let Ok(output) = (unsafe { adapter.EnumOutputs(oi) }) else {
          break;
        };
        let Ok(output1) = output.cast::<IDXGIOutput1>() else {
          continue;
        };
        // SAFETY: output1 is a live output
        let Ok(desc) = (unsafe { output1.GetDesc() }) else {
          continue;
        };
        if !desc.AttachedToDesktop.as_bool() {
          continue;
        }
        outs.push((desc.Monitor.0 as usize as u64, output1));
      }
      if outs.is_empty() {
        tracing::trace!(adapter = ai, "skipping adapter without desktop outputs");
        continue;
      }
      let (device, context) = match create_device(&adapter) {
        Ok(dc) => dc,
        Err(e) => {
          tracing::debug!(
            adapter = ai,
            "skipping adapter, d3d11 device creation failed: {e}"
          );
          continue;
        }
      };
      tracing::debug!(adapter = ai, outputs = outs.len(), "d3d11 device created");
      for (hmonitor, output) in outs {
        monitors.push(MonitorTarget {
          hmonitor,
          device: device.clone(),
          context: context.clone(),
          output,
        });
      }
    }
    if monitors.is_empty() {
      bail!("no attached DXGI desktop outputs found");
    }
    Ok(Self { monitors })
  }

  #[tracing::instrument(
    level = "debug",
    name = "dda_capture",
    skip_all,
    fields(monitor_id = format_args!("{monitor_id:#x}"))
  )]
  pub(super) fn capture(&self, monitor_id: u64) -> Result<Picture> {
    let t = &self.monitors[self.position(monitor_id)?];
    capture_output(&t.device, &t.context, &t.output)
  }

  /// takes the target of the monitor whose HMONITOR id is `monitor_id`
  fn into_target(mut self, monitor_id: u64) -> Result<MonitorTarget> {
    let i = self.position(monitor_id)?;
    Ok(self.monitors.swap_remove(i))
  }

  /// returns the index of the monitor whose HMONITOR id is `monitor_id`
  fn position(&self, monitor_id: u64) -> Result<usize> {
    self
      .monitors
      .iter()
      .position(|m| m.hmonitor == monitor_id)
      .with_context(|| format!("monitor {monitor_id:#x} is not among the DXGI outputs"))
  }
}

fn create_device(adapter: &IDXGIAdapter1) -> Result<(ID3D11Device, ID3D11DeviceContext)> {
  let mut device = None;
  let mut context = None;
  // a specific adapter requires D3D_DRIVER_TYPE_UNKNOWN. BGRA support keeps
  // the device compatible with the desktop's B8G8R8A8 format.
  // SAFETY: out-params are owned locals
  unsafe {
    D3D11CreateDevice(
      adapter,
      D3D_DRIVER_TYPE_UNKNOWN,
      HMODULE::default(),
      D3D11_CREATE_DEVICE_BGRA_SUPPORT,
      None,
      D3D11_SDK_VERSION,
      Some(&mut device),
      None,
      Some(&mut context),
    )
  }?;
  Ok((
    device.context("D3D11CreateDevice returned no device")?,
    context.context("D3D11CreateDevice returned no context")?,
  ))
}

fn capture_output(
  device: &ID3D11Device,
  context: &ID3D11DeviceContext,
  output: &IDXGIOutput1,
) -> Result<Picture> {
  // SAFETY: device is a live d3d11 device on this output's adapter
  let dupl = unsafe { output.DuplicateOutput(device) }.context("DuplicateOutput")?;
  // SAFETY: dupl is live
  let rotation = unsafe { dupl.GetDesc() }.Rotation;

  // the surface right after DuplicateOutput is blank: DWM has not composited
  // the desktop into it yet, and that first (empty) frame is immediately
  // "available", so a plain acquire grabs black. skip priming frames and
  // wait for one that reports a real present
  let deadline = Instant::now() + FRAME_DEADLINE;
  let mut priming = 0u32;
  let source: ID3D11Texture2D = loop {
    if Instant::now() >= deadline {
      bail!("duplication never presented a desktop frame");
    }
    let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
    let mut resource: Option<IDXGIResource> = None;
    // SAFETY: info and resource are valid out-params
    match unsafe { dupl.AcquireNextFrame(200, &mut info, &mut resource) } {
      Ok(()) if info.LastPresentTime != 0 => {
        break resource
          .take()
          .context("AcquireNextFrame returned no resource")?
          .cast()
          .context("frame resource is not a d3d11 texture")?;
      }
      Ok(()) => {
        // priming frame, no desktop content yet: release and retry
        priming += 1;
        drop(resource);
        // SAFETY: pairs the successful AcquireNextFrame
        unsafe { dupl.ReleaseFrame() }.context("ReleaseFrame")?;
      }
      // no present yet, the deadline check at the top decides
      Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => {}
      Err(e) => return Err(e).context("AcquireNextFrame"),
    }
  };

  tracing::trace!(priming, ?rotation, "duplication presented a desktop frame");
  let mut readback = Readback::new(device.clone(), context.clone());
  let picture = readback.copy(&source).and_then(|()| readback.map(rotation));
  // SAFETY: pairs the successful AcquireNextFrame that produced `source`
  let released = unsafe { dupl.ReleaseFrame() };
  // the duplication drops right after, which frees the frame anyway, so a
  // failed release only matters for the log
  if let Err(e) = released {
    tracing::debug!("ReleaseFrame after a screenshot: {e}");
  }
  let (width, height) = picture?;
  Ok(Picture {
    rgba: readback.into_rgba(),
    width,
    height,
  })
}

/// cpu readback of duplicated frames as packed opaque rgba
///
/// the staging texture and buffers are kept across frames, so a stream reads
/// back without allocating per frame
struct Readback {
  device: ID3D11Device,
  context: ID3D11DeviceContext,
  /// cpu-readable copy target, made at the size and format of the frames
  staging: Option<ID3D11Texture2D>,
  /// the unrotated surface as rgba, turned into `rgba` on a rotated output
  unrotated: Vec<u8>,
  /// tightly packed rgba in the desktop's orientation
  rgba: Vec<u8>,
}

impl Readback {
  /// makes a readback for frames duplicated through `device`
  const fn new(device: ID3D11Device, context: ID3D11DeviceContext) -> Self {
    Self {
      device,
      context,
      staging: None,
      unrotated: Vec::new(),
      rgba: Vec::new(),
    }
  }

  /// makes a readback that starts on an all-zero `width`x`height` frame
  ///
  /// the zeros stay until the first map
  fn blank(device: ID3D11Device, context: ID3D11DeviceContext, width: u32, height: u32) -> Self {
    Self {
      rgba: vec![0; width as usize * height as usize * 4],
      ..Self::new(device, context)
    }
  }

  /// copies `source` into the staging texture on the gpu
  ///
  /// makes the staging texture on the first copy, and again when `source`
  /// differs from it in size or format
  fn copy(&mut self, source: &ID3D11Texture2D) -> Result<()> {
    let desc = texture_desc(source);
    let staging = match self.staging.take() {
      Some(staging) if fits(&texture_desc(&staging), &desc) => staging,
      _ => self.create_staging(desc)?,
    };
    // SAFETY: both textures are on self.device, and staging has source's
    // size and format
    unsafe { self.context.CopyResource(&staging, source) };
    self.staging = Some(staging);
    Ok(())
  }

  /// makes a cpu-readable texture shaped like `desc`
  fn create_staging(&self, mut desc: D3D11_TEXTURE2D_DESC) -> Result<ID3D11Texture2D> {
    desc.Usage = D3D11_USAGE_STAGING;
    // these desc fields are plain u32 and the flag constants are typed newtypes
    desc.BindFlags = 0;
    desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
    desc.MiscFlags = 0;
    let mut staging: Option<ID3D11Texture2D> = None;
    // SAFETY: desc describes a staging texture, and staging is an owned
    // out-param
    unsafe { self.device.CreateTexture2D(&desc, None, Some(&mut staging)) }
      .context("create staging texture")?;
    staging.context("CreateTexture2D returned no texture")
  }

  /// maps the copied frame into `rgba`, turned by the output's `rotation`
  ///
  /// returns the frame's size in the desktop's orientation
  fn map(&mut self, rotation: DXGI_MODE_ROTATION) -> Result<(u32, u32)> {
    let staging = self.staging.as_ref().context("no frame copied to map")?;
    let desc = texture_desc(staging);
    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    // SAFETY: staging is cpu-readable, and mapped receives the pointer and
    // row pitch
    unsafe {
      self
        .context
        .Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
    }
    .context("map staging texture")?;
    let rotated = is_rotated(rotation);
    // SAFETY: mapped.pData is the mapped staging texture, desc.Height rows of
    // RowPitch bytes
    unsafe {
      bgra_to_rgba_into(
        mapped.pData as *const u8,
        desc.Width as usize,
        desc.Height as usize,
        mapped.RowPitch as usize,
        if rotated {
          &mut self.unrotated
        } else {
          &mut self.rgba
        },
      );
    }
    // SAFETY: pairs the successful Map above
    unsafe { self.context.Unmap(staging, 0) };
    if rotated {
      rotate_rgba(
        &self.unrotated,
        desc.Width,
        desc.Height,
        rotation,
        &mut self.rgba,
      );
    }
    Ok(rotated_size(desc.Width, desc.Height, rotation))
  }

  /// returns the last mapped frame
  fn rgba(&self) -> &[u8] {
    &self.rgba
  }

  /// takes the last mapped frame
  fn into_rgba(self) -> Vec<u8> {
    self.rgba
  }
}

/// returns `texture`'s description
fn texture_desc(texture: &ID3D11Texture2D) -> D3D11_TEXTURE2D_DESC {
  let mut desc = D3D11_TEXTURE2D_DESC::default();
  // SAFETY: texture is live and desc is a valid out-param
  unsafe { texture.GetDesc(&mut desc) };
  desc
}

/// checks whether a staging texture shaped like `staging` can take `source`
fn fits(staging: &D3D11_TEXTURE2D_DESC, source: &D3D11_TEXTURE2D_DESC) -> bool {
  (staging.Width, staging.Height, staging.Format) == (source.Width, source.Height, source.Format)
}

/// checks whether the desktop shows the duplicated surface turned
const fn is_rotated(rotation: DXGI_MODE_ROTATION) -> bool {
  matches!(
    rotation,
    DXGI_MODE_ROTATION_ROTATE90 | DXGI_MODE_ROTATION_ROTATE180 | DXGI_MODE_ROTATION_ROTATE270
  )
}

/// returns a `width`x`height` duplicated surface's size, desktop-oriented
const fn rotated_size(width: u32, height: u32, rotation: DXGI_MODE_ROTATION) -> (u32, u32) {
  match rotation {
    DXGI_MODE_ROTATION_ROTATE90 | DXGI_MODE_ROTATION_ROTATE270 => (height, width),
    _ => (width, height),
  }
}

/// turns packed rgba of a duplicated surface to the desktop's orientation
///
/// the source is the unrotated `width`x`height` surface. the result goes into
/// `dst` (resized to fit). the mapping is the one microsoft's
/// DesktopDuplication sample uses for each rotation
fn rotate_rgba(
  src: &[u8],
  width: u32,
  height: u32,
  rotation: DXGI_MODE_ROTATION,
  dst: &mut Vec<u8>,
) {
  use rayon::prelude::*;
  let (sw, sh) = (width as usize, height as usize);
  let dw = rotated_size(width, height, rotation).0 as usize;
  dst.resize(src.len(), 0);
  let src: &[u32] = bytemuck::cast_slice(src);
  let out: &mut [u32] = bytemuck::cast_slice_mut(dst.as_mut_slice());
  out.par_chunks_mut(dw).enumerate().for_each(|(dy, row)| {
    for (dx, p) in row.iter_mut().enumerate() {
      let (sx, sy) = match rotation {
        DXGI_MODE_ROTATION_ROTATE90 => (dy, sh - 1 - dx),
        DXGI_MODE_ROTATION_ROTATE180 => (sw - 1 - dx, sh - 1 - dy),
        DXGI_MODE_ROTATION_ROTATE270 => (sw - 1 - dy, dx),
        _ => (dx, dy),
      };
      *p = src[sy * sw + sx];
    }
  });
}

/// reorders a mapped BGRA staging texture into packed opaque RGBA
///
/// the row pitch may exceed width*4. the output is tightly packed, into the
/// caller's buffer (resized to fit). screenshots and recordings are opaque, so
/// alpha is forced 0xff
///
/// `src` must point at `height` rows of `row_pitch` bytes, with
/// `row_pitch >= width * 4`
unsafe fn bgra_to_rgba_into(
  src: *const u8,
  width: usize,
  height: usize,
  row_pitch: usize,
  dst: &mut Vec<u8>,
) {
  use rayon::prelude::*;
  let row_bytes = width * 4;
  dst.resize(row_bytes * height, 0);
  // reading mapped memory with the small strided accesses a per-pixel
  // reorder wants is ~10x slower than a streaming copy. a per-row
  // copy_nonoverlapping reads it at full memory bandwidth
  for y in 0..height {
    // SAFETY: the caller guarantees `height` rows of `row_pitch` bytes at
    // src, and dst was resized to height * row_bytes above
    unsafe {
      std::ptr::copy_nonoverlapping(
        src.add(y * row_pitch),
        dst.as_mut_ptr().add(y * row_bytes),
        row_bytes,
      );
    }
  }
  // reorder BGRA -> RGBA in place on the now-cached buffer, forcing opaque
  // alpha. operate on u32 pixels with word-wide ALU ops, which the compiler
  // vectorizes. the equivalent per-byte swap stays scalar and costs ~30 ms
  // for a 4k frame vs ~2 ms this way. little-endian only, which windows is
  let pixels: &mut [u32] = bytemuck::cast_slice_mut(dst.as_mut_slice());
  pixels.par_chunks_mut(width).for_each(|row| {
    for p in row {
      let v = *p;
      // memory [B,G,R,A] is 0xAARRGGBB, and [R,G,B,A] is 0xFFBBGGRR
      *p = ((v >> 16) & 0xFF) | (v & 0x0000_FF00) | ((v & 0xFF) << 16) | 0xFF00_0000;
    }
  });
}

#[cfg(test)]
mod tests {
  use super::{
    DXGI_MODE_ROTATION, DXGI_MODE_ROTATION_ROTATE90, DXGI_MODE_ROTATION_ROTATE180,
    DXGI_MODE_ROTATION_ROTATE270, rotate_rgba,
  };

  /// returns a 3x2 surface, pixels numbered 0..6 in reading order, turned
  fn turned(rotation: DXGI_MODE_ROTATION) -> Vec<u32> {
    let src: Vec<u8> = (0u32..6).flat_map(u32::to_le_bytes).collect();
    let mut dst = Vec::new();
    rotate_rgba(&src, 3, 2, rotation, &mut dst);
    dst
      .as_chunks::<4>()
      .0
      .iter()
      .map(|p| u32::from_le_bytes(*p))
      .collect()
  }

  // surface   rotate90   rotate180   rotate270
  // 0 1 2     3 0        5 4 3       2 5
  // 3 4 5     4 1        2 1 0       1 4
  //           5 2                    0 3
  #[test]
  fn rotate_rgba_turns_the_surface_upright() {
    assert_eq!(turned(DXGI_MODE_ROTATION_ROTATE90), [3, 0, 4, 1, 5, 2]);
    assert_eq!(turned(DXGI_MODE_ROTATION_ROTATE180), [5, 4, 3, 2, 1, 0]);
    assert_eq!(turned(DXGI_MODE_ROTATION_ROTATE270), [2, 5, 1, 4, 0, 3]);
  }
}
