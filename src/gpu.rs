//! cross-cutting wgpu state. owned by the daemon across requests and by
//! one-shot invocations for the lifetime of a single capture. the picker
//! consumes `Prewarmed` to build its UI pipeline; the stitch paths
//! consume it to build their offscreen render target; the capture backend
//! gets queried for dmabuf modifier support through `dmabuf_modifier_query`

use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use anyhow::{Context, Result, anyhow};

use crate::picker::render::{PICKER_SHADER, PickerResources, build_picker_resources};
use crate::stitch::{STITCH_SHADER, StitchResources, build_stitch_resources};

/// windowless wgpu state. the inner handles are cheap to clone (wgpu is
/// Arc-backed); the daemon keeps one for the process lifetime so picker
/// invocations skip the vulkan-loader + adapter-select walk
pub(crate) struct Prewarmed {
    pub(crate) instance: wgpu::Instance,
    pub(crate) adapter: wgpu::Adapter,
    pub(crate) device: wgpu::Device,
    pub(crate) queue: wgpu::Queue,
    /// persisted driver pipeline cache; `None` if unsupported or unwritable
    pub(crate) pipeline_cache: Option<wgpu::PipelineCache>,
    /// shared stitch pipeline + BGL + sampler, built once so per-request
    /// paths (create_stitch, create_picker_state) clone handles instead of
    /// rebuilding
    pub(crate) stitch_resources: StitchResources,
    /// shared picker shader + render pipeline pre-built against the
    /// prewarmed surface format, so create_picker_state clones a handle
    /// instead of building. `None` on the one-shot stitch paths that don't
    /// open the picker; create_picker_state then builds it on demand
    pub(crate) picker_resources: Option<PickerResources>,
    /// staging buffers (`MAP_READ | COPY_DST`) recycled across stitches.
    /// a repeating-shape workload (the daemon serving the same full-desktop
    /// screenshot) reuses the buffer instead of re-mmapping ~96 MB
    pub(crate) staging_pool: Arc<StagingBufferPool>,
}

/// pool of `MAP_READ | COPY_DST` staging buffers indexed by exact byte
/// size. acquire pulls a free buffer or allocates one; release returns it
/// unless the pool is at capacity. for the daemon's same-layout-each-
/// request pattern, where the full-desktop path wants a 96 MB buffer
pub(crate) struct StagingBufferPool {
    device: wgpu::Device,
    free: Mutex<Vec<wgpu::Buffer>>,
    /// at most this many free buffers. one or two distinct sizes are
    /// typical (full-desktop vs single-display), so 8 is ample headroom
    capacity: usize,
}

impl StagingBufferPool {
    pub(crate) const fn new(device: wgpu::Device, capacity: usize) -> Self {
        Self {
            device,
            free: Mutex::new(Vec::new()),
            capacity,
        }
    }

    /// pull a buffer of exactly `size` bytes, falling back to a fresh
    /// allocation if no match is in the pool
    pub(crate) fn acquire(&self, size: u64) -> wgpu::Buffer {
        {
            let mut free = self.free.lock().expect("staging pool mutex");
            if let Some(idx) = free.iter().position(|b| b.size() == size) {
                return free.swap_remove(idx);
            }
        }
        self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("stitch-staging-pooled"),
            size,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        })
    }

    /// return a buffer to the pool. caller must have called `unmap()`
    /// already so the next acquire gets a buffer in COPY_DST state
    pub(crate) fn release(&self, buf: wgpu::Buffer) {
        let mut free = self.free.lock().expect("staging pool mutex");
        if free.len() < self.capacity {
            free.push(buf);
        }
        // over capacity -> drop releases the backing mmap
    }
}

pub(crate) fn prewarm(needs_picker: bool) -> Result<Prewarmed> {
    pollster::block_on(async {
        let instance_desc = wgpu::InstanceDescriptor::new_without_display_handle_from_env();
        #[cfg(target_os = "windows")]
        let instance_desc = wgpu::InstanceDescriptor {
            backends: if std::env::var_os("WGPU_BACKEND").is_none() {
                wgpu::Backends::DX12
            } else {
                instance_desc.backends
            },
            // release builds drop the d3d12 debug/validation layers, which slow
            // wgpu's per-adapter device probing inside request_adapter
            flags: if cfg!(debug_assertions) {
                instance_desc.flags
            } else {
                wgpu::InstanceFlags::empty()
            },
            ..instance_desc
        };
        let instance = wgpu::Instance::new(instance_desc);
        let adapter = instance
            .request_adapter(&wgpu::RequestAdapterOptions {
                power_preference: wgpu::PowerPreference::HighPerformance,
                compatible_surface: None,
                force_fallback_adapter: false,
                // limit bucketing is a browser fingerprinting mitigation;
                // big stitch outputs want the adapter's real limits
                apply_limit_buckets: false,
            })
            .await
            .context("no compatible gpu adapter found")?;

        // keep the optional features the adapter actually has: PIPELINE_CACHE
        // persists driver-compiled pipelines across runs,
        // VULKAN_EXTERNAL_MEMORY_DMA_BUF gates zero-copy dmabuf import (wgpu
        // wires up the vulkan external-memory + drm-format-modifier
        // extensions). adapters without them don't advertise the feature and
        // capture falls back to shm
        let required_features = adapter.features()
            & (wgpu::Features::PIPELINE_CACHE | wgpu::Features::VULKAN_EXTERNAL_MEMORY_DMA_BUF);
        // full adapter limits: big stitch outputs need
        // max_texture_dimension_2d above wgpu's downlevel default
        let device_desc = wgpu::DeviceDescriptor {
            required_features,
            required_limits: adapter.limits(),
            ..Default::default()
        };
        let (device, queue) = adapter
            .request_device(&device_desc)
            .await
            .map_err(|e| anyhow!("request_device: {e}"))?;
        let pipeline_cache = load_pipeline_cache(&device, &adapter);
        let stitch_resources = build_stitch_resources(&device, pipeline_cache.as_ref());
        // the picker pipeline's fragment shader dominates the pipeline build
        // (~65ms vs ~6ms for stitch). one-shot stitch paths never use it and
        // dx12 has no on-disk pipeline cache, so build it only when the plan
        // will open the picker
        let picker_resources = needs_picker.then(|| {
            build_picker_resources(
                &device,
                &stitch_resources.pipeline_layout,
                pipeline_cache.as_ref(),
            )
        });
        // persist after both pipelines build so the next cold start reuses
        // the cache instead of recompiling
        if let Some(cache) = pipeline_cache.as_ref() {
            save_pipeline_cache(cache, &adapter);
        }
        let staging_pool = Arc::new(StagingBufferPool::new(device.clone(), 8));
        Ok(Prewarmed {
            instance,
            adapter,
            device,
            queue,
            pipeline_cache,
            stitch_resources,
            picker_resources,
            staging_pool,
        })
    })
}

