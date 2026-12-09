//! zero-copy dmabuf capture: gbm allocation and wgpu import
//!
//! allocates dmabuf-backed buffers via gbm on the compositor's DRM render
//! node ([`Allocator`], [`DmabufHandle`]) and imports a captured dmabuf fd
//! into wgpu as a sampleable `wgpu::Texture` without touching the pixels
//! CPU-side ([`import_to_wgpu`])
//!
//! supported:
//! - explicit modifiers (LINEAR, Intel X-tile, AMD DCC, NVIDIA
//!   Block-Linear) through wgpu's `texture_from_dmabuf_fd`. needs the
//!   `VULKAN_EXTERNAL_MEMORY_DMA_BUF` device feature, which prewarm
//!   requests whenever the adapter advertises it (wgpu wires up the
//!   external-memory + drm-format-modifier extensions behind it)
//! - single-plane RGBA-style formats (XRGB/ARGB/XBGR/ABGR 8888)
//!
//! not supported, each landing on the shm fallback:
//! - multi-plane (YUV) formats
//! - compositors that don't advertise dmabuf
//! - devices without the feature (wgpu imports only through
//!   DRM_FORMAT_MODIFIER_EXT tiling)
//!
//! sync for compositor captures relies on implicit dma-resv: the compositor
//! finishes writing before signaling `Ready`, and the kernel's per-dmabuf
//! reservation fence makes that write visible to Vulkan. works on Mesa and
//! on NVIDIA's proprietary driver from ~545+. pipewire frames are waited on
//! before they get here, see `wayland/pipewire.rs`

use std::os::fd::OwnedFd;
use std::path::PathBuf;

use anyhow::{Context, Result, anyhow, bail};
use ash::vk;
use drm::node::{DrmNode, NodeType};
use drm_fourcc::{DrmFourcc, DrmModifier};
use gbm::{BufferObject, BufferObjectFlags, Device as GbmDevice};

/// an owned dmabuf a compositor or pipewire producer wrote into, ready for
/// [`import_to_wgpu`]
///
/// [`import_to_wgpu`] consumes `fd`: vulkan takes ownership on success,
/// wgpu-hal closes it on failure. no gbm buffer object is held. dmabufs are
/// kernel-refcounted through their fds, so `fd` keeps the memory alive, and
/// after import vulkan's fd does until the wgpu texture drops
pub struct DmabufHandle {
  pub fd: OwnedFd,
  pub width: u32,
  pub height: u32,
  pub stride: u32,
  pub offset: u32,
  pub fourcc: u32,
  pub modifier: u64,
}

impl DmabufHandle {
  /// dups the fd into an independent handle for the same memory
  ///
  /// recording imports the same buffer once per frame (each import's layout
  /// acquire makes a foreign process's newest write visible), and every
  /// import consumes a handle
  pub fn try_clone(&self) -> Result<Self> {
    Ok(Self {
      fd: self.fd.try_clone().context("dup dmabuf fd")?,
      width: self.width,
      height: self.height,
      stride: self.stride,
      offset: self.offset,
      fourcc: self.fourcc,
      modifier: self.modifier,
    })
  }
}

impl std::fmt::Debug for DmabufHandle {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("DmabufHandle")
      .field("width", &self.width)
      .field("height", &self.height)
      .field("stride", &self.stride)
      .field("offset", &self.offset)
      .field("fourcc", &format_args!("{:#x}", self.fourcc))
      .field("modifier", &format_args!("{:#x}", self.modifier))
      .finish()
  }
}

/// gbm allocator pinned to one DRM render node
///
/// built for each dmabuf negotiation: a capture batch, a hyprland window
/// export or a recording's buffer pair
pub(crate) struct Allocator {
  gbm: GbmDevice<std::fs::File>,
}

impl Allocator {
  /// opens the render node of the DRM device `dev` names, as a gbm device
  ///
  /// `dev` is a `dev_t` packed into a u64, from the compositor's dmabuf
  /// device event. it can name the primary node. [`render_node_for_dev`]
  /// maps it to the device's render node, which needs no DRM master
  pub(crate) fn from_dev_t(dev: u64) -> Result<Self> {
    let path = render_node_for_dev(dev)
      .with_context(|| format!("finding the render node for dev_t {dev:#x}"))?;
    let file = std::fs::OpenOptions::new()
      .read(true)
      .write(true)
      .open(&path)
      .with_context(|| format!("opening DRM node {}", path.display()))?;
    let gbm = GbmDevice::new(file).context("creating gbm device")?;
    tracing::debug!(dev = format_args!("{dev:#x}"), path = %path.display(), "gbm allocator opened");
    Ok(Self { gbm })
  }

