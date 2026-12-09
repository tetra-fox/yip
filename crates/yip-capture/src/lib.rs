//! screen capture behind [`Capturer`], one private backend per platform
//!
//! the wayland backend falls back to KWin's ScreenShot2 and screencast
//! interfaces, or mutter's ScreenCast, where ext-image-copy-capture is
//! missing. the windows backend uses
//! DXGI desktop duplication, and PrintWindow for single windows
//!
//! callers use:
//! - the [`Capturer`] trait and the types below
//! - the recording [`stream`] surface
//! - the [`shm`] row decoding
//! - the [`dbus`] session bus connection
//! - the [`pipewire`] frame reader

use anyhow::Result;

#[cfg(target_os = "linux")]
mod compositor;
#[cfg(target_os = "linux")]
mod dmabuf;

mod output;
mod rect;
mod select;

#[cfg(target_os = "linux")]
mod wayland;

#[cfg(target_os = "windows")]
mod windows;

#[cfg(target_os = "linux")]
pub use compositor::Compositor;
#[cfg(target_os = "linux")]
pub use dmabuf::{
  DmabufHandle, FOURCC_PREFERENCE, driver_drm_devices, driver_supported_modifiers, import_to_wgpu,
};
pub use output::{
  BufferMapping, BufferTransform, OutputCapture, OutputInfo, OutputSource, write_display_list,
};
pub use rect::Rect;
pub use select::{CoordinateSpace, DisplaySelector, Region};

/// continuous capture for recording
pub mod stream {
  #[cfg(target_os = "linux")]
  pub use crate::wayland::{
    WaylandCapturer,
    stream::{Feed, OutputStream, STREAM_BUFFERS, WaitOutcome},
  };
  #[cfg(target_os = "windows")]
  pub use crate::windows::DuplicationStream;
}

/// shm row decoding, shared with the picker's magnifier
#[cfg(target_os = "linux")]
pub mod shm {
  pub use crate::wayland::shm::{bytes_per_pixel, decode_region, decode_rows, decodes, pool_size};
}

/// connecting to the session bus when a compositor's service is on it
#[cfg(target_os = "linux")]
pub mod dbus {
  pub use crate::wayland::dbus::session_bus_with;
}

/// bounded waits on a wayland event queue
#[cfg(target_os = "linux")]
pub mod wait {
  pub use crate::wayland::wait::{
    COMPOSITOR_TIMEOUT, connect, dispatch_until, roundtrip, wait_for,
  };
}

/// reading video frames from a PipeWire node, and the stop handshake every
/// thread running a PipeWire loop uses
#[cfg(target_os = "linux")]
pub mod pipewire {
  pub use crate::wayland::pipewire::{
    Frame, FrameSink, Negotiated, Offer, PipewireNode, PipewireStream, StreamEvent,
  };
  pub use crate::wayland::pw_thread::stop as stop_thread;
}

/// the program's name, for anything named after it at runtime
pub const NAME: &str = "yip";

/// a captured image, tightly packed RGBA8
pub struct Picture {
  pub rgba: Vec<u8>,
  pub width: u32,
  pub height: u32,
}

/// backend-neutral toplevel metadata
///
/// listed only on wayland compositors with ext-foreign-toplevel-list-v1 and
/// ext-foreign-toplevel-image-capture-source-manager-v1. other backends list
/// none
#[derive(Clone, Debug)]
pub struct ToplevelInfo {
  /// compositor-assigned id, unique per mapped toplevel for its lifetime
  ///
  /// every client sees the same value (per ext-foreign-toplevel-list-v1), so
  /// it names the same window across connections, as
  /// [`Capturer::capture_toplevel`] needs
  pub identifier: String,
  pub title: String,
  pub app_id: String,
}

/// a window as the platform's capture protocols name it
///
/// each variant carries the keys its own capture and geometry paths need, so
/// a handle reaches only the protocol it belongs to. an `identifier` is the
/// window's ext-foreign-toplevel-list identifier, which ext toplevel capture
/// and recording take. sway reports it over ipc. on hyprland it's set only
/// when the picker paired the window 1-to-1 with a listed toplevel, by
/// `(app_id, title)` or else by `app_id` alone
#[derive(Clone, Debug)]
pub enum WindowHandle {
  /// a hyprctl client, by its hex address
  ///
  /// `address` is hyprctl's hex `address` field (e.g. `"0x55cba2a0c0a0"`),
  /// which `hyprland-toplevel-export-v1` takes directly. stills fall back to
  /// `identifier` when the hyprland protocol is missing
  #[cfg(target_os = "linux")]
  Hyprland {
    address: String,
    identifier: Option<String>,
  },
  /// a sway container, by its ipc id
  #[cfg(target_os = "linux")]
  Sway {
    con_id: i64,
    identifier: Option<String>,
  },
  /// a COSMIC toplevel, which its toplevel-info protocol maps to its
  /// identifier exactly
  #[cfg(target_os = "linux")]
  Cosmic { identifier: String },
  /// a KWin window by its braced internal uuid
  ///
  /// KWin sends it braced (`{...}`). it's the key KWin's window management,
  /// ScreenShot2 and screencast interfaces share
  #[cfg(target_os = "linux")]
  Kwin { uuid: String },
  /// a win32 HWND as an isize address, grabbed with PrintWindow
  #[cfg(target_os = "windows")]
  Win32 { hwnd: isize },
}

#[cfg(target_os = "linux")]
impl WindowHandle {
  /// the window's ext-foreign-toplevel-list identifier, when known
  pub fn ext_identifier(&self) -> Option<&str> {
    match self {
      Self::Hyprland { identifier, .. } | Self::Sway { identifier, .. } => identifier.as_deref(),
      Self::Cosmic { identifier } => Some(identifier),
      Self::Kwin { .. } => None,
    }
  }

