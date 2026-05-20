//! Zero-copy DMA-BUF capture support.
//!
//! Two responsibilities:
//! 1. Allocate dmabuf-backed buffers via gbm on the DRM render node the
//!    compositor advertised (see [`Allocator`] and [`DmabufHandle`]).
//! 2. Import a captured dmabuf fd into wgpu as a sampleable `wgpu::Texture`
//!    without any CPU touch of the pixels (see [`import_to_wgpu`]).
//!
//! Supported:
//! - LINEAR modifier: imports via `vk::ImageTiling::LINEAR`. Works on every
//!   driver without extension support.
//! - Tiled modifiers (Intel X-tile, AMD DCC, NVIDIA Block-Linear, etc.):
//!   imports via `vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT` with an explicit
//!   plane layout. Requires `VK_EXT_image_drm_format_modifier`, which
//!   `try_open_device_with_dmabuf_modifier` injects at device-creation time
//!   when the picker calls it during prewarm.
//! - Single-plane RGBA-style formats (XRGB/ARGB/XBGR/ABGR 8888).
//!
//! Not supported:
//! - Multi-plane (YUV) formats - filtered out at modifier query time.
//! - Compositors that don't advertise dmabuf (caller falls back to shm).
//!
//! Sync model: relies on implicit dma-resv synchronization. The compositor
//! finishes writing before signaling `Ready` (wayland.rs awaits this); the
//! kernel's per-dmabuf reservation fence makes that write visible to the
//! next reader (Vulkan). Works on Mesa universally and on NVIDIA's
//! proprietary driver from ~545+.
//!
//! Caller is responsible for whole-batch fallback to the shm path on any
//! failure here; this module never silently degrades.

use std::os::fd::{AsFd, AsRawFd, IntoRawFd, OwnedFd};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use ash::vk;
use drm_fourcc::{DrmFourcc, DrmModifier};
use gbm::{BufferObject, BufferObjectFlags, Device as GbmDevice};

use crate::NAME;

// `BufferObject` is used as a return type by `Allocator::allocate`; the
// caller (wayland.rs) extracts fds from it and drops it before constructing
// a `DmabufHandle`. See the note on `DmabufHandle` about kernel refcounts.

/// `DRM_FORMAT_MOD_INVALID` -- "no explicit modifier, driver picks"
const DRM_FORMAT_MOD_INVALID: u64 = 0x00ff_ffff_ffff_ffff;
/// `DRM_FORMAT_MOD_LINEAR == 0`
const DRM_FORMAT_MOD_LINEAR: u64 = 0;

/// owned, ready-to-import description of a dmabuf the compositor has written
/// into. `fd` is consumed by `import_to_wgpu` (passed into `vkAllocateMemory`
/// which takes ownership on success).
///
/// no gbm BufferObject is held here. dmabufs are kernel-refcounted via their
/// fds. once we extract a fd from the BO at allocation time, the BO's
/// userspace bookkeeping is irrelevant to memory liveness. the compositor's
/// wl_buffer dup keeps the memory alive across the capture, then this `fd`
/// keeps it alive until `vkAllocateMemory` consumes it, then Vulkan's
/// internal fd keeps it alive until the wgpu texture is dropped
pub struct DmabufHandle {
    pub fd: OwnedFd,
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub offset: u32,
    pub fourcc: u32,
    pub modifier: u64,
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

type AllocAttempt<'a> =
    Box<dyn Fn(&GbmDevice<std::fs::File>) -> std::io::Result<BufferObject<()>> + 'a>;

/// gbm allocator pinned to a specific DRM render node. built once per
/// capturer. cheap to keep around across captures
pub struct Allocator {
    gbm: GbmDevice<std::fs::File>,
}

impl Allocator {
    /// open the DRM node `dev` (a `dev_t` major/minor packed into a u64, as
    /// emitted by ext-image-copy-capture's `DmabufDevice` event) and wrap it
    /// in a gbm device. we scan /dev/dri and match by `st_rdev` instead of
    /// decoding the dev_t with libc::major/minor. linux's encoding isn't the
    /// obvious shift so this way we don't have to reimplement libc.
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

