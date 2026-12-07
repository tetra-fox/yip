//! continuous duplication of one monitor, for recording

use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use windows::Win32::Foundation::E_ACCESSDENIED;
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11Texture2D};
use windows::Win32::Graphics::Dxgi::Common::DXGI_MODE_ROTATION;
use windows::Win32::Graphics::Dxgi::{
  DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_NOT_CURRENTLY_AVAILABLE, DXGI_ERROR_WAIT_TIMEOUT,
  DXGI_OUTDUPL_DESC, DXGI_OUTDUPL_FRAME_INFO, IDXGIOutput1, IDXGIOutputDuplication, IDXGIResource,
};
use windows::Win32::Graphics::Gdi::{DEVMODEW, ENUM_CURRENT_SETTINGS, EnumDisplaySettingsW};
use windows::core::Interface;
use windows::core::PCWSTR;

use super::{Duplicator, MonitorTarget, Readback, rotated_size, texture_desc};

/// a live duplication of one monitor for recording
///
/// the duplication interface and the readback are kept and reused across
/// frames, so a recording allocates nothing per frame. the
/// recording loop drives it through yip-rec's `FrameSource`
pub struct DuplicationStream {
  device: ID3D11Device,
  /// the output, kept to duplicate it again after an access loss
  ///
  /// DXGI_ERROR_ACCESS_LOST comes from a mode change, a fullscreen app taking
  /// exclusive control, or the secure desktop
  output: IDXGIOutput1,
  /// `None` from an access loss until the output can be duplicated again
  dupl: Option<IDXGIOutputDuplication>,
  /// how the output is rotated. the duplicated surface comes unrotated
  rotation: DXGI_MODE_ROTATION,
  /// the recorded size in the desktop's orientation
  ///
  /// fixed for the stream since the encoder opens at it
  width: u32,
  height: u32,
  refresh_hz: u32,
  /// readback holding the frame the encoder reads
  readback: Readback,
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
    let target = Duplicator::new()?.into_target(monitor_id)?;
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
      readback: Readback::blank(device.clone(), context, width, height),
      device,
      output,
      dupl: Some(dupl),
      rotation: desc.Rotation,
      width,
      height,
      refresh_hz,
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
    self.readback.rgba()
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
          self.readback.map(self.rotation)?;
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
      self.copy_frame(resource.as_ref()).map(|()| true)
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

  /// copies an acquired frame into the readback's staging texture
  fn copy_frame(&mut self, resource: Option<&IDXGIResource>) -> Result<()> {
    let source: ID3D11Texture2D = resource
      .context("AcquireNextFrame returned no resource")?
      .cast()
      .context("frame resource is not a d3d11 texture")?;
    let desc = texture_desc(&source);
    check_surface(
      (desc.Width, desc.Height),
      self.rotation,
      (self.width, self.height),
    )?;
    self.readback.copy(&source)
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

/// refresh rate in Hz assumed when the display's own can't be read
const FALLBACK_REFRESH_HZ: u32 = 60;

/// returns the current refresh rate of `output`'s monitor, in Hz
///
/// read from its active display mode. [`FALLBACK_REFRESH_HZ`] if the query
/// fails or reports the hardware default
fn output_refresh_hz(output: &IDXGIOutput1) -> u32 {
  // SAFETY: output is a live DXGI output
  let Ok(desc) = (unsafe { output.GetDesc() }) else {
    tracing::debug!(
      hz = FALLBACK_REFRESH_HZ,
      "output description unavailable, assuming fallback refresh rate"
    );
    return FALLBACK_REFRESH_HZ;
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
      hz = FALLBACK_REFRESH_HZ,
      "display refresh rate unknown, assuming fallback refresh rate",
    );
    FALLBACK_REFRESH_HZ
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
