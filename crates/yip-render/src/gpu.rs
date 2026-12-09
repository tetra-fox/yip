//! the warmed wgpu device and the pipelines built on it
//!
//! the daemon keeps one [`Prewarmed`] across requests, a one-shot invocation
//! keeps it for a single capture. the picker builds its UI pipeline from it, the
//! stitch paths build their offscreen render target, and the capture backend
//! queries dmabuf modifier support through [`dmabuf_modifier_query`]

use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use anyhow::{Context, Result, bail};

use crate::picker::render::{PICKER_SHADER, PickerResources, build_picker_resources};
use crate::stitch::{STITCH_SHADER, StitchResources, build_stitch_resources};

/// how long one submission, a stitch tile or a recording frame, gets to finish
///
/// a hung driver then fails the request instead of holding the daemon or
/// the pipewire loop
pub(crate) const SUBMISSION_TIMEOUT: Duration = Duration::from_secs(10);

/// what wgpu reported against a device outside any error scope
///
/// validation errors, out-of-memory and a lost device land here instead of
/// in wgpu's default handler, which panics. the first one is kept: later
/// ones are usually its fallout
#[derive(Default)]
pub(crate) struct Faults {
  first: Mutex<Option<String>>,
}

impl Faults {
  fn record(&self, fault: String) {
    tracing::error!("gpu fault: {fault}");
    let mut first = self.first.lock().expect("gpu fault mutex");
    first.get_or_insert(fault);
  }

  /// fails with the first fault reported since the device was built
  pub(crate) fn check(&self) -> Result<()> {
    if let Some(fault) = self.first.lock().expect("gpu fault mutex").as_ref() {
      bail!("the gpu rejected the work: {fault}");
    }
    Ok(())
  }
}

/// windowless wgpu device, queue and prebuilt pipelines
///
/// the inner handles are Arc-backed, so cloning them is cheap. the daemon keeps
/// one for the process lifetime so picker invocations skip the vulkan-loader +
/// adapter-select walk
pub struct Prewarmed {
  pub(crate) instance: wgpu::Instance,
  pub(crate) adapter: wgpu::Adapter,
  pub(crate) device: wgpu::Device,
  pub(crate) queue: wgpu::Queue,
  /// driver pipeline cache persisted across runs
  ///
  /// `None` when the device lacks `PIPELINE_CACHE` or there is no cache path
  pub(crate) pipeline_cache: Option<wgpu::PipelineCache>,
  /// stitch bind group layout, pipeline and sampler
  pub(crate) stitch_resources: StitchResources,
  /// picker shader and pipeline for the prewarmed surface format
  ///
  /// `None` on the one-shot stitch paths that don't open the picker.
  /// create_picker_state then builds them on demand
  pub(crate) picker_resources: Option<PickerResources>,
  /// staging buffers recycled across stitches
  ///
  /// a repeating-shape workload (the daemon serving the same full-desktop
  /// screenshot) reuses the buffer instead of re-mmapping ~96 MB
  pub(crate) staging_pool: Arc<StagingBufferPool>,
  pub(crate) faults: Arc<Faults>,
}

impl Prewarmed {
  /// fails once wgpu has reported a fault on this device
  ///
  /// the work that ran on it since can't be trusted, and the device is
  /// rebuilt before it serves anything else
  pub fn check(&self) -> Result<()> {
    self.faults.check()
  }
}

/// pool of `MAP_READ | COPY_DST` staging buffers
///
/// acquire takes the smallest free buffer at least as large as the request, so
/// the buffers a full-desktop stitch leaves behind also serve later, smaller
/// picker drags
pub(crate) struct StagingBufferPool {
  device: wgpu::Device,
  /// oldest release first
  free: Mutex<Vec<wgpu::Buffer>>,
}

impl StagingBufferPool {
  /// free buffers kept, one per tile in flight
  ///
  /// the stitch keeps at most two tiles in flight (one renders while the other
  /// is copied out)
  const CAPACITY: usize = 2;

  /// the largest buffer the pool keeps
  ///
  /// a three-monitor 4k desktop stitches through about 100 MiB. a tile at
  /// the gpu's texture limit is over a gigabyte, which the daemon would
  /// otherwise hold mapped for the rest of its life after one huge capture
  const MAX_POOLED_BYTES: u64 = 256 << 20;

  pub(crate) const fn new(device: wgpu::Device) -> Self {
    Self {
      device,
      free: Mutex::new(Vec::new()),
    }
  }

  /// takes the smallest pooled buffer of at least `size` bytes
  ///
  /// allocates a fresh one when none is large enough. callers map only
  /// `..size` of it
  pub(crate) fn acquire(&self, size: u64) -> wgpu::Buffer {
    {
      let mut free = self.free.lock().expect("staging pool mutex");
      let best = free
        .iter()
        .enumerate()
        .filter(|(_, b)| b.size() >= size)
        .min_by_key(|(_, b)| b.size())
        .map(|(idx, _)| idx);
      if let Some(idx) = best {
        tracing::trace!(size, "staging buffer reused");
        return free.remove(idx);
      }
    }
    tracing::trace!(size, "staging buffer allocated");
    self.device.create_buffer(&wgpu::BufferDescriptor {
      label: Some("stitch-staging-pooled"),
      size,
      usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
      mapped_at_creation: false,
    })
  }

