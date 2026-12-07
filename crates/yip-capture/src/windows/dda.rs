//! desktop capture via DXGI Desktop Duplication
//!
//! unlike Windows.Graphics.Capture it draws no on-screen security border.
//! capture takes whole monitors and the shared stitch path crops, so DDA's
//! monitor-only scope costs nothing.
//!
//! DDA leaves the OS cursor out of the frame. screenshots taken with
//! `--cursor` get it drawn on by `cursor.rs`, and recordings go without it

use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use windows::Win32::Foundation::{E_ACCESSDENIED, HMODULE};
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
  CreateDXGIFactory1, DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_NOT_CURRENTLY_AVAILABLE,
  DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO, IDXGIAdapter1, IDXGIFactory1, IDXGIOutput1,
  IDXGIOutputDuplication, IDXGIResource,
};
use windows::Win32::Graphics::Gdi::{DEVMODEW, ENUM_CURRENT_SETTINGS, EnumDisplaySettingsW};
use windows::core::Interface;
use windows::core::PCWSTR;

use crate::Picture;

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
    let mut ai = 0u32;
    // SAFETY: factory is live, and an index past the last adapter returns
    // DXGI_ERROR_NOT_FOUND, which ends the walk
    while let Ok(adapter) = unsafe { factory.EnumAdapters1(ai) } {
      ai += 1;
      // collect this adapter's attached outputs before creating a device.
      // most adapters DXGI reports own no monitor: WARP, plus the
      // duplicate entries a multi-monitor nvidia driver emits for the one
      // physical gpu (one per display). a d3d11 device per adapter is
      // wasted work, and creating several concurrently contends with the
      // wgpu prewarm's d3d12 adapter probing on the same driver, so skip
      // adapters that own no output
      let mut outs: Vec<(u64, IDXGIOutput1)> = Vec::new();
      let mut oi = 0u32;
      // SAFETY: adapter is live, and an index past the last output returns
      // DXGI_ERROR_NOT_FOUND, which ends the walk
      while let Ok(output) = unsafe { adapter.EnumOutputs(oi) } {
        oi += 1;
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
        tracing::trace!(adapter = ai - 1, "skipping adapter without desktop outputs");
        continue;
      }
      let (device, context) = match create_device(&adapter) {
        Ok(dc) => dc,
        Err(e) => {
          tracing::debug!("skipping adapter {ai}: {e}");
          continue;
        }
      };
      tracing::debug!(
        adapter = ai - 1,
        outputs = outs.len(),
        "d3d11 device created"
      );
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
    let t = self
      .monitors
      .iter()
      .find(|m| m.hmonitor == monitor_id)
      .context("requested monitor is not among the DXGI outputs")?;
    capture_output(&t.device, &t.context, &t.output)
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
  let picture = read_texture(device, context, &source, rotation);
  // SAFETY: pairs the successful AcquireNextFrame that produced `source`
  let released = unsafe { dupl.ReleaseFrame() };
  // the duplication drops right after, which frees the frame anyway, so a
  // failed release only matters for the log
  if let Err(e) = released {
    tracing::debug!("ReleaseFrame after a screenshot: {e}");
  }
  picture
}

/// reads a gpu texture back as packed opaque RGBA
///
/// copies the texture into a cpu-readable staging texture, maps it, and
/// reorders BGRA rows to RGBA, turned by the output's `rotation`
fn read_texture(
  device: &ID3D11Device,
  context: &ID3D11DeviceContext,
  source: &ID3D11Texture2D,
  rotation: DXGI_MODE_ROTATION,
) -> Result<Picture> {
  let mut desc = D3D11_TEXTURE2D_DESC::default();
  // SAFETY: source is a valid texture and desc is a valid out-param
  unsafe { source.GetDesc(&mut desc) };
  desc.Usage = D3D11_USAGE_STAGING;
  // these desc fields are plain u32 and the flag constants are typed newtypes
  desc.BindFlags = 0;
  desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
  desc.MiscFlags = 0;

  let mut staging: Option<ID3D11Texture2D> = None;
  // SAFETY: desc describes a staging copy of source, and staging is an owned
  // out-param
  unsafe { device.CreateTexture2D(&desc, None, Some(&mut staging)) }
    .context("create staging texture")?;
  let staging = staging.context("CreateTexture2D returned no texture")?;

  // SAFETY: staging and source are same-size textures
  unsafe { context.CopyResource(&staging, source) };

  let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
  // SAFETY: staging is cpu-readable, and mapped receives the pointer and row
  // pitch
  unsafe { context.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped)) }
    .context("map staging texture")?;

  // SAFETY: mapped.pData is the mapped staging texture, desc.Height rows of
  // RowPitch bytes
  let rgba = unsafe {
    bgra_to_rgba(
      mapped.pData as *const u8,
      desc.Width as usize,
      desc.Height as usize,
      mapped.RowPitch as usize,
    )
  };

  // SAFETY: pairs the successful Map above
  unsafe { context.Unmap(&staging, 0) };

  let rgba = if is_rotated(rotation) {
    let mut turned = Vec::new();
    rotate_rgba(&rgba, desc.Width, desc.Height, rotation, &mut turned);
    turned
  } else {
    rgba
  };
  let (width, height) = rotated_size(desc.Width, desc.Height, rotation);
  Ok(Picture {
    rgba,
    width,
    height,
  })
}