  /// whether the handle has an identifier slot a picker match still has to
  /// fill
  pub const fn awaits_identifier(&self) -> bool {
    matches!(
      self,
      Self::Hyprland {
        identifier: None,
        ..
      } | Self::Sway {
        identifier: None,
        ..
      }
    )
  }

  /// fills the slot [`Self::awaits_identifier`] reports
  ///
  /// a handle with its identifier already set keeps it
  pub fn fill_identifier(&mut self, ext_identifier: String) {
    match self {
      Self::Hyprland { identifier, .. } | Self::Sway { identifier, .. } => {
        identifier.get_or_insert(ext_identifier);
      }
      Self::Cosmic { .. } | Self::Kwin { .. } => {}
    }
  }
}

/// the modifiers the gpu samples a DRM fourcc with, from a dmabuf on a device
///
/// the first argument is the `dev_t` of the DRM device the buffer lives on,
/// `None` when its producer doesn't name one. the list is empty for a device
/// that isn't the gpu's own, so a buffer the gpu can't import is never
/// negotiated. the backend calls it while negotiating a gpu-import capture.
/// passing it in keeps wgpu types out of the [`Capturer`] trait, which the
/// windows build compiles without wgpu
pub type ModifierQuery<'a> = &'a dyn Fn(Option<u64>, u32) -> Vec<u64>;

/// how an output capture's pixels arrive
///
/// the backend picks the protocol path that satisfies it
pub enum OutputDelivery<'a> {
  /// CPU-side RGBA from wl_shm, KWin's ScreenShot2 pipe, a mutter cast or
  /// DXGI duplication
  ///
  /// always available, needs no wgpu device
  Cpu,
  /// a zero-copy dmabuf for import into wgpu where one can be negotiated
  ///
  /// shm otherwise. KWin's ScreenShot2, mutter and windows always deliver
  /// shm.
  /// the [`ModifierQuery`] reports the driver's supported modifiers during
  /// negotiation
  GpuPreferred(ModifierQuery<'a>),
}

/// outputs to capture, with their pixel delivery and cursor choice
pub struct OutputRequest<'a> {
  pub outputs: &'a [OutputInfo],
  pub delivery: OutputDelivery<'a>,
  pub include_cursor: bool,
}

/// a platform capture backend for outputs and toplevels
///
/// methods take `&mut self` so a backend owns its event queue or capture
/// session. each backend picks the protocol path itself: dmabuf or shm,
/// hyprland-native or ext-foreign-toplevel
pub trait Capturer {
  /// returns the currently ready outputs, re-read on each call for hot-plug
  ///
  /// fails when the backend lost its connection to the compositor. a
  /// long-lived caller builds a new backend then
  fn ready_outputs(&mut self) -> Result<Vec<OutputInfo>>;

  /// starts capturing `outputs` in the background, if the backend can
  ///
  /// the grab then overlaps other startup work (the wgpu prewarm). a later
  /// [`Self::capture_outputs`] for the same outputs picks up the result.
  /// default no-op: backends whose capture needs the warmed gpu (wayland's
  /// dmabuf negotiation) capture synchronously in the request instead.
  /// `include_cursor` must match the eventual request so a prefetch that
  /// composited (or skipped) the cursor is reusable
  fn start_background_capture(&mut self, _outputs: &[OutputInfo], _include_cursor: bool) {}

  /// captures the requested outputs
  ///
  /// [`OutputDelivery::Cpu`] returns shm [`OutputCapture`]s (CPU rgba).
  /// [`OutputDelivery::GpuPreferred`] returns dmabuf handles where the
  /// compositor + driver allowed it and shm where they didn't, so the caller
  /// imports or uploads uniformly through `OutputCapture`
  fn capture_outputs(&mut self, request: OutputRequest<'_>) -> Result<Vec<OutputCapture>>;

  /// returns a snapshot of the currently mapped toplevels
  ///
  /// empty outside the wayland compositors [`ToplevelInfo`] names
  fn enumerate_toplevels(&mut self) -> Vec<ToplevelInfo>;

  /// captures the window `handle` names
  ///
  /// goes through whichever protocol the handle's variant pairs with. a
  /// hyprland handle prefers `hyprland-toplevel-export-v1` by address (no
  /// metadata matching) and falls back to
  /// `ext-foreign-toplevel-image-capture-source-manager-v1` by identifier.
  /// `Err` when no protocol for the handle is available
  ///
  /// `GpuPreferred` yields a zero-copy dmabuf where the compositor + driver
  /// allow it and shm otherwise. the returned capture is placed at the
  /// origin with logical == physical size, since toplevel frames carry no
  /// compositor geometry
  fn capture_toplevel(
    &mut self,
    handle: &WindowHandle,
    delivery: OutputDelivery<'_>,
    include_cursor: bool,
  ) -> Result<OutputCapture>;
}

#[cfg(target_os = "linux")]
pub fn new_for_platform() -> Result<Box<dyn Capturer>> {
  Ok(Box::new(wayland::WaylandCapturer::new()?))
}

#[cfg(target_os = "windows")]
pub fn new_for_platform() -> Result<Box<dyn Capturer>> {
  Ok(Box::new(self::windows::WindowsCapturer::new()))
}

// stub so other platforms reach a clean runtime bail instead of a link
// error. replaced when a mac backend lands
#[cfg(not(any(target_os = "linux", target_os = "windows")))]
pub fn new_for_platform() -> Result<Box<dyn Capturer>> {
  anyhow::bail!("no capture backend implemented for this platform yet")
}