  /// returns a buffer to the pool
  ///
  /// the caller must have called `unmap()` already so the next acquire gets a
  /// buffer in COPY_DST state
  pub(crate) fn release(&self, buf: wgpu::Buffer) {
    if buf.size() > Self::MAX_POOLED_BYTES {
      tracing::trace!(size = buf.size(), "staging buffer too large to pool, freed");
      return;
    }
    let mut free = self.free.lock().expect("staging pool mutex");
    // a full pool drops its oldest buffer, so the pool follows the sizes
    // recent stitches ask for
    if free.len() == Self::CAPACITY {
      free.remove(0);
    }
    free.push(buf);
  }
}

#[tracing::instrument(
  level = "debug",
  name = "gpu_prewarm",
  skip_all,
  fields(needs_picker = needs_picker)
)]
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
        // limit bucketing is a browser fingerprinting mitigation. big stitch
        // outputs want the adapter's real limits
        apply_limit_buckets: false,
      })
      .await
      .context("no compatible gpu adapter found")?;
    let info = adapter.get_info();
    tracing::debug!(
      name = %info.name,
      backend = ?info.backend,
      device_type = ?info.device_type,
      driver = %info.driver,
      driver_info = %info.driver_info,
      "gpu adapter chosen",
    );

    // keep the optional features the adapter actually has: PIPELINE_CACHE
    // persists driver-compiled pipelines across runs,
    // VULKAN_EXTERNAL_MEMORY_DMA_BUF gates zero-copy dmabuf import (wgpu
    // wires up the vulkan external-memory + drm-format-modifier
    // extensions). adapters without them don't advertise the feature and
    // capture falls back to shm
    let required_features = adapter.features()
      & (wgpu::Features::PIPELINE_CACHE | wgpu::Features::VULKAN_EXTERNAL_MEMORY_DMA_BUF);
    tracing::debug!(
      pipeline_cache = required_features.contains(wgpu::Features::PIPELINE_CACHE),
      dmabuf_import = required_features.contains(wgpu::Features::VULKAN_EXTERNAL_MEMORY_DMA_BUF),
      max_texture_dimension_2d = adapter.limits().max_texture_dimension_2d,
      "gpu device features",
    );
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
      .context("requesting the gpu device")?;
    let faults = Arc::new(Faults::default());
    device.on_uncaptured_error(Arc::new({
      let faults = faults.clone();
      move |e: wgpu::Error| faults.record(e.to_string())
    }));
    device.set_device_lost_callback({
      let faults = faults.clone();
      move |reason, message| {
        // Destroyed is this process dropping the device
        if reason != wgpu::DeviceLostReason::Destroyed {
          faults.record(format!("device lost: {message}"));
        }
      }
    });
    let pipeline_cache = load_pipeline_cache(&device, &adapter);
    let stitch_resources = build_stitch_resources(&device, pipeline_cache.as_ref());
    // the picker pipeline's fragment shader dominates the pipeline build
    // (~65ms vs ~6ms for stitch). one-shot stitch paths never use it and
    // dx12 has no on-disk pipeline cache, so build it only when the plan
    // will open the picker
    let picker_resources = needs_picker.then(|| {
      build_picker_resources(
        &device,
        &stitch_resources.bind_group_layout,
        pipeline_cache.as_ref(),
      )
    });
    // persist after both pipelines build so the next cold start reuses
    // the cache instead of recompiling
    if let Some(cache) = pipeline_cache.as_ref() {
      save_pipeline_cache(cache, &adapter);
    }
    let staging_pool = Arc::new(StagingBufferPool::new(device.clone()));
    Ok(Prewarmed {
      instance,
      adapter,
      device,
      queue,
      pipeline_cache,
      stitch_resources,
      picker_resources,
      staging_pool,
      faults,
    })
  })
}

/// handle to the background wgpu-init thread. [`Self::wait`] joins it
pub struct Prewarm {
  handle: JoinHandle<Result<Prewarmed>>,
}

impl Prewarm {
  pub fn wait(self) -> Result<Prewarmed> {
    // a panic on the prewarm thread is a bug, raised here as it is under the
    // release profile's panic = "abort"
    self
      .handle
      .join()
      .unwrap_or_else(|payload| std::panic::resume_unwind(payload))
  }
}

/// starts wgpu init on a background thread
///
/// the vulkan loader and adapter selection then overlap with capture-backend
/// setup. `needs_picker` gates building the picker render pipeline: `true` for
/// the picker plan and the daemon (which serves any later request), `false` for
/// one-shot stitch
pub fn start_prewarm(needs_picker: bool) -> Prewarm {
  Prewarm {
    handle: std::thread::spawn(move || prewarm(needs_picker)),
  }
}