    /// allocate a dmabuf of the given size + format, restricted to one of
    /// the modifiers in `modifiers`. returns the gbm BufferObject. the
    /// caller checks `bo.modifier()` to find out which one gbm/driver picked.
    /// `modifiers` should be the intersection of (compositor-advertised) and
    /// (vulkan-driver-supported) -- we don't filter further here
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
        // try the modifier-aware API first (with then without RENDERING flag).
        // fall back to LINEAR-flag if both fail and LINEAR is in the list
        let attempts: Vec<(&str, AllocAttempt<'_>)> = vec![
            (
                "with_modifiers2(modifiers, RENDERING)",
                Box::new(|gbm| {
                    gbm.create_buffer_object_with_modifiers2::<()>(
                        width,
                        height,
                        format,
                        mods_iter(),
                        BufferObjectFlags::RENDERING,
                    )
                }),
            ),
            (
                "with_modifiers(modifiers)",
                Box::new(|gbm| {
                    gbm.create_buffer_object_with_modifiers::<()>(
                        width,
                        height,
                        format,
                        mods_iter(),
                    )
                }),
            ),
        ];
        let mut last_err = None;
        for (name, attempt) in &attempts {
            match attempt(&self.gbm) {
                Ok(bo) => {
                    let m: u64 = bo.modifier().into();
                    // INVALID means "implicit, driver picked" - we can't
                    // pass that to Vulkan's explicit-modifier import path,
                    // so reject and try a stricter API.
                    if m != DRM_FORMAT_MOD_INVALID && modifiers.contains(&m) {
                        return Ok(bo);
                    }
                    last_err = Some(anyhow!(
                        "gbm `{name}` returned modifier {m:#x} not in requested list"
                    ));
                }
                Err(e) => {
                    last_err = Some(anyhow!("gbm `{name}` failed: {e}"));
                }
            }
        }
        Err(last_err.unwrap_or_else(|| anyhow!("no gbm allocation strategy worked"))).with_context(
            || {
                format!(
                    "gbm could not allocate {width}x{height} {format:?} with any of {} modifiers",
                    modifiers.len()
                )
            },
        )
    }

    /// borrow the gbm device's fd, for callers that want to do their own
    /// drm-side queries (we currently don't)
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
        let meta = match entry.metadata() {
            Ok(m) => m,
            Err(_) => continue,
        };
        if meta.rdev() == dev {
            return Ok(entry.path());
        }
    }
    bail!("no /dev/dri entry has rdev {dev:#x}")
}

/// map a DRM fourcc to the wgpu + vulkan format pair that interprets the
/// dmabuf's byte layout correctly. returns `(wgpu_format, vk_format)`.
///
/// memory byte order for each DRM format (little-endian word, LSB first):
/// - `XR24 / AR24` (XRGB8888 / ARGB8888): B, G, R, [X|A]
/// - `XB24 / AB24` (XBGR8888 / ABGR8888): R, G, B, [X|A]
///
/// we pick the `_UNORM_SRGB` variant so sampling does sRGB-decode-on-read,
/// matching the existing shm pipeline (which reorders bytes on the CPU
/// and uploads into `Rgba8UnormSrgb`)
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

/// pick a (fourcc, modifier-intersection) pair from the compositor's offered
/// list, given the vulkan driver's per-format supported-modifier table.
/// returns `(fourcc, intersection_modifiers)`. the intersection is the actual
/// list to pass to gbm. gbm/driver picks one when allocating.
///
/// we prefer the same fourcc order as the shm path. INVALID is dropped from
/// the intersection -- Vulkan's explicit-modifier import can't use it. LINEAR
/// is kept (lets older drivers without modifier support still work)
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
        // intersection (drop INVALID; it's a wildcard, not a real layout)
        let intersection: Vec<u64> = comp_mods
            .iter()
            .filter(|m| **m != DRM_FORMAT_MOD_INVALID)
            .filter(|m| drv.contains(m))
            .copied()
            .collect();
        if !intersection.is_empty() {
            return Some((*fourcc, intersection));
        }
        // last-ditch: if the compositor said INVALID (implicit), and the
        // driver supports LINEAR for this format, try LINEAR. some
        // compositor/driver combos write LINEAR when given INVALID.
        if comp_mods.contains(&DRM_FORMAT_MOD_INVALID) && drv.contains(&DRM_FORMAT_MOD_LINEAR) {
            return Some((*fourcc, vec![DRM_FORMAT_MOD_LINEAR]));
        }
    }
    None
}

