//! continuous duplication of one monitor, for recording

use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use windows::Win32::Foundation::E_ACCESSDENIED;
use windows::Win32::Graphics::Direct3D11::{
  D3D11_CPU_ACCESS_READ, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_TEXTURE2D_DESC,
  D3D11_USAGE_STAGING, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_MODE_ROTATION;
use windows::Win32::Graphics::Dxgi::{
  DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_NOT_CURRENTLY_AVAILABLE, DXGI_ERROR_WAIT_TIMEOUT,
  DXGI_OUTDUPL_DESC, DXGI_OUTDUPL_FRAME_INFO, IDXGIOutput1, IDXGIOutputDuplication, IDXGIResource,
};
use windows::Win32::Graphics::Gdi::{DEVMODEW, ENUM_CURRENT_SETTINGS, EnumDisplaySettingsW};
use windows::core::Interface;
use windows::core::PCWSTR;

use super::{Duplicator, MonitorTarget, bgra_to_rgba_into, is_rotated, rotate_rgba, rotated_size};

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
    let (width, height) = recorded_size(&desc);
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
  /// one, including while the output can't be duplicated (secure desktop, or
  /// four other processes already duplicating). the capture producer calls
  /// this in a loop, so it returns on the first real present rather than
  /// draining every queued frame to the deadline. a display mode change to another size is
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
  /// is up, or while four other processes already duplicate outputs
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
    check_surface(
      (desc.Width, desc.Height),
      self.rotation,
      (self.width, self.height),
    )?;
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

/// returns the size a duplication records at, in the desktop's orientation
const fn recorded_size(desc: &DXGI_OUTDUPL_DESC) -> (u32, u32) {
  // DXGI reports the mode already turned to the desktop, while each frame's
  // surface comes unrotated
  (desc.ModeDesc.Width, desc.ModeDesc.Height)
}

/// errors when an unrotated frame `surface` no longer fits the `recorded` size
///
/// the encoder opened at the recorded size and can't follow a mode change
fn check_surface(
  surface: (u32, u32),
  rotation: DXGI_MODE_ROTATION,
  recorded: (u32, u32),
) -> Result<()> {
  let (width, height) = rotated_size(surface.0, surface.1, rotation);
  if (width, height) != recorded {
    bail!(
      "the display changed to {width}x{height} mid-recording, and the recording is {}x{}",
      recorded.0,
      recorded.1
    );
  }
  Ok(())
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

#[cfg(test)]
mod tests {
  use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_MODE_DESC, DXGI_MODE_ROTATION_IDENTITY, DXGI_MODE_ROTATION_ROTATE90,
    DXGI_MODE_ROTATION_ROTATE270,
  };
  use windows::Win32::Graphics::Dxgi::DXGI_OUTDUPL_DESC;

  use super::{check_surface, recorded_size};

  /// returns the duplication desc DXGI gives a 1080x1920 portrait desktop
  fn portrait(rotation: super::DXGI_MODE_ROTATION) -> DXGI_OUTDUPL_DESC {
    DXGI_OUTDUPL_DESC {
      ModeDesc: DXGI_MODE_DESC {
        Width: 1080,
        Height: 1920,
        ..Default::default()
      },
      Rotation: rotation,
      ..Default::default()
    }
  }

  #[test]
  fn turned_monitor_frames_fit_the_recording() {
    for rotation in [DXGI_MODE_ROTATION_ROTATE90, DXGI_MODE_ROTATION_ROTATE270] {
      let desc = portrait(rotation);
      assert_eq!(recorded_size(&desc), (1080, 1920));
      // the panel is landscape, so its frames come 1920x1080
      check_surface((1920, 1080), rotation, recorded_size(&desc)).unwrap();
    }
  }

  #[test]
  fn mode_change_mid_recording_is_an_error() {
    let desc = portrait(DXGI_MODE_ROTATION_ROTATE90);
    let err = check_surface(
      (1920, 1080),
      DXGI_MODE_ROTATION_IDENTITY,
      recorded_size(&desc),
    );
    assert!(err.is_err());
  }
}