  /// allocates a dmabuf restricted to the given modifiers
  ///
  /// the dmabuf has the given size + format. an ext capture passes
  /// [`pick_dmabuf_format`]'s list, which is LINEAR alone when the offer
  /// holds INVALID and shares no explicit modifier with the driver. a hyprland
  /// export, which offers no modifier list, passes the driver's own. the
  /// caller checks `bo.modifier()` to learn which gbm/driver picked
  pub(crate) fn allocate(
    &self,
    width: u32,
    height: u32,
    fourcc: u32,
    modifiers: &[u64],
  ) -> Result<BufferObject<()>> {
    let format = DrmFourcc::try_from(fourcc)
      .map_err(|e| anyhow!("unrecognized DRM fourcc {fourcc:#x}: {e}"))?;
    let mods_iter = || modifiers.iter().copied().map(DrmModifier::from);
    // accept a successful allocation only if gbm picked an explicit
    // modifier we asked for. INVALID (implicit) can't go through Vulkan's
    // explicit-modifier import, so it counts as a failed attempt
    let check = |name: &str, result: std::io::Result<BufferObject<()>>| match result {
      Ok(bo) => {
        let m: u64 = bo.modifier().into();
        if DrmModifier::Invalid != m && modifiers.contains(&m) {
          Ok(bo)
        } else {
          Err(anyhow!(
            "gbm `{name}` returned modifier {m:#x} not in requested list"
          ))
        }
      }
      Err(e) => Err(anyhow!("gbm `{name}` failed: {e}")),
    };

    // modifier-aware API first, with then without the RENDERING flag. the
    // first usable bo wins. otherwise the last attempt's error carries the
    // detail
    match check(
      "with_modifiers2(modifiers, RENDERING)",
      self.gbm.create_buffer_object_with_modifiers2::<()>(
        width,
        height,
        format,
        mods_iter(),
        BufferObjectFlags::RENDERING,
      ),
    ) {
      Ok(bo) => return Ok(bo),
      Err(e) => tracing::debug!("gbm rendering allocation refused, retrying without: {e:#}"),
    }
    let last_err = match check(
      "with_modifiers(modifiers)",
      self
        .gbm
        .create_buffer_object_with_modifiers::<()>(width, height, format, mods_iter()),
    ) {
      Ok(bo) => return Ok(bo),
      Err(e) => e,
    };
    Err(last_err).with_context(|| format!("trying {} modifiers", modifiers.len()))
  }
}

/// finds the render node of the DRM device the compositor advertised
fn render_node_for_dev(dev: u64) -> Result<PathBuf> {
  DrmNode::from_dev_id(dev)?
    .dev_path_with_type(NodeType::Render)
    .context("device has no render node")
}

/// maps a DRM fourcc to its `(wgpu_format, vk_format)` pair
///
/// the pair reads the dmabuf's byte layout
///
/// memory byte order per DRM format (little-endian word, LSB first):
/// - `XR24 / AR24` (XRGB8888 / ARGB8888): B, G, R, [X|A]
/// - `XB24 / AB24` (XBGR8888 / ABGR8888): R, G, B, [X|A]
///
/// the `_UNORM_SRGB` variant makes sampling sRGB-decode on read, matching
/// the shm pipeline's `Rgba8UnormSrgb` upload
fn formats_for(fourcc: u32) -> Result<(wgpu::TextureFormat, vk::Format)> {
  let f =
    DrmFourcc::try_from(fourcc).map_err(|e| anyhow!("unrecognized DRM fourcc {fourcc:#x}: {e}"))?;
  Ok(match f {
    DrmFourcc::Xrgb8888 | DrmFourcc::Argb8888 => (
      wgpu::TextureFormat::Bgra8UnormSrgb,
      vk::Format::B8G8R8A8_SRGB,
    ),
    DrmFourcc::Xbgr8888 | DrmFourcc::Abgr8888 => (
      wgpu::TextureFormat::Rgba8UnormSrgb,
      vk::Format::R8G8B8A8_SRGB,
    ),
    other => bail!("unsupported dmabuf format {other:?}: only 8888 RGBA-style formats import"),
  })
}