/// a live duplication of one monitor for recording
///
/// the duplication interface, staging texture and rgba buffers are kept and
/// reused across frames, so a recording allocates nothing per frame. the
/// recording loop drives it through yip-rec's `FrameSource`
pub struct DuplicationStream {
  device: ID3D11Device,
  context: ID3D11DeviceContext,
  /// the output, kept to duplicate it again after an access loss
  ///
  /// DXGI_ERROR_ACCESS_LOST comes from a mode change, a fullscreen app taking
  /// exclusive control, or the secure desktop
  output: IDXGIOutput1,
  /// `None` from an access loss until the output can be duplicated again
  dupl: Option<IDXGIOutputDuplication>,
  /// how the output is rotated. the duplicated surface comes unrotated
  rotation: DXGI_MODE_ROTATION,
  /// reused cpu-readable copy target, made on each duplication's first frame
  staging: Option<ID3D11Texture2D>,
  /// the recorded size in the desktop's orientation
  ///
  /// fixed for the stream since the encoder opens at it
  width: u32,
  height: u32,
  refresh_hz: u32,
  /// reused tightly-packed rgba, the buffer the encoder reads
  rgba: Vec<u8>,
  /// the unrotated surface as rgba, turned into `rgba` on a rotated output
  unrotated: Vec<u8>,
}

/// what one acquire on the duplication came to
enum Pump {
  /// a desktop present, copied to the staging texture
  Frame,
  /// a pointer-only update or the blank priming frame, nothing to record
  NoPresent,
  /// no present before the timeout
  Timeout,
  /// the duplication went stale and has to be made again
  AccessLost,
}

/// pause between duplication attempts while the output is out of reach
///
/// DXGI has no event for the user desktop coming back
const REDUPLICATE_INTERVAL: Duration = Duration::from_millis(50);

impl DuplicationStream {
  /// duplicates the monitor whose HMONITOR id is `monitor_id`
  ///
  /// the id matches [`crate::OutputInfo::id`]. errors if that monitor is not
  /// among the DXGI outputs
  pub fn new(monitor_id: u64) -> Result<Self> {
    let target = Duplicator::new()?
      .monitors
      .into_iter()
      .find(|m| m.hmonitor == monitor_id)
      .context("requested monitor is not among the DXGI outputs")?;
    let MonitorTarget {
      device,
      context,
      output,
      ..
    } = target;
    // SAFETY: device is a live d3d11 device on this output's adapter
    let dupl = unsafe { output.DuplicateOutput(&device) }.context("DuplicateOutput")?;
    // SAFETY: dupl is live
    let desc = unsafe { dupl.GetDesc() };
    let (width, height) = rotated_size(desc.ModeDesc.Width, desc.ModeDesc.Height, desc.Rotation);
    let refresh_hz = output_refresh_hz(&output);
    tracing::debug!(
      monitor_id = format_args!("{monitor_id:#x}"),
      width,
      height,
      refresh_hz,
      rotation = ?desc.Rotation,
      "duplication stream opened",
    );
    Ok(Self {
      device,
      context,
      output,
      dupl: Some(dupl),
      rotation: desc.Rotation,
      staging: None,
      width,
      height,
      refresh_hz,
      rgba: vec![0u8; width as usize * height as usize * 4],
      unrotated: Vec::new(),
    })
  }

  /// returns the recorded size in physical pixels, in the desktop's orientation
  pub const fn dimensions(&self) -> (u32, u32) {
    (self.width, self.height)
  }

