//! zero-copy dmabuf capture: allocate dmabuf-backed buffers via gbm on
//! the compositor's DRM render node ([`Allocator`], [`DmabufHandle`]) and
//! import a captured dmabuf fd into wgpu as a sampleable `wgpu::Texture`
//! without touching the pixels CPU-side ([`import_to_wgpu`]).
//!
//! supported:
//! - explicit modifiers (LINEAR, Intel X-tile, AMD DCC, NVIDIA
//!   Block-Linear) through wgpu 30's `texture_from_dmabuf_fd`. needs the
//!   `VULKAN_EXTERNAL_MEMORY_DMA_BUF` device feature, which prewarm
//!   requests whenever the adapter advertises it (wgpu wires up the
//!   external-memory + drm-format-modifier extensions behind it)
//! - single-plane RGBA-style formats (XRGB/ARGB/XBGR/ABGR 8888)
//!
//! not supported: multi-plane (YUV) formats, compositors that don't
//! advertise dmabuf, devices without the feature (wgpu imports only
//! through DRM_FORMAT_MODIFIER_EXT tiling, so the pre-wgpu-30 LINEAR
//! import on extension-less drivers is gone). every case lands on the
//! shm fallback.
//!
//! sync relies on implicit dma-resv: the compositor finishes writing
//! before signaling `Ready`, and the kernel's per-dmabuf reservation
//! fence makes that write visible to Vulkan. works on Mesa and on
//! NVIDIA's proprietary driver from ~545+

use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use ash::vk;
use drm_fourcc::{DrmFourcc, DrmModifier};
use gbm::{BufferObject, BufferObjectFlags, Device as GbmDevice};

/// `DRM_FORMAT_MOD_INVALID`: no explicit modifier, driver picks
const DRM_FORMAT_MOD_INVALID: u64 = 0x00ff_ffff_ffff_ffff;
/// `DRM_FORMAT_MOD_LINEAR == 0`
const DRM_FORMAT_MOD_LINEAR: u64 = 0;

/// owned, ready-to-import description of a dmabuf the compositor wrote
/// into. `fd` is consumed by `import_to_wgpu`, which hands it to wgpu-hal
/// (vulkan takes ownership on success, wgpu-hal closes it on failure).
///
/// no gbm BufferObject is held: dmabufs are kernel-refcounted via their
/// fds, so once a fd is extracted from the BO the BO's bookkeeping is
/// irrelevant to liveness. the memory stays alive through the chain of
/// refs: compositor's wl_buffer dup -> this `fd` -> Vulkan's internal fd,
/// freed when the wgpu texture drops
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
    /// dup the fd into an independent handle for the same memory.
    /// recording imports the same buffer once per frame (each import's
    /// layout acquire is what makes a foreign process's newest write
    /// visible), and every import consumes a handle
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

/// gbm allocator pinned to a specific DRM render node, built once per
/// capturer
pub struct Allocator {
    gbm: GbmDevice<std::fs::File>,
}

impl Allocator {
    /// open the DRM node `dev` (a `dev_t` packed into a u64, from
    /// ext-image-copy-capture's `DmabufDevice` event) and wrap it in a gbm
    /// device. scans /dev/dri and matches by `st_rdev` rather than decoding
    /// the dev_t, since linux's dev_t encoding isn't a simple shift
    pub fn from_dev_t(dev: u64) -> Result<Self> {
        let path = render_node_for_dev(dev)
            .with_context(|| format!("no /dev/dri node matches dev_t {dev:#x}"))?;
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .with_context(|| format!("opening DRM node {}", path.display()))?;
        let gbm = GbmDevice::new(file).context("gbm::Device::new failed")?;
        Ok(Self { gbm })
    }

    /// allocate a dmabuf of the given size + format, restricted to the
    /// modifiers in `modifiers` (the caller's intersection of compositor-
    /// advertised and driver-supported). the caller checks `bo.modifier()`
    /// to learn which gbm/driver picked
    pub fn allocate(
        &self,
        width: u32,
        height: u32,
        fourcc: u32,
        modifiers: &[u64],
    ) -> Result<BufferObject<()>> {
        let format = DrmFourcc::try_from(fourcc)
            .map_err(|e| anyhow!("unrecognized DRM fourcc {fourcc:#x}: {e}"))?;
        if modifiers.is_empty() {
            bail!("no modifiers in intersection of compositor + driver");
        }
        let mods_iter = || modifiers.iter().copied().map(DrmModifier::from);
        // accept a successful allocation only if gbm picked an explicit
        // modifier we asked for. INVALID (implicit) can't go through Vulkan's
        // explicit-modifier import, so a stricter API attempt is tried next.
        // turns one attempt's outcome into either an early return or the
        // error to carry forward
        let check = |name: &str, result: std::io::Result<BufferObject<()>>| match result {
            Ok(bo) => {
                let m: u64 = bo.modifier().into();
                if m != DRM_FORMAT_MOD_INVALID && modifiers.contains(&m) {
                    Ok(bo)
                } else {
                    Err(anyhow!(
                        "gbm `{name}` returned modifier {m:#x} not in requested list"
                    ))
                }
            }
            Err(e) => Err(anyhow!("gbm `{name}` failed: {e}")),
        };

        // modifier-aware API first, with then without the RENDERING flag.
        // the first attempt to return a usable bo wins; otherwise the last
        // attempt's error carries the failure detail
        if let Ok(bo) = check(
            "with_modifiers2(modifiers, RENDERING)",
            self.gbm.create_buffer_object_with_modifiers2::<()>(
                width,
                height,
                format,
                mods_iter(),
                BufferObjectFlags::RENDERING,
            ),
        ) {
            return Ok(bo);
        }
        let last_err = match check(
            "with_modifiers(modifiers)",
            self.gbm
                .create_buffer_object_with_modifiers::<()>(width, height, format, mods_iter()),
        ) {
            Ok(bo) => return Ok(bo),
            Err(e) => e,
        };
        Err(last_err).with_context(|| {
            format!(
                "gbm could not allocate {width}x{height} {format:?} with any of {} modifiers",
                modifiers.len()
            )
        })
    }