/// whether [`import_to_wgpu`] can import this fourcc
///
/// capture paths that negotiate without a compositor format list (hyprland
/// toplevel export) gate on this before allocating, so an unimportable format
/// falls back to shm at negotiation time instead of erroring at import time
pub(crate) fn fourcc_importable(fourcc: u32) -> bool {
  formats_for(fourcc).is_ok()
}

/// the fourccs [`import_to_wgpu`] samples, most preferred first
pub const FOURCC_PREFERENCE: [u32; 4] = [
  DrmFourcc::Argb8888 as u32,
  DrmFourcc::Xrgb8888 as u32,
  DrmFourcc::Abgr8888 as u32,
  DrmFourcc::Xbgr8888 as u32,
];

/// picks a fourcc and the modifiers gbm may allocate it with
///
/// `driver_supported` is the driver's per-format supported-modifier table.
/// fourccs go in [`FOURCC_PREFERENCE`] order, and the first one with a usable
/// list wins. gbm picks one modifier from the list when allocating
///
/// the list is normally the explicit modifiers both the compositor and the
/// driver support. INVALID is dropped from it: it is a wildcard and can't go
/// through the explicit-modifier import. when the offer holds INVALID and no
/// explicit modifier is shared, the list is LINEAR alone if the driver
/// supports it, even though the compositor never offered LINEAR
pub(crate) fn pick_dmabuf_format(
  compositor_offered: &[(u32, Vec<u64>)],
  driver_supported: &dyn Fn(u32) -> Vec<u64>,
) -> Option<(u32, Vec<u64>)> {
  for want in &FOURCC_PREFERENCE {
    let Some((fourcc, comp_mods)) = compositor_offered.iter().find(|(f, _)| f == want) else {
      continue;
    };
    let drv = driver_supported(*fourcc);
    let intersection: Vec<u64> = comp_mods
      .iter()
      .filter(|m| DrmModifier::Invalid != **m)
      .filter(|m| drv.contains(m))
      .copied()
      .collect();
    if !intersection.is_empty() {
      return Some((*fourcc, intersection));
    }
    tracing::trace!(
      fourcc = format_args!("{fourcc:#x}"),
      driver_mods = drv.len(),
      "no explicit modifier overlap for fourcc",
    );
    // some compositor/driver combos write LINEAR for INVALID
    let linear = u64::from(DrmModifier::Linear);
    if comp_mods.iter().any(|m| DrmModifier::Invalid == *m) && drv.contains(&linear) {
      tracing::debug!(
        fourcc = format_args!("{fourcc:#x}"),
        "no shared explicit modifier, trying linear for the implicit one",
      );
      return Some((*fourcc, vec![linear]));
    }
  }
  None
}

/// returns the `dev_t`s of the DRM nodes `device` renders on
///
/// the primary and the render node, since a compositor may name either.
/// empty when the device isn't vulkan-backed or the driver lacks
/// `VK_EXT_physical_device_drm`, which leaves the device unknown
pub fn driver_drm_devices(device: &wgpu::Device) -> Vec<u64> {
  use wgpu::hal::api::Vulkan;
  // SAFETY: `as_hal` forbids destroying the device while wgpu still uses it.
  // nothing here destroys it, the guard only reads two handles
  let Some(hal_dev) = (unsafe { device.as_hal::<Vulkan>() }) else {
    return Vec::new();
  };
  let instance = hal_dev.shared_instance().raw_instance().clone();
  let phys = hal_dev.raw_physical_device();
  drop(hal_dev);

  let mut drm = vk::PhysicalDeviceDrmPropertiesEXT::default();
  let mut props2 = vk::PhysicalDeviceProperties2::default().push_next(&mut drm);
  // SAFETY: `device` stays borrowed for the whole function, so the VkInstance
  // and VkPhysicalDevice behind `instance` and `phys` outlive the call.
  // `props2` is a fully-initialized output struct whose pNext chain holds
  // `drm`. a driver without the extension skips it and the has_* flags stay 0
  unsafe { instance.get_physical_device_properties2(phys, &mut props2) };
  let node = |has: vk::Bool32, major: i64, minor: i64| {
    (has != vk::FALSE).then(|| libc::makedev(major as u32, minor as u32))
  };
  let devices: Vec<u64> = [
    node(drm.has_primary, drm.primary_major, drm.primary_minor),
    node(drm.has_render, drm.render_major, drm.render_minor),
  ]
  .into_iter()
  .flatten()
  .collect();
  tracing::debug!(?devices, "gpu drm devices");
  devices
}