/// handle to the background wgpu-init thread. [`Self::wait`] joins it
pub struct Prewarm {
    handle: JoinHandle<Result<Prewarmed>>,
}

impl Prewarm {
    pub fn wait(self) -> Result<Prewarmed> {
        self.handle
            .join()
            .map_err(|_| anyhow!("wgpu prewarm thread panicked"))?
    }
}

/// spawn wgpu init on a background thread so the vulkan-loader + adapter
/// selection overlaps with capture-backend setup. `needs_picker` gates
/// building the picker render pipeline: `true` for the picker plan and the
/// daemon (which serves any later request), `false` for one-shot stitch
pub fn start_prewarm(needs_picker: bool) -> Prewarm {
    Prewarm {
        handle: std::thread::spawn(move || prewarm(needs_picker)),
    }
}

/// build the modifier-query closure a `GpuPreferred` capture request
/// carries, from the wgpu device. lives here so the capture trait stays
/// free of wgpu types. on non-linux backends nobody calls it, so the
/// closure returns an empty list
pub(crate) fn dmabuf_modifier_query(warmed: &Prewarmed) -> impl Fn(u32) -> Vec<u64> + use<> {
    #[cfg(target_os = "linux")]
    {
        let device = warmed.device.clone();
        move |fcc: u32| crate::capture::dmabuf::driver_supported_modifiers(&device, fcc)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = warmed;
        |_fcc: u32| Vec::new()
    }
}

/// stable per-(adapter, shader-set) cache file. `None` if no cache dir.
/// bump the `"v1"` tag below when pipeline create-info (formats, blend,
/// topology) changes in a way that invalidates the on-disk cache
fn pipeline_cache_path(adapter: &wgpu::Adapter) -> Option<std::path::PathBuf> {
    use std::hash::{Hash, Hasher};
    let adapter_key = wgpu::util::pipeline_cache_key(&adapter.get_info())?;
    let shader_hash = {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        PICKER_SHADER.hash(&mut h);
        STITCH_SHADER.hash(&mut h);
        "v1".hash(&mut h);
        h.finish()
    };
    let cache_dir = std::env::var_os("XDG_CACHE_HOME")
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| std::path::PathBuf::from(h).join(".cache")))?
        .join(crate::NAME);
    let _ = std::fs::create_dir_all(&cache_dir);
    Some(cache_dir.join(format!(
        "pipeline-cache-{adapter_key}-{shader_hash:016x}.bin"
    )))
}

/// try to build a `PipelineCache` from a previously-saved file. returns
/// `None` if the feature isn't enabled, the file doesn't exist or can't be
/// read, or `create_pipeline_cache` rejects it
fn load_pipeline_cache(
    device: &wgpu::Device,
    adapter: &wgpu::Adapter,
) -> Option<wgpu::PipelineCache> {
    if !device.features().contains(wgpu::Features::PIPELINE_CACHE) {
        return None;
    }
    let path = pipeline_cache_path(adapter)?;
    let data = std::fs::read(&path).ok();
    // SAFETY: `data` is either bytes we wrote ourselves via `get_data()` in
    // a previous run on this machine, or `None`. wgpu/Vulkan validates the
    // header internally and falls back to an empty cache on mismatch (we
    // pass `fallback: true`); the worst case is a wasted load attempt
    let cache = unsafe {
        device.create_pipeline_cache(&wgpu::PipelineCacheDescriptor {
            label: Some("yip-pipeline-cache"),
            data: data.as_deref(),
            fallback: true,
        })
    };
    Some(cache)
}

/// best-effort save. `get_data` runs synchronously on the caller's
/// thread; the disk write detaches to a worker so prewarm doesn't pay the
/// I/O. the worker does no driver work, only `fs::write`, so it can
/// outlive prewarm and die with the process (no NVIDIA cleanup race, see
/// [[nvidia-prewarm-hang]]). a partial write from a mid-flight exit is
/// recovered next start: `create_pipeline_cache` falls back to empty on
/// bad data
pub(crate) fn save_pipeline_cache(cache: &wgpu::PipelineCache, adapter: &wgpu::Adapter) {
    let Some(data) = cache.get_data() else { return };
    let Some(path) = pipeline_cache_path(adapter) else {
        return;
    };
    std::thread::spawn(move || {
        let _ = std::fs::write(&path, &data);
    });
}