/// builds the dmabuf modifier query a `GpuPreferred` capture request carries
///
/// lives here so the capture trait stays free of wgpu types. a buffer on a
/// DRM device other than the warmed gpu's gets an empty list, since importing
/// across gpus isn't handled. off linux no backend imports dmabufs, so the
/// closure returns an empty list
pub fn dmabuf_modifier_query(warmed: &Prewarmed) -> impl Fn(Option<u64>, u32) -> Vec<u64> + use<> {
  #[cfg(target_os = "linux")]
  {
    let device = warmed.device.clone();
    let own = yip_capture::driver_drm_devices(&device);
    move |dev: Option<u64>, fcc: u32| {
      if !imports_from(&own, dev) {
        tracing::debug!(dev = ?dev.map(|d| format!("{d:#x}")), "buffer is on another gpu");
        return Vec::new();
      }
      yip_capture::driver_supported_modifiers(&device, fcc)
    }
  }
  #[cfg(not(target_os = "linux"))]
  {
    let _ = warmed;
    |_dev: Option<u64>, _fcc: u32| Vec::new()
  }
}

/// whether a gpu on the DRM nodes `own` can import a dmabuf from `dev`
///
/// yes when either side is unknown, which is all a driver without
/// `VK_EXT_physical_device_drm` or a producer that names no device allows
#[cfg(target_os = "linux")]
fn imports_from(own: &[u64], dev: Option<u64>) -> bool {
  own.is_empty() || dev.is_none_or(|dev| own.contains(&dev))
}

/// returns the pipeline cache file for this adapter and shader set
///
/// `None` when the adapter has no cache key (every backend but Vulkan) or there
/// is no cache dir. bump the `"v1"` tag below when pipeline create-info
/// (formats, blend, topology) changes in a way that invalidates the on-disk cache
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
  // dirs drops a relative XDG_CACHE_HOME but not a relative HOME, which
  // would put the cache under the cwd
  let cache_dir = dirs::cache_dir()
    .filter(|dir| dir.is_absolute())?
    .join(yip_capture::NAME);
  Some(cache_dir.join(format!(
    "pipeline-cache-{adapter_key}-{shader_hash:016x}.bin"
  )))
}

/// builds the driver pipeline cache, seeded from the file a previous run saved
///
/// `None` when the device lacks `PIPELINE_CACHE` or there is no cache path. a
/// missing, unreadable or mismatched file gives an empty cache
fn load_pipeline_cache(
  device: &wgpu::Device,
  adapter: &wgpu::Adapter,
) -> Option<wgpu::PipelineCache> {
  if !device.features().contains(wgpu::Features::PIPELINE_CACHE) {
    tracing::debug!("pipeline cache unsupported by the device");
    return None;
  }
  let Some(path) = pipeline_cache_path(adapter) else {
    tracing::debug!("pipeline cache has no path");
    return None;
  };
  // a missing or unreadable file only means a cold cache
  let data = std::fs::read(&path).ok();
  tracing::debug!(
    path = %path.display(),
    bytes = data.as_ref().map_or(0, Vec::len),
    "pipeline cache loaded",
  );
  // SAFETY: `data` is either bytes we wrote via `get_data()` in a previous run
  // on this machine, or `None`. wgpu/Vulkan validates the header and, with
  // `fallback: true`, falls back to an empty cache on mismatch. the worst case
  // is a wasted load attempt
  let cache = unsafe {
    device.create_pipeline_cache(&wgpu::PipelineCacheDescriptor {
      label: Some("yip-pipeline-cache"),
      data: data.as_deref(),
      fallback: true,
    })
  };
  Some(cache)
}

/// saves the cache to disk without blocking prewarm
///
/// `get_data` runs on the caller's thread and the disk write detaches to a
/// worker. the worker does no driver work, only `fs::write`, so it can outlive
/// prewarm and die with the process without racing NVIDIA's driver cleanup. a
/// partial write from a mid-flight exit is recovered next start:
/// `create_pipeline_cache` falls back to empty on bad data
pub(crate) fn save_pipeline_cache(cache: &wgpu::PipelineCache, adapter: &wgpu::Adapter) {
  let Some(data) = cache.get_data() else { return };
  let Some(path) = pipeline_cache_path(adapter) else {
    return;
  };
  tracing::debug!(path = %path.display(), bytes = data.len(), "pipeline cache saving");
  std::thread::spawn(move || {
    let written = path
      .parent()
      .map_or(Ok(()), std::fs::create_dir_all)
      .and_then(|()| std::fs::write(&path, &data));
    // the cache only speeds up the next start, so a failed write only logs
    if let Err(e) = written {
      tracing::debug!("saving pipeline cache to {}: {e}", path.display());
    }
  });
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
  use super::imports_from;

  #[test]
  fn only_a_known_other_device_is_refused() {
    let own = [0xe280, 0xe200];
    assert!(imports_from(&own, Some(0xe280)));
    assert!(imports_from(&own, Some(0xe200)), "the primary node counts");
    assert!(!imports_from(&own, Some(0xe281)));
    // neither side can be refused on what it doesn't say
    assert!(imports_from(&own, None));
    assert!(imports_from(&[], Some(0xe281)));
  }
}