/// returns the driver's sampleable single-plane modifiers for a fourcc
///
/// empty when `device` lacks `VULKAN_EXTERNAL_MEMORY_DMA_BUF` (then
/// `texture_from_dmabuf_fd` would refuse the import) or isn't vulkan-backed,
/// or the fourcc isn't importable. the caller then falls back to shm
///
/// wgpu doesn't wrap this query, so it calls
/// vkGetPhysicalDeviceFormatProperties2 (with
/// VkDrmFormatModifierPropertiesListEXT chained) twice: first for the count,
/// then to fill the array
pub fn driver_supported_modifiers(device: &wgpu::Device, fourcc: u32) -> Vec<u64> {
  use wgpu::hal::api::Vulkan;
  if !device
    .features()
    .contains(wgpu::Features::VULKAN_EXTERNAL_MEMORY_DMA_BUF)
  {
    tracing::debug!("device lacks dmabuf import, no driver modifiers");
    return Vec::new();
  }
  let Ok((_, vk_format)) = formats_for(fourcc) else {
    return Vec::new();
  };
  // SAFETY: `as_hal` forbids destroying the device while wgpu still uses it.
  // nothing here destroys it, the guard only reads two handles
  let Some(hal_dev) = (unsafe { device.as_hal::<Vulkan>() }) else {
    tracing::debug!("device is not vulkan-backed, no driver modifiers");
    return Vec::new();
  };
  let instance = hal_dev.shared_instance().raw_instance().clone();
  let phys = hal_dev.raw_physical_device();
  drop(hal_dev);

  let mut list = vk::DrmFormatModifierPropertiesListEXT::default();
  let mut props2 = vk::FormatProperties2::default().push_next(&mut list);
  // SAFETY: `device` stays borrowed for the whole function, so the VkInstance
  // and VkPhysicalDevice behind `instance` and `phys` outlive both calls.
  // `instance` is a copy of ash's dispatch table and owns nothing. `props2`
  // is a fully-initialized output struct whose pNext chain holds `list`,
  // which ash's TaggedStructure trait checks is a valid extension at compile
  // time. this first pass writes only `drm_format_modifier_count`
  unsafe { instance.get_physical_device_format_properties2(phys, vk_format, &mut props2) };
  let count = list.drm_format_modifier_count as usize;
  if count == 0 {
    return Vec::new();
  }
  let mut buf: Vec<vk::DrmFormatModifierPropertiesEXT> =
    vec![vk::DrmFormatModifierPropertiesEXT::default(); count];
  let mut list =
    vk::DrmFormatModifierPropertiesListEXT::default().drm_format_modifier_properties(&mut buf);
  let mut props2 = vk::FormatProperties2::default().push_next(&mut list);
  // SAFETY: same invariants as above. `buf` is sized to `count` from the
  // first pass and `list` was rebuilt with a mutable slice pointing at it,
  // so the driver writes at most `count` entries
  unsafe { instance.get_physical_device_format_properties2(phys, vk_format, &mut props2) };
  let mods: Vec<u64> = buf
    .into_iter()
    // we only sample these textures
    .filter(|p| {
      p.drm_format_modifier_tiling_features
        .contains(vk::FormatFeatureFlags::SAMPLED_IMAGE)
    })
    // single-plane only; multi-plane would be YUV, which we don't handle
    .filter(|p| p.drm_format_modifier_plane_count == 1)
    .map(|p| p.drm_format_modifier)
    .collect();
  tracing::trace!(
    fourcc = format_args!("{fourcc:#x}"),
    reported = count,
    sampleable = mods.len(),
    "driver modifiers",
  );
  mods
}

