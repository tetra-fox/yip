//! cross-cutting wgpu state. owned by the daemon across requests and by
//! one-shot invocations for the lifetime of a single capture. the picker
//! consumes `Prewarmed` to build its UI pipeline; the stitch paths
//! consume it to build their offscreen render target; the capture backend
//! gets queried for dmabuf modifier support through `dmabuf_modifier_query`

use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use anyhow::{Context, Result, anyhow};

use crate::picker::render::{PICKER_SHADER, PickerResources, build_picker_resources};
use crate::picker::stitch::{STITCH_SHADER, StitchResources, build_stitch_resources};

/// windowless wgpu state. cheap to clone the inner handles (wgpu uses
/// Arc internally); the daemon keeps one of these around for the
/// process lifetime so picker invocations skip the ~30-80ms vulkan-loader
/// + adapter-select walk
pub(crate) struct Prewarmed {
    pub(crate) instance: wgpu::Instance,
    pub(crate) adapter: wgpu::Adapter,
    pub(crate) device: wgpu::Device,
    pub(crate) queue: wgpu::Queue,
    /// persisted driver pipeline cache; `None` if unsupported or unwritable
    pub(crate) pipeline_cache: Option<wgpu::PipelineCache>,
    /// shared stitch pipeline + BGL + sampler. built once here so the
    /// per-request paths (create_stitch, create_picker_state) just clone
    /// handles rather than re-running the pipeline build
    pub(crate) stitch_resources: StitchResources,
    /// shared picker shader + pre-built picker render pipeline against
    /// the prewarmed surface format. lets create_picker_state skip the
    /// pipeline build on the dominant linux path
    pub(crate) picker_resources: PickerResources,
    /// staging buffers (`MAP_READ | COPY_DST`) recycled across stitch
    /// invocations. each one's backing mmap survives a request, so a
    /// repeating-shape workload (e.g. the daemon serving the same full-
    /// desktop screenshot over and over) skips ~96 MB of mmap+munmap
    /// every time
    pub(crate) staging_pool: Arc<StagingBufferPool>,
}

/// pool of `MAP_READ | COPY_DST` staging buffers indexed by exact byte
/// size. acquire pulls a free buffer or allocates one; release puts the
/// buffer back unless the pool is already at capacity. designed for the
/// daemon's "same monitor layout request after request" pattern, where
/// the bare full-desktop path wants a 96 MB buffer each time
pub(crate) struct StagingBufferPool {
    device: wgpu::Device,
    free: Mutex<Vec<wgpu::Buffer>>,
    /// keep at most this many free buffers. for our workload one or two
    /// distinct sizes (full-desktop vs single-display) are typical, so
    /// 8 is plenty of headroom without unbounded growth
    capacity: usize,
}

impl StagingBufferPool {
    pub(crate) fn new(device: wgpu::Device, capacity: usize) -> Self {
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
        // over capacity -> drop, releasing the backing mmap
    }
}

pub(crate) fn prewarm() -> Result<Prewarmed> {
    pollster::block_on(async {
        let instance =
            wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env());
        let adapter = instance
            .request_adapter(&wgpu::RequestAdapterOptions {
                power_preference: wgpu::PowerPreference::HighPerformance,
                compatible_surface: None,
                force_fallback_adapter: false,
            })
            .await
            .context("no compatible gpu adapter found")?;

        // PIPELINE_CACHE: persist driver-compiled pipelines across runs
        let mut required_features = wgpu::Features::empty();
        if adapter.features().contains(wgpu::Features::PIPELINE_CACHE) {
            required_features |= wgpu::Features::PIPELINE_CACHE;
        }
        // full adapter limits -- need max_texture_dimension_2d > 8192 for
        // big stitch outputs (wgpu's downlevel default is too low)
        let device_desc = wgpu::DeviceDescriptor {
            required_features,
            required_limits: adapter.limits(),
            ..Default::default()
        };

        // Linux: open via wgpu-hal so we can push VK_EXT_image_drm_format_modifier
        // for tiled-dmabuf import. Windows (d3d12) and non-Linux skip this --
        // NT shared handles import natively
        #[cfg(target_os = "linux")]
        let extended =
            crate::capture::dmabuf::try_open_device_with_dmabuf_modifier(&adapter, &device_desc);
        #[cfg(not(target_os = "linux"))]
        let extended: Option<(wgpu::Device, wgpu::Queue)> = None;
        let (device, queue) = match extended {
            Some(pair) => pair,
            None => adapter
                .request_device(&device_desc)
                .await
                .map_err(|e| anyhow!("request_device: {e}"))?,
        };
        let pipeline_cache = load_pipeline_cache(&device, &adapter);
        let stitch_resources = build_stitch_resources(&device, pipeline_cache.as_ref());
        let picker_resources = build_picker_resources(
            &device,
            &stitch_resources.pipeline_layout,
            pipeline_cache.as_ref(),
        );
        // persist after both pipelines build so the next cold start picks
        // up the cache entries instead of recompiling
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

/// spawn wgpu init on a background thread. ~30-80ms of vulkan-loader +
/// adapter selection then overlaps with capture-backend setup
pub fn start_prewarm() -> Prewarm {
    Prewarm {
        handle: std::thread::spawn(prewarm),
    }
}

/// build the `Capturer::capture_all` modifier-query closure from the
/// wgpu device. lives here (not in `capture::`) because the wgpu device
/// is a gpu-level resource; the trait stays free of wgpu types. on
/// non-linux backends nobody calls the query, so the closure returns an
/// empty list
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
/// bump the `"v1"` schema tag below when pipeline create-info (formats,
/// blend, topology) changes in a way that invalidates the on-disk cache
fn pipeline_cache_path(adapter: &wgpu::Adapter) -> Option<std::path::PathBuf> {
    use std::hash::{Hash, Hasher};
    let adapter_key = wgpu::util::pipeline_cache_key(&adapter.get_info())?;
    let shader_hash = {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        PICKER_SHADER.hash(&mut h);
        STITCH_SHADER.hash(&mut h);
        // bump this string when pipeline create-info (formats, blend, topology)
        // changes in a way that would invalidate compiled cache entries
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
            label: Some("awrf-pipeline-cache"),
            data: data.as_deref(),
            fallback: true,
        })
    };
    Some(cache)
}

/// best-effort save. driver call (`get_data`) runs synchronously here on
/// the caller's thread; the disk write detaches to a worker so we don't
/// pay the I/O before prewarm returns. the worker does no driver work,
/// only `fs::write`, so it's safe to outlive prewarm and die with the
/// process (no NVIDIA cleanup race -- see [[nvidia-prewarm-hang]]).
/// partial writes from a mid-flight process exit are recovered next
/// start: wgpu's `create_pipeline_cache` falls back to empty on bad data
pub(crate) fn save_pipeline_cache(cache: &wgpu::PipelineCache, adapter: &wgpu::Adapter) {
    let Some(data) = cache.get_data() else { return };
    let Some(path) = pipeline_cache_path(adapter) else {
        return;
    };
    std::thread::spawn(move || {
        let _ = std::fs::write(&path, &data);
    });
}