  /// returns the display's refresh rate in Hz, the default recording fps
  pub const fn refresh_hz(&self) -> u32 {
    self.refresh_hz
  }

  /// returns the newest converted frame as tightly packed rgba
  ///
  /// all zeros until the first `next_frame` returns true
  pub fn rgba(&self) -> &[u8] {
    &self.rgba
  }

  /// waits up to `deadline` for the next present and converts it to rgba
  ///
  /// returns true on a new frame, and false if the deadline passed without
  /// one, including while the output can't be duplicated (secure desktop,
  /// another duplication holding it). the capture producer calls this in a
  /// loop, so it returns on the first real present rather than draining every
  /// queued frame to the deadline. a display mode change to another size is
  /// an error, since the encoder can't follow it
  pub fn next_frame(&mut self, deadline: Instant) -> Result<bool> {
    loop {
      let now = Instant::now();
      if now >= deadline {
        return Ok(false);
      }
      let Some(dupl) = self.dupl.take() else {
        self.dupl = self.duplicate()?;
        if self.dupl.is_none() {
          std::thread::sleep(REDUPLICATE_INTERVAL.min(deadline - now));
        }
        continue;
      };
      let timeout_ms = u32::try_from((deadline - now).as_millis()).unwrap_or(u32::MAX);
      let pumped = self.pump(&dupl, timeout_ms);
      if !matches!(pumped, Ok(Pump::AccessLost)) {
        self.dupl = Some(dupl);
      }
      match pumped? {
        Pump::Frame => {
          self.map_staging()?;
          tracing::trace!("duplication frame converted");
          return Ok(true);
        }
        Pump::NoPresent => tracing::trace!("duplication update without a present"),
        Pump::Timeout => {
          tracing::trace!("duplication frame deadline passed");
          return Ok(false);
        }
        Pump::AccessLost => tracing::debug!("duplication access lost, re-duplicating the output"),
      }
    }
  }

  /// acquires one frame from `dupl` and copies a present to the staging texture
  ///
  /// every acquired frame is released before this returns, error or not, or
  /// the next acquire fails with DXGI_ERROR_INVALID_CALL
  fn pump(&mut self, dupl: &IDXGIOutputDuplication, timeout_ms: u32) -> Result<Pump> {
    let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
    let mut resource: Option<IDXGIResource> = None;
    // SAFETY: info and resource are valid out-params and dupl is live
    match unsafe { dupl.AcquireNextFrame(timeout_ms, &mut info, &mut resource) } {
      Ok(()) => {}
      Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => return Ok(Pump::Timeout),
      Err(e) if e.code() == DXGI_ERROR_ACCESS_LOST => return Ok(Pump::AccessLost),
      Err(e) => return Err(e).context("AcquireNextFrame"),
    }
    // LastPresentTime == 0 is a pointer-only update (or the blank priming
    // frame right after DuplicateOutput): no new desktop pixels
    let copied = if info.LastPresentTime == 0 {
      Ok(false)
    } else {
      self.copy_to_staging(resource.as_ref()).map(|()| true)
    };
    drop(resource);
    // SAFETY: pairs the successful AcquireNextFrame above
    let released = unsafe { dupl.ReleaseFrame() };
    // a failed copy wins over a failed release, it says more
    let copied = copied?;
    match released {
      Ok(()) if copied => Ok(Pump::Frame),
      Ok(()) => Ok(Pump::NoPresent),
      Err(e) if e.code() == DXGI_ERROR_ACCESS_LOST => Ok(Pump::AccessLost),
      Err(e) => Err(e).context("ReleaseFrame"),
    }
  }

  /// duplicates the output again after an access loss
  ///
  /// `None` while the secure desktop (UAC prompt, ctrl+alt+del, lock screen)
  /// or another duplication holds it
  fn duplicate(&mut self) -> Result<Option<IDXGIOutputDuplication>> {
    // SAFETY: output and device are live
    match unsafe { self.output.DuplicateOutput(&self.device) } {
      Ok(dupl) => {
        // SAFETY: dupl is live
        self.rotation = unsafe { dupl.GetDesc() }.Rotation;
        self.staging = None;
        tracing::debug!("re-duplicated the output");
        Ok(Some(dupl))
      }
      Err(e) if e.code() == E_ACCESSDENIED || e.code() == DXGI_ERROR_NOT_CURRENTLY_AVAILABLE => {
        tracing::trace!("output not available to duplicate yet: {e}");
        Ok(None)
      }
      Err(e) => Err(e).context("DuplicateOutput after access loss"),
    }
  }