    /// borrow the gbm device's fd, for callers doing their own drm-side
    /// queries (none today)
    #[allow(dead_code)]
    pub fn drm_fd(&self) -> std::os::fd::BorrowedFd<'_> {
        self.gbm.as_fd()
    }
}

/// find /dev/dri/* whose st_rdev matches the compositor-advertised dev_t
fn render_node_for_dev(dev: u64) -> Result<PathBuf> {
    let dir = Path::new("/dev/dri");
    for entry in std::fs::read_dir(dir).context("reading /dev/dri")? {
        let entry = entry?;
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if meta.rdev() == dev {
            return Ok(entry.path());
        }
    }
    bail!("no /dev/dri entry has rdev {dev:#x}")
}

/// map a DRM fourcc to the `(wgpu_format, vk_format)` pair that reads the
/// dmabuf's byte layout correctly.
///
/// memory byte order per DRM format (little-endian word, LSB first):
/// - `XR24 / AR24` (XRGB8888 / ARGB8888): B, G, R, [X|A]
/// - `XB24 / AB24` (XBGR8888 / ABGR8888): R, G, B, [X|A]
///
/// the `_UNORM_SRGB` variant makes sampling sRGB-decode on read, matching
/// the shm pipeline's `Rgba8UnormSrgb` upload
fn formats_for(fourcc: u32) -> Result<(wgpu::TextureFormat, vk::Format)> {
    let f = DrmFourcc::try_from(fourcc)
        .map_err(|e| anyhow!("unrecognized DRM fourcc {fourcc:#x}: {e}"))?;
    Ok(match f {
        DrmFourcc::Xrgb8888 | DrmFourcc::Argb8888 => (
            wgpu::TextureFormat::Bgra8UnormSrgb,
            vk::Format::B8G8R8A8_SRGB,
        ),
        DrmFourcc::Xbgr8888 | DrmFourcc::Abgr8888 => (
            wgpu::TextureFormat::Rgba8UnormSrgb,
            vk::Format::R8G8B8A8_SRGB,
        ),
        other => bail!("dmabuf path only supports 8888 RGBA-style formats; got {other:?}"),
    })
}

/// whether [`import_to_wgpu`] can handle this fourcc. capture paths that
/// negotiate without a compositor format list (hyprland toplevel export)
/// gate on this before allocating, so an unimportable format falls back
/// to shm at negotiation time instead of erroring at import time
pub fn fourcc_importable(fourcc: u32) -> bool {
    formats_for(fourcc).is_ok()
}

/// pick a `(fourcc, modifier-intersection)` pair from the compositor's
/// offered list, given the driver's per-format supported-modifier table.
/// the intersection is the list passed to gbm, which picks one when
/// allocating.
///
/// fourcc preference order matches the shm path. INVALID is dropped (a
/// wildcard, not a layout, so it can't go through the explicit-modifier
/// import); LINEAR is an explicit modifier like any other and stays
/// eligible
pub fn pick_dmabuf_format(
    compositor_offered: &[(u32, Vec<u64>)],
    driver_supported: &dyn Fn(u32) -> Vec<u64>,
) -> Option<(u32, Vec<u64>)> {
    const PREF: &[u32] = &[
        DrmFourcc::Argb8888 as u32,
        DrmFourcc::Xrgb8888 as u32,
        DrmFourcc::Abgr8888 as u32,
        DrmFourcc::Xbgr8888 as u32,
    ];
    for want in PREF {
        let Some((fourcc, comp_mods)) = compositor_offered.iter().find(|(f, _)| f == want) else {
            continue;
        };
        let drv = driver_supported(*fourcc);
        // drop INVALID; it's a wildcard, not a real layout
        let intersection: Vec<u64> = comp_mods
            .iter()
            .filter(|m| **m != DRM_FORMAT_MOD_INVALID)
            .filter(|m| drv.contains(m))
            .copied()
            .collect();
        if !intersection.is_empty() {
            return Some((*fourcc, intersection));
        }
        // compositor said INVALID and the driver supports LINEAR: try
        // LINEAR. some compositor/driver combos write LINEAR for INVALID
        if comp_mods.contains(&DRM_FORMAT_MOD_INVALID) && drv.contains(&DRM_FORMAT_MOD_LINEAR) {
            return Some((*fourcc, vec![DRM_FORMAT_MOD_LINEAR]));
        }
    }
    None
}