/// open the wgpu device via wgpu-hal so we can push
/// `VK_EXT_image_drm_format_modifier`. returns `None` (-> caller uses
/// `adapter.request_device`) when the backend isn't vulkan or the extension
/// isn't supported. the extension is the gate for importing tiled-modifier
/// dmabufs (most compositors advertise only tiled)
pub fn try_open_device_with_dmabuf_modifier(
    adapter: &wgpu::Adapter,
    desc: &wgpu::DeviceDescriptor<'_>,
) -> Option<(wgpu::Device, wgpu::Queue)> {
    use wgpu::hal::api::Vulkan;
    // SAFETY: we never store the guard across the open_with_callback call;
    // the resulting OpenDevice owns its own raw vk handles independently
    let hal_adapter = unsafe { adapter.as_hal::<Vulkan>() }?;
    if !hal_adapter
        .physical_device_capabilities()
        .supports_extension(ash::ext::image_drm_format_modifier::NAME)
    {
        return None;
    }
    let memory_hints = wgpu::MemoryHints::Performance;
    let open_device = unsafe {
        hal_adapter.open_with_callback(
            desc.required_features,
            &desc.required_limits,
            &memory_hints,
            Some(Box::new(
                |args: wgpu::hal::vulkan::CreateDeviceCallbackArgs<'_, '_, '_>| {
                    args.extensions
                        .push(ash::ext::image_drm_format_modifier::NAME);
                },
            )),
        )
    };
    drop(hal_adapter);
    let open_device = match open_device {
        Ok(d) => d,
        Err(e) => {
            eprintln!(
                "{NAME}: open_with_callback failed ({e}); falling back to \
                 wgpu device init without VK_EXT_image_drm_format_modifier"
            );
            return None;
        }
    };
    match unsafe { adapter.create_device_from_hal::<Vulkan>(open_device, desc) } {
        Ok((device, queue)) => Some((device, queue)),
        Err(e) => {
            eprintln!(
                "{NAME}: create_device_from_hal failed ({e}); falling back to \
                 wgpu device init"
            );
            None
        }
    }
}

/// query the vulkan driver's list of supported DRM format modifiers for a
/// given (fourcc) image format, on this wgpu device. requires
/// `VK_EXT_image_drm_format_modifier` to be enabled -- without it, returns
/// just `[LINEAR]` as the only safe assumption.
///
/// implementation: vkGetPhysicalDeviceFormatProperties2 with
/// VkDrmFormatModifierPropertiesListEXT chained, called twice -- first to
/// learn the count, then to actually fill the array. the driver populates
/// modifier + plane_count + tiling_features per entry. we keep only the
/// modifier value (we filter for single-plane elsewhere)
pub fn driver_supported_modifiers(device: &wgpu::Device, fourcc: u32) -> Vec<u64> {
    use wgpu::hal::api::Vulkan;
    let Ok((_, vk_format)) = formats_for(fourcc) else {
        return Vec::new();
    };
    // SAFETY: `as_hal` requires the caller not to break wgpu's encapsulation
    // around the returned hal handles. We only call read-only query methods
    // on the guard and never store the guard or borrowed handles past the
    // `drop(hal_dev)` below.
    let hal_dev = match unsafe { device.as_hal::<Vulkan>() } {
        Some(d) => d,
        None => return vec![DRM_FORMAT_MOD_LINEAR],
    };
    let exts = hal_dev.enabled_device_extensions();
    if !exts.contains(&ash::ext::image_drm_format_modifier::NAME) {
        return vec![DRM_FORMAT_MOD_LINEAR];
    }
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
        // require SAMPLED_IMAGE_BIT (we only sample these textures)
        .filter(|p| {
            p.drm_format_modifier_tiling_features
                .contains(vk::FormatFeatureFlags::SAMPLED_IMAGE)
        })
        // single-plane formats only (8888 RGBA-style - multi-plane would be
        // YUV-style and we don't handle those yet anyway)
        .filter(|p| p.drm_format_modifier_plane_count == 1)
        .map(|p| p.drm_format_modifier)
        .collect()
}