/// imports a captured dmabuf into wgpu as a sampleable texture
///
/// consumes `handle`. wgpu-hal owns the vulkan side: image creation with the
/// explicit modifier layout, memory import, bind, and freeing both when the
/// texture drops. errors on a device that isn't vulkan-backed
pub fn import_to_wgpu(
  device: &wgpu::Device,
  handle: DmabufHandle,
  label: &str,
) -> Result<wgpu::Texture> {
  let DmabufHandle {
    fd,
    width,
    height,
    stride,
    offset,
    fourcc,
    modifier,
  } = handle;

  let (wgpu_format, _) = formats_for(fourcc)?;
  tracing::trace!(
    label,
    width,
    height,
    fourcc = format_args!("{fourcc:#x}"),
    modifier = format_args!("{modifier:#x}"),
    "importing dmabuf",
  );
  let size = wgpu::Extent3d {
    width,
    height,
    depth_or_array_layers: 1,
  };
  let hal_desc = wgpu::hal::TextureDescriptor {
    label: Some(label),
    size,
    mip_level_count: 1,
    sample_count: 1,
    dimension: wgpu::TextureDimension::D2,
    format: wgpu_format,
    usage: wgpu::TextureUses::RESOURCE,
    memory_flags: wgpu::hal::MemoryFlags::empty(),
    view_formats: vec![],
  };

  // SAFETY: `as_hal` forbids destroying the device while wgpu still uses it.
  // nothing here destroys it, the guard only lives for the import below
  let hal_dev = unsafe { device.as_hal::<wgpu::hal::api::Vulkan>() }
    .context("wgpu device is not vulkan-backed: dmabuf import needs vulkan")?;
  // SAFETY: `fd` is a valid dmabuf matching `hal_desc`, and `modifier` /
  // `stride` / `offset` describe its actual layout. they come from the gbm
  // allocation a compositor wrote into, or from the format a pipewire
  // producer negotiated and the chunk it sent. fd ownership transfers to
  // vulkan on success, and wgpu-hal closes it on failure
  let hal_tex = unsafe {
    hal_dev.texture_from_dmabuf_fd(fd, &hal_desc, modifier, stride as u64, offset as u64)
  }
  .map_err(|e| anyhow!("texture_from_dmabuf_fd: {e}"))?;
  drop(hal_dev);

  let wgpu_desc = wgpu::TextureDescriptor {
    label: Some(label),
    size,
    mip_level_count: 1,
    sample_count: 1,
    dimension: wgpu::TextureDimension::D2,
    format: wgpu_format,
    usage: wgpu::TextureUsages::TEXTURE_BINDING,
    view_formats: &[],
  };
  // SAFETY: `hal_tex` came from this same device and matches `wgpu_desc` in
  // size, format and sample count, and TEXTURE_BINDING matches the hal
  // RESOURCE usage. UNINITIALIZED is the fresh VkImage's true state -- it was
  // never layout-transitioned, so the first barrier's oldLayout must be
  // UNDEFINED. drm-modifier images keep their memory contents across that
  // transition, which every wayland dmabuf consumer relies on
  let texture = unsafe {
    device.create_texture_from_hal::<wgpu::hal::api::Vulkan>(
      hal_tex,
      &wgpu_desc,
      wgpu::TextureUses::UNINITIALIZED,
    )
  };
  Ok(texture)
}

#[cfg(test)]
mod tests {
  use super::*;

  const ARGB: u32 = DrmFourcc::Argb8888 as u32;
  const XRGB: u32 = DrmFourcc::Xrgb8888 as u32;
  const INVALID: u64 = 0x00ff_ffff_ffff_ffff;
  const LINEAR: u64 = 0;
  const TILED: u64 = 0x0300_0000_0060_6014;

  #[test]
  fn shared_explicit_modifiers_win_and_invalid_is_dropped() {
    let offered = [(ARGB, vec![INVALID, TILED, 7])];
    let picked = pick_dmabuf_format(&offered, &|_| vec![TILED, LINEAR]);
    assert_eq!(picked, Some((ARGB, vec![TILED])));
  }

  #[test]
  fn the_first_preferred_fourcc_with_an_overlap_is_picked() {
    // argb is preferred but shares nothing, so xrgb goes
    let offered = [(XRGB, vec![TILED]), (ARGB, vec![7])];
    let picked = pick_dmabuf_format(&offered, &|_| vec![TILED]);
    assert_eq!(picked, Some((XRGB, vec![TILED])));
  }

  #[test]
  fn an_implicit_offer_falls_back_to_linear_only_if_the_driver_has_it() {
    let offered = [(ARGB, vec![INVALID])];
    assert_eq!(
      pick_dmabuf_format(&offered, &|_| vec![TILED, LINEAR]),
      Some((ARGB, vec![LINEAR]))
    );
    assert_eq!(pick_dmabuf_format(&offered, &|_| vec![TILED]), None);
  }

  #[test]
  fn a_driver_with_no_modifiers_picks_nothing() {
    // what the query returns for a buffer on another gpu
    let offered = [(ARGB, vec![INVALID, TILED, LINEAR])];
    assert_eq!(pick_dmabuf_format(&offered, &|_| Vec::new()), None);
  }
}