/// query the driver's supported DRM format modifiers for a fourcc on this
/// wgpu device. empty when the device lacks the
/// `VULKAN_EXTERNAL_MEMORY_DMA_BUF` feature, since `texture_from_dmabuf_fd`
/// would refuse the import anyway; the caller falls back to shm.
///
/// calls vkGetPhysicalDeviceFormatProperties2 (with
/// VkDrmFormatModifierPropertiesListEXT chained) twice: first to learn the
/// count, then to fill the array. wgpu doesn't wrap this query
pub fn driver_supported_modifiers(device: &wgpu::Device, fourcc: u32) -> Vec<u64> {
    use wgpu::hal::api::Vulkan;
    if !device
        .features()
        .contains(wgpu::Features::VULKAN_EXTERNAL_MEMORY_DMA_BUF)
    {
        return Vec::new();
    }
    let Ok((_, vk_format)) = formats_for(fourcc) else {
        return Vec::new();
    };
    // SAFETY: `as_hal` requires the caller not to break wgpu's encapsulation
    // around the returned hal handles. We only call read-only query methods
    // on the guard and never store the guard or borrowed handles past the
    // `drop(hal_dev)` below.
    let Some(hal_dev) = (unsafe { device.as_hal::<Vulkan>() }) else {
        return Vec::new();
    };
    let instance = hal_dev.shared_instance().raw_instance().clone();
    let phys = hal_dev.raw_physical_device();
    drop(hal_dev);

    // First pass: count.
    let mut list = vk::DrmFormatModifierPropertiesListEXT::default();
    let mut props2 = vk::FormatProperties2::default().push_next(&mut list);
    // SAFETY: `instance` is an Arc-cloned ash::Instance still tied to a live
    // wgpu Device; `phys` is its physical device handle, also live. `props2`
    // is a fully-initialized output struct; its pNext chain holds `list`,
    // which ash's TaggedStructure trait verifies is a valid extension at
    // compile time. First pass: only `drm_format_modifier_count` is written.
    unsafe { instance.get_physical_device_format_properties2(phys, vk_format, &mut props2) };
    let count = list.drm_format_modifier_count as usize;
    if count == 0 {
        return Vec::new();
    }
    // Second pass: fill.
    let mut buf: Vec<vk::DrmFormatModifierPropertiesEXT> =
        vec![vk::DrmFormatModifierPropertiesEXT::default(); count];
    let mut list =
        vk::DrmFormatModifierPropertiesListEXT::default().drm_format_modifier_properties(&mut buf);
    let mut props2 = vk::FormatProperties2::default().push_next(&mut list);
    // SAFETY: same invariants as above; `buf` is sized to `count` from the
    // first pass and `list` was rebuilt with a mutable slice pointing at it,
    // so the driver writes at most `count` entries.
    unsafe { instance.get_physical_device_format_properties2(phys, vk_format, &mut props2) };
    buf.into_iter()
        // we only sample these textures
        .filter(|p| {
            p.drm_format_modifier_tiling_features
                .contains(vk::FormatFeatureFlags::SAMPLED_IMAGE)
        })
        // single-plane only; multi-plane would be YUV, which we don't handle
        .filter(|p| p.drm_format_modifier_plane_count == 1)
        .map(|p| p.drm_format_modifier)
        .collect()
}

/// import a captured dmabuf fd into wgpu as a sampleable Texture,
/// consuming `handle.fd`. wgpu-hal owns the vulkan side: image creation
/// with the explicit modifier layout, memory import, bind, and freeing
/// both when the Texture drops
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

    // SAFETY: `as_hal` requires the caller not to break wgpu's encapsulation
    // around the hal device; the guard only lives for the import call below
    let hal_dev = unsafe { device.as_hal::<wgpu::hal::api::Vulkan>() }
        .context("wgpu device is not vulkan-backed; dmabuf import requires the vulkan backend")?;
    // SAFETY: `fd` is a valid dmabuf matching `hal_desc`, and `modifier` /
    // `stride` / `offset` describe its actual layout (all from the gbm
    // allocation the compositor wrote into). fd ownership transfers to
    // vulkan on success; wgpu-hal closes it on failure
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
    // SAFETY: `hal_tex` came from this same device and matches `wgpu_desc`
    // (size, format, sample count; TEXTURE_BINDING matches the hal RESOURCE
    // usage). UNINITIALIZED is the fresh VkImage's true state -- it was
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