  /// copies an acquired frame into the reused staging texture
  ///
  /// creates the texture on the duplication's first frame
  fn copy_to_staging(&mut self, resource: Option<&IDXGIResource>) -> Result<()> {
    let source: ID3D11Texture2D = resource
      .context("AcquireNextFrame returned no resource")?
      .cast()
      .context("frame resource is not a d3d11 texture")?;
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    // SAFETY: source is a valid texture and desc is a valid out-param
    unsafe { source.GetDesc(&mut desc) };
    let size = rotated_size(desc.Width, desc.Height, self.rotation);
    if size != (self.width, self.height) {
      bail!(
        "the display changed to {}x{} mid-recording, and the recording is {}x{}",
        size.0,
        size.1,
        self.width,
        self.height
      );
    }
    if self.staging.is_none() {
      let mut sdesc = desc;
      sdesc.Usage = D3D11_USAGE_STAGING;
      sdesc.BindFlags = 0;
      sdesc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
      sdesc.MiscFlags = 0;
      let mut staging: Option<ID3D11Texture2D> = None;
      // SAFETY: sdesc describes a staging copy of source, and staging is an
      // owned out-param
      unsafe {
        self
          .device
          .CreateTexture2D(&sdesc, None, Some(&mut staging))
      }
      .context("create staging texture")?;
      self.staging = Some(staging.context("CreateTexture2D returned no texture")?);
    }
    let staging = self.staging.as_ref().expect("staging set above");
    // SAFETY: staging and source are same-size textures on the same device.
    // staging was made from a frame of this duplication, whose surface size
    // doesn't change
    unsafe { self.context.CopyResource(staging, &source) };
    Ok(())
  }

  /// maps the staging texture into the reused rgba buffer
  ///
  /// its BGRA rows are reordered to rgba and turned to the desktop's
  /// orientation
  fn map_staging(&mut self) -> Result<()> {
    let staging = self.staging.as_ref().context("no frame to map")?;
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    // SAFETY: staging is a valid texture and desc is a valid out-param
    unsafe { staging.GetDesc(&mut desc) };
    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    // SAFETY: staging is cpu-readable, and mapped receives the pointer and
    // row pitch
    unsafe {
      self
        .context
        .Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
    }
    .context("map staging texture")?;
    let rotated = is_rotated(self.rotation);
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
        self.rotation,
        &mut self.rgba,
      );
    }
    Ok(())
  }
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

/// returns the current refresh rate of `output`'s monitor, in Hz
///
/// read from its active display mode. 60 if the query fails or reports the
/// hardware default
fn output_refresh_hz(output: &IDXGIOutput1) -> u32 {
  // SAFETY: output is a live DXGI output
  let Ok(desc) = (unsafe { output.GetDesc() }) else {
    tracing::debug!("output description unavailable, assuming 60 Hz");
    return 60;
  };
  let mut dm = DEVMODEW {
    dmSize: size_of::<DEVMODEW>() as u16,
    ..Default::default()
  };
  // SAFETY: DeviceName is the null-terminated wide device name and dm is a
  // valid out-param
  let ok = unsafe {
    EnumDisplaySettingsW(
      PCWSTR(desc.DeviceName.as_ptr()),
      ENUM_CURRENT_SETTINGS,
      &mut dm,
    )
  };
  // dmDisplayFrequency of 0 or 1 means "hardware default", read as unknown
  if ok.as_bool() && dm.dmDisplayFrequency > 1 {
    dm.dmDisplayFrequency
  } else {
    tracing::debug!(
      frequency = dm.dmDisplayFrequency,
      "display refresh rate unknown, assuming 60 Hz",
    );
    60
  }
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

/// reorders BGRA rows into a new packed RGBA buffer
///
/// allocating form of [`bgra_to_rgba_into`], for the single-shot screenshot
/// path
///
/// `src` must point at `height` rows of `row_pitch` bytes, with
/// `row_pitch >= width * 4`
unsafe fn bgra_to_rgba(src: *const u8, width: usize, height: usize, row_pitch: usize) -> Vec<u8> {
  let mut rgba = Vec::new();
  // SAFETY: the caller upholds the same contract bgra_to_rgba_into needs
  unsafe { bgra_to_rgba_into(src, width, height, row_pitch, &mut rgba) };
  rgba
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