/// import a captured dmabuf fd into wgpu as a sampleable Texture. consumes
/// `handle.fd`. the returned Texture's underlying VkImage is owned by
/// wgpu-hal (destroyed when the Texture drops). the VkDeviceMemory is freed
/// by our drop_callback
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

    let (wgpu_format, vk_format) = formats_for(fourcc)?;

    // SAFETY: `as_hal` requires the caller not to break wgpu's encapsulation.
    // We only clone the underlying ash handles (cheap Arc bumps) and drop
    // the guard before doing anything else; the cloned handles outlive the
    // guard because they're independent Arcs to the same vk objects.
    let hal_dev = unsafe { device.as_hal::<wgpu::hal::api::Vulkan>() }
        .context("wgpu device is not vulkan-backed; dmabuf import requires the vulkan backend")?;
    let raw_device: ash::Device = hal_dev.raw_device().clone();
    let raw_phys = hal_dev.raw_physical_device();
    let raw_instance: ash::Instance = hal_dev.shared_instance().raw_instance().clone();
    drop(hal_dev);

    // 1. Create the VkImage. Two paths:
    //    - LINEAR modifier: vk::ImageTiling::LINEAR. Works without the
    //      VK_EXT_image_drm_format_modifier extension. Used as fallback.
    //    - Anything else (tiled): vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT
    //      with VkImageDrmFormatModifierExplicitCreateInfoEXT chained,
    //      describing the per-plane layout gbm gave us. Requires the
    //      extension (we inject it at device creation in prewarm()).
    let plane_layout = vk::SubresourceLayout {
        offset: offset as u64,
        size: 0,
        row_pitch: stride as u64,
        array_pitch: 0,
        depth_pitch: 0,
    };
    let mut external_info = vk::ExternalMemoryImageCreateInfo::default()
        .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
    let mut modifier_info = vk::ImageDrmFormatModifierExplicitCreateInfoEXT::default()
        .drm_format_modifier(modifier)
        .plane_layouts(std::slice::from_ref(&plane_layout));
    let tiling = if modifier == DRM_FORMAT_MOD_LINEAR {
        vk::ImageTiling::LINEAR
    } else {
        vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT
    };
    let mut image_info = vk::ImageCreateInfo::default()
        .image_type(vk::ImageType::TYPE_2D)
        .format(vk_format)
        .extent(vk::Extent3D {
            width,
            height,
            depth: 1,
        })
        .mip_levels(1)
        .array_layers(1)
        .samples(vk::SampleCountFlags::TYPE_1)
        .tiling(tiling)
        .usage(vk::ImageUsageFlags::SAMPLED)
        .sharing_mode(vk::SharingMode::EXCLUSIVE)
        .initial_layout(vk::ImageLayout::UNDEFINED)
        .push_next(&mut external_info);
    if modifier != DRM_FORMAT_MOD_LINEAR {
        image_info = image_info.push_next(&mut modifier_info);
    }
    // SAFETY: `raw_device` is a valid ash::Device cloned from a live wgpu
    // hal vulkan device. `image_info` is fully populated via the builder
    // pattern; its pNext chain (`external_info`, optional `modifier_info`)
    // contains types that impl `ExtendsImageCreateInfo` in ash (compile-time
    // checked). On error, no image is created and we propagate.
    let vk_image = unsafe { raw_device.create_image(&image_info, None) }
        .map_err(|e| anyhow!("vkCreateImage: {e}"))?;

    // From here on, any error must destroy vk_image before returning.
    let result = (|| -> Result<wgpu::Texture> {
        // SAFETY: `vk_image` was just created from `raw_device` and not
        // destroyed yet.
        let mem_req = unsafe { raw_device.get_image_memory_requirements(vk_image) };

        // Query which memory types are compatible with the dmabuf fd. Intersect
        // with the image's required type bits. The fd loader's `Device::new`
        // wires up the function pointers from the already-enabled extension.
        // vkGetMemoryFdPropertiesKHR does NOT take ownership of the fd
        // (unlike vkAllocateMemory below), so we pass a borrowed dup and
        // let it close on scope exit.
        let fd_loader = ash::khr::external_memory_fd::Device::new(&raw_instance, &raw_device);
        let mut fd_props = vk::MemoryFdPropertiesKHR::default();
        let fd_for_query: OwnedFd = fd.as_fd().try_clone_to_owned()?;
        // SAFETY: `fd_loader` was built from the same device we're querying;
        // `fd_for_query` is a valid dmabuf fd we own for the duration of this
        // call (closes when `fd_for_query` drops below); `fd_props` is a
        // mutable, properly-initialized output struct.
        unsafe {
            fd_loader.get_memory_fd_properties(
                vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT,
                fd_for_query.as_raw_fd(),
                &mut fd_props,
            )
        }
        .map_err(|e| anyhow!("vkGetMemoryFdPropertiesKHR: {e}"))?;
        drop(fd_for_query); // explicit: close before vkAllocateMemory consumes the original

        let allowed = mem_req.memory_type_bits & fd_props.memory_type_bits;
        if allowed == 0 {
            bail!(
                "no vulkan memory type is compatible with both this image \
                 (bits {:#x}) and this dmabuf fd (bits {:#x})",
                mem_req.memory_type_bits,
                fd_props.memory_type_bits,
            );
        }
        let mem_type = find_memory_type(&raw_instance, raw_phys, allowed)
            .context("no allowed memory type found")?;

        // Import the dmabuf fd. ImportMemoryFdInfoKHR consumes the fd ONLY on
        // success - if vkAllocateMemory returns an error, the fd is still
        // ours. We move it out of OwnedFd to raw form right before the call
        // so a successful return leaves nothing for OwnedFd's Drop to close.
        let raw_fd = fd.into_raw_fd();
        let mut import = vk::ImportMemoryFdInfoKHR::default()
            .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT)
            .fd(raw_fd);
        // Dedicated allocation is required by many drivers for external
        // images (Intel ANV in particular). Always include it.
        let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().image(vk_image);
        let alloc_info = vk::MemoryAllocateInfo::default()
            .allocation_size(mem_req.size)
            .memory_type_index(mem_type)
            .push_next(&mut import)
            .push_next(&mut dedicated);

        // SAFETY: `alloc_info` is fully populated via the builder pattern;
        // `import` and `dedicated` in its pNext chain are extension types
        // ash compile-time-verifies via `ExtendsMemoryAllocateInfo`.
        // CRITICAL: on Ok, Vulkan takes ownership of `raw_fd` per
        // VK_KHR_external_memory_fd; on Err, ownership stays with us - the
        // Err arm below closes it. Don't add an early return between
        // `into_raw_fd` and this match without also closing `raw_fd`.
        let vk_memory = match unsafe { raw_device.allocate_memory(&alloc_info, None) } {
            Ok(m) => m,
            Err(e) => {
                // SAFETY: vkAllocateMemory returned Err, so the import did
                // NOT take ownership of `raw_fd`. It's a valid fd we own
                // and haven't closed anywhere else; close exactly once here.
                unsafe { libc::close(raw_fd) };
                bail!("vkAllocateMemory (dmabuf import): {e}");
            }
        };

        // SAFETY: `vk_image` is alive and not yet bound (this is the only
        // bind call for it); `vk_memory` was just allocated above with the
        // dedicated-allocation flag pointing at this image, no other use.
        // Offset 0 is valid for a dedicated allocation.
        if let Err(e) = unsafe { raw_device.bind_image_memory(vk_image, vk_memory, 0) } {
            // SAFETY: bind failed, so `vk_memory` isn't bound to anything
            // and no GPU work can reference it. Free exactly once before
            // the outer cleanup destroys `vk_image`.
            unsafe { raw_device.free_memory(vk_memory, None) };
            bail!("vkBindImageMemory: {e}");
        }

        // 2. Hand off to wgpu-hal as an externally-owned image + memory.
        //    The drop_callback runs when wgpu drops the Texture, after
        //    wgpu-hal has destroyed the VkImage - at which point we free
        //    the VkDeviceMemory ourselves.
        let hal_desc = wgpu::hal::TextureDescriptor {
            label: Some(label),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu_format,
            usage: wgpu::TextureUses::RESOURCE,
            memory_flags: wgpu::hal::MemoryFlags::empty(),
            view_formats: vec![],
        };
        let raw_dev_for_drop = raw_device.clone();
        // SAFETY (inside closure): runs after wgpu drops the Texture, which
        // happens after wgpu-hal has destroyed the underlying VkImage (since
        // we pass `TextureMemory::External`). At that point `vk_memory` is
        // unreferenced and no GPU work can use it, so free is safe.
        let drop_cb: wgpu::hal::DropCallback =
            Box::new(move || unsafe { raw_dev_for_drop.free_memory(vk_memory, None) });

        // SAFETY (whole block): `as_hal` returns a guard live for this scope;
        // `texture_from_raw` requires `vk_image` to match `hal_desc` (which
        // we built with the same dimensions/format/usage used in
        // vkCreateImage), and requires us to handle memory cleanup when
        // `TextureMemory::External` is used - `drop_cb` does that. The image
        // is alive and bound to `vk_memory` at this point.
        //
        // Failure path: if `as_hal` returns None (device unexpectedly lost
        // vulkan support since the top of the function), `drop_cb` is dropped
        // without running and we must free `vk_memory` ourselves before
        // bailing. The outer cleanup destroys `vk_image`.
        let hal_tex = unsafe {
            let Some(hal_dev) = device.as_hal::<wgpu::hal::api::Vulkan>() else {
                raw_device.free_memory(vk_memory, None);
                bail!("device lost vulkan backend between as_hal calls");
            };
            hal_dev.texture_from_raw(
                vk_image,
                &hal_desc,
                Some(drop_cb),
                wgpu::hal::vulkan::TextureMemory::External,
            )
        };

        let wgpu_desc = wgpu::TextureDescriptor {
            label: Some(label),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu_format,
            usage: wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        };
        // SAFETY: `hal_tex` was just created from this same wgpu device's
        // vulkan backend; `wgpu_desc` describes the same image attributes
        // (size, format, sample count) as the `vk::ImageCreateInfo` and the
        // `hal::TextureDescriptor` above. `usage: TEXTURE_BINDING` matches
        // the SAMPLED usage we declared at vkCreateImage time.
        let texture = unsafe {
            device.create_texture_from_hal::<wgpu::hal::api::Vulkan>(hal_tex, &wgpu_desc)
        };
        Ok(texture)
    })();

    if result.is_err() {
        // SAFETY: closure returned Err before texture_from_raw could wrap
        // `vk_image` into a hal::Texture, so wgpu-hal never took ownership.
        // The image is still ours to destroy; no GPU work references it
        // (we never recorded any commands using it).
        unsafe { raw_device.destroy_image(vk_image, None) };
    }
    result
}

fn find_memory_type(
    instance: &ash::Instance,
    phys: vk::PhysicalDevice,
    allowed_bits: u32,
) -> Option<u32> {
    // SAFETY: `instance` and `phys` are valid (passed in from a live wgpu
    // hal vulkan device by the caller). The query writes a fixed-size struct.
    let props = unsafe { instance.get_physical_device_memory_properties(phys) };
    // Any compatible type is acceptable for an imported dmabuf - we don't
    // need HOST_VISIBLE etc.; the GPU samples it directly. Prefer
    // DEVICE_LOCAL when offered, but accept whatever the driver gives us.
    let mut fallback = None;
    for i in 0..props.memory_type_count {
        if allowed_bits & (1 << i) == 0 {
            continue;
        }
        let mt = props.memory_types[i as usize];
        if mt
            .property_flags
            .contains(vk::MemoryPropertyFlags::DEVICE_LOCAL)
        {
            return Some(i);
        }
        fallback.get_or_insert(i);
    }
    fallback
}
