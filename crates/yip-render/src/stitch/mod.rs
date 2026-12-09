//! GPU stitch of captured outputs into one image
//!
//! takes captured outputs (shm uploads or imported dmabufs) and a logical-coord
//! rect, renders the rect into a destination texture and reads it back as RGBA
//! bytes. the picker (drag-release), the no-flag full-desktop capture and
//! explicit-region capture (`-r` / `-R`, may span monitors) use it
//!
//! picker-only state (windows, surfaces, render pipeline) lives in
//! `picker::state` and `picker::render`. this module holds the stitch logic
//! and the resources both paths share

use std::io::Write;

use anyhow::{Context, Result, bail};
use bytemuck::{Pod, Zeroable};

use crate::png::write_png_streaming;
#[cfg(target_os = "linux")]
use yip_capture::BufferTransform;
use yip_capture::{OutputCapture, Picture, Rect};

use crate::gpu::Prewarmed;

mod tile;
mod upload;

use tile::stitch_tile_row;
pub(crate) use upload::{rgba8_texture, upload_screenshots};

/// WGSL source of the stitch shader
///
/// `pub(crate)` so `gpu::pipeline_cache_path` can hash it alongside the picker
/// shader. the on-disk cache must invalidate when either shader's source changes
pub(crate) const STITCH_SHADER: &str = include_str!("../shaders/stitch.wgsl");

/// borrowed view of a [`Stitch`] for [`gpu_stitch`] and [`gpu_stitch_to_png`]
///
/// [`Stitch::stitch_ctx`] builds one, so all three entry paths share the stitch
/// and readback code
pub struct StitchCtx<'a> {
  pub(crate) device: &'a wgpu::Device,
  pub(crate) queue: &'a wgpu::Queue,
  pub(crate) placements: &'a [OutputCapture],
  pub(crate) screenshot_views: &'a [wgpu::TextureView],
  pub(crate) stitch_pipeline: &'a wgpu::RenderPipeline,
  pub(crate) stitch_sampler: &'a wgpu::Sampler,
  pub(crate) bind_group_layout: &'a wgpu::BindGroupLayout,
  pub(crate) staging_pool: &'a crate::gpu::StagingBufferPool,
}

/// owned GPU and capture state for a stitch
///
/// [`create_stitch`] builds one for the full-desktop and explicit-region paths.
/// the picker moves one out of its `PickerState` through `into_stitch_assets`
/// after its UI drops
pub struct Stitch {
  pub(crate) device: wgpu::Device,
  pub(crate) queue: wgpu::Queue,
  pub(crate) placements: Vec<OutputCapture>,
  pub(crate) screenshot_views: Vec<wgpu::TextureView>,
  pub(crate) stitch_pipeline: wgpu::RenderPipeline,
  pub(crate) stitch_sampler: wgpu::Sampler,
  pub(crate) bind_group_layout: wgpu::BindGroupLayout,
  pub(crate) staging_pool: std::sync::Arc<crate::gpu::StagingBufferPool>,
}

impl Stitch {
  pub fn placements(&self) -> &[OutputCapture] {
    &self.placements
  }
  pub fn stitch_ctx(&self) -> StitchCtx<'_> {
    StitchCtx {
      device: &self.device,
      queue: &self.queue,
      placements: &self.placements,
      screenshot_views: &self.screenshot_views,
      stitch_pipeline: &self.stitch_pipeline,
      stitch_sampler: &self.stitch_sampler,
      bind_group_layout: &self.bind_group_layout,
      staging_pool: &self.staging_pool,
    }
  }
}

/// a `dst_clip` that covers the whole target
#[cfg(target_os = "linux")]
pub(crate) const FULL_CLIP: [f32; 4] = [-1.0, 1.0, 1.0, -1.0];

#[repr(C)]
#[derive(Copy, Clone, Pod, Zeroable)]
pub(crate) struct StitchUniforms {
  /// (clip_x_left, clip_y_top, clip_x_right, clip_y_bottom)
  dst_clip: [f32; 4],
  /// (u_left, v_top, u_right, v_bottom) in 0..1
  src_uv: [f32; 4],
  /// nonzero samples the source with u and v swapped, for a rotated buffer
  swap_axes: u32,
  // uniform structs round up to 16 bytes
  _pad: [u32; 3],
}

impl StitchUniforms {
  pub(crate) const fn new(dst_clip: [f32; 4], src_uv: [f32; 4]) -> Self {
    Self {
      dst_clip,
      src_uv,
      swap_axes: 0,
      _pad: [0; 3],
    }
  }

  /// builds a quad over `dst_clip` that shows `screen_rect` of a buffer upright
  ///
  /// the buffer is turned by `transform`. `screen_rect` is (left, top, right,
  /// bottom) in 0..1 of the image as it shows on screen
  #[cfg(target_os = "linux")]
  pub(crate) const fn transformed(
    transform: BufferTransform,
    screen_rect: [f32; 4],
    dst_clip: [f32; 4],
  ) -> Self {
    let m = transform.mapping();
    let [left, top, right, bottom] = screen_rect;
    // the shader swaps the quad's corner before it picks the uv, so with
    // swapped axes the buffer's u runs along the screen's y
    let (u, v) = if m.swap_axes {
      ([top, bottom], [left, right])
    } else {
      ([left, right], [top, bottom])
    };
    let [u0, u1] = if m.mirror_x {
      [1.0 - u[0], 1.0 - u[1]]
    } else {
      u
    };
    let [v0, v1] = if m.mirror_y {
      [1.0 - v[0], 1.0 - v[1]]
    } else {
      v
    };
    Self {
      swap_axes: m.swap_axes as u32,
      ..Self::new(dst_clip, [u0, v0, u1, v1])
    }
  }
}

#[cfg(all(test, target_os = "linux"))]
impl StitchUniforms {
  /// returns the source uv the vertex shader interpolates to at `corner`
  ///
  /// `corner` is a point of the quad in 0..1 from its top-left
  pub(crate) fn sample_at(&self, corner: (f32, f32)) -> (f32, f32) {
    let (cx, cy) = if self.swap_axes != 0 {
      (corner.1, corner.0)
    } else {
      corner
    };
    let [u0, v0, u1, v1] = self.src_uv;
    (u0 + (u1 - u0) * cx, v0 + (v1 - v0) * cy)
  }
}

/// GPU resources every stitch path needs
///
/// the bind group layout (the picker's group 0 too) and the stitch sampler and
/// pipeline. `Clone` is shallow (wgpu handles). built once in
/// [`crate::gpu::prewarm`], cloned per request
#[derive(Clone)]
pub(crate) struct StitchResources {
  pub(crate) bind_group_layout: wgpu::BindGroupLayout,
  pub(crate) stitch_pipeline: wgpu::RenderPipeline,
  pub(crate) stitch_sampler: wgpu::Sampler,
}

pub(crate) fn build_stitch_resources(
  device: &wgpu::Device,
  cache: Option<&wgpu::PipelineCache>,
) -> StitchResources {
  let bind_group_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
    label: None,
    entries: &[
      wgpu::BindGroupLayoutEntry {
        binding: 0,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::Texture {
          sample_type: wgpu::TextureSampleType::Float { filterable: true },
          view_dimension: wgpu::TextureViewDimension::D2,
          multisampled: false,
        },
        count: None,
      },
      wgpu::BindGroupLayoutEntry {
        binding: 1,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
        count: None,
      },
      wgpu::BindGroupLayoutEntry {
        binding: 2,
        // the stitch vertex shader and the picker fragment shader both read
        // the uniforms, so one layout serves both
        visibility: wgpu::ShaderStages::VERTEX | wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::Buffer {
          ty: wgpu::BufferBindingType::Uniform,
          has_dynamic_offset: false,
          min_binding_size: None,
        },
        count: None,
      },
    ],
  });
  let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
    label: None,
    bind_group_layouts: &[Some(&bind_group_layout)],
    immediate_size: 0,
  });
  let stitch_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
    label: Some("stitch"),
    source: wgpu::ShaderSource::Wgsl(STITCH_SHADER.into()),
  });
  // nearest-neighbor: sharp, no smoothing across per-monitor sub-rect
  // boundaries
  let stitch_sampler = device.create_sampler(&wgpu::SamplerDescriptor {
    label: Some("stitch"),
    mag_filter: wgpu::FilterMode::Nearest,
    min_filter: wgpu::FilterMode::Nearest,
    address_mode_u: wgpu::AddressMode::ClampToEdge,
    address_mode_v: wgpu::AddressMode::ClampToEdge,
    ..Default::default()
  });
  // Rgba8UnormSrgb regardless of surface format: every user renders to an
  // offscreen texture read back as RGBA bytes
  let stitch_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
    label: Some("stitch"),
    layout: Some(&pipeline_layout),
    vertex: wgpu::VertexState {
      module: &stitch_shader,
      entry_point: Some("vs_main"),
      compilation_options: wgpu::PipelineCompilationOptions::default(),
      buffers: &[],
    },
    fragment: Some(wgpu::FragmentState {
      module: &stitch_shader,
      entry_point: Some("fs_main"),
      compilation_options: wgpu::PipelineCompilationOptions::default(),
      targets: &[Some(wgpu::ColorTargetState {
        format: wgpu::TextureFormat::Rgba8UnormSrgb,
        blend: Some(wgpu::BlendState::REPLACE),
        write_mask: wgpu::ColorWrites::ALL,
      })],
    }),
    primitive: wgpu::PrimitiveState {
      topology: wgpu::PrimitiveTopology::TriangleStrip,
      ..Default::default()
    },
    depth_stencil: None,
    multisample: wgpu::MultisampleState::default(),
    multiview_mask: None,
    cache,
  });
  StitchResources {
    bind_group_layout,
    stitch_pipeline,
    stitch_sampler,
  }
}

/// builds the GPU-side assets to stitch a region
///
/// uploads the screenshot textures (or imports dmabufs) and clones handles to
/// the shared stitch pipeline, sampler and bind group layout. used by the
/// full-desktop and explicit-region paths. the picker uses
/// `create_picker_state`, which adds its own pipeline and windows
#[tracing::instrument(
  level = "debug",
  name = "stitch_upload",
  skip_all,
  fields(outputs = captures.len())
)]
pub fn create_stitch(captures: Vec<OutputCapture>, warmed: &Prewarmed) -> Result<Stitch> {
  let device = warmed.device.clone();
  let queue = warmed.queue.clone();
  let (placements, screenshot_views, _) =
    upload_screenshots(&device, &queue, captures, &warmed.stitch_resources, false)?;
  let StitchResources {
    bind_group_layout,
    stitch_pipeline,
    stitch_sampler,
    ..
  } = warmed.stitch_resources.clone();
  Ok(Stitch {
    device,
    queue,
    placements,
    screenshot_views,
    stitch_pipeline,
    stitch_sampler,
    bind_group_layout,
    staging_pool: warmed.staging_pool.clone(),
  })
}

/// the size and placement of what a stitch will produce
///
/// callers size-check with it before invoking [`gpu_stitch`], and the picker
/// rejects misclick-sized drags before it gets here
pub(crate) struct IntendedOutput {
  /// physical size
  pub(crate) dims: (u32, u32),
  /// indices of the monitors the rect touches
  pub(crate) intersecting: Vec<usize>,
  /// largest physical/logical scale among them
  pub(crate) max_scale: f64,
  /// the selected rect in logical coords
  pub(crate) bounds: Rect,
}

impl IntendedOutput {
  /// logs the stitch plan at debug
  fn log(&self, tile_size: u32) {
    let (width, height) = self.dims;
    tracing::debug!(
      width,
      height,
      max_scale = self.max_scale,
      outputs = ?self.intersecting,
      tiles_wide = width.div_ceil(tile_size),
      tiles_tall = height.div_ceil(tile_size),
      "stitch planned",
    );
  }
}

/// plans the stitch of `bounds`
///
/// `None` when the rect intersects no monitor
pub(crate) fn intended_output(
  placements: &[OutputCapture],
  bounds: Rect,
) -> Option<IntendedOutput> {
  let intersecting: Vec<usize> = placements
    .iter()
    .enumerate()
    .filter_map(|(i, p)| p.logical_rect().intersects(&bounds).then_some(i))
    .collect();
  if intersecting.is_empty() {
    return None;
  }
  let max_scale = intersecting
    .iter()
    .map(|&i| placements[i].physical_per_logical().0)
    .reduce(f64::max)
    .expect("intersecting is non-empty");
  let out_w = (bounds.width() * max_scale).round().max(1.0) as u32;
  let out_h = (bounds.height() * max_scale).round().max(1.0) as u32;
  Some(IntendedOutput {
    dims: (out_w, out_h),
    intersecting,
    max_scale,
    bounds,
  })
}

/// stitches the logical rect `rect` into an RGBA picture
///
/// renders a quad per monitor intersecting the rect, sampling its screenshot
/// texture, then reads the result back as RGBA bytes. `None` when the rect
/// intersects no monitor
///
/// outputs larger than the GPU's `max_texture_dimension_2d` split into
/// tiles rendered sequentially, each readback writing into its slot in the
/// final RGBA buffer. the common case is a single tile
#[tracing::instrument(level = "debug", name = "gpu_stitch", skip_all, fields(?rect))]
pub fn gpu_stitch(ctx: &StitchCtx<'_>, rect: Rect) -> Result<Option<Picture>> {
  let Some(plan) = intended_output(ctx.placements, rect) else {
    tracing::debug!("stitch rect misses every output");
    return Ok(None);
  };
  let (out_w, out_h) = plan.dims;
  let tile_size = ctx.device.limits().max_texture_dimension_2d;
  plan.log(tile_size);

  // bail before the rgba allocation commits pages we don't have. the picker
  // path pre-checks earlier, but the explicit-region and full-desktop entries
  // arrive without that
  crate::png::ensure_encodable(out_w, out_h)?;
  ensure_alloc_fits(out_w, out_h)?;

  let row_stride_bytes = (out_w as usize) * 4;
  let mut rgba = vec![0u8; row_stride_bytes * out_h as usize];
  let tiles_tall = out_h.div_ceil(tile_size);
  for ty in 0..tiles_tall {
    let tile_y0 = ty * tile_size;
    stitch_tile_row(ctx, &plan, ty, tile_size, &mut rgba, tile_y0 as usize)?;
  }

  Ok(Some(Picture {
    rgba,
    width: out_w,
    height: out_h,
  }))
}

/// stitches the rect into a PNG encoder, one tile-row strip at a time
///
/// one strip buffer sized to a tile-row band replaces gpu_stitch's full RGBA
/// allocation, and mtpng's workers compress in the background while the next
/// strip renders
///
/// `open` is called only once the rect has passed every check that can
/// refuse it, so a refused stitch never creates or truncates the output
///
/// returns the dimensions written and the writer, still unflushed, or `None`
/// when the rect intersects no monitor (same as [`gpu_stitch`]). a sub-pixel
/// rect rounds up to 1x1
#[tracing::instrument(
  level = "debug",
  name = "gpu_stitch_to_png",
  skip_all,
  fields(?rect, %compression)
)]
pub fn gpu_stitch_to_png<W: Write>(
  ctx: &StitchCtx<'_>,
  rect: Rect,
  compression: crate::png::Compression,
  open: impl FnOnce() -> Result<W>,
) -> Result<Option<((u32, u32), W)>> {
  let Some(plan) = intended_output(ctx.placements, rect) else {
    tracing::debug!("stitch rect misses every output");
    return Ok(None);
  };
  let (out_w, out_h) = plan.dims;
  let tile_size = ctx.device.limits().max_texture_dimension_2d;
  plan.log(tile_size);
  let tiles_tall = out_h.div_ceil(tile_size);

  // strip buffer covers one tile-row band, so peak rgba memory is
  // strip_h_max * out_w * 4 rather than the full out_h * out_w * 4
  let strip_h_max = tile_size.min(out_h);
  let row_stride_bytes = out_w as usize * 4;
  crate::png::ensure_encodable(out_w, out_h)?;
  ensure_alloc_fits(out_w, strip_h_max)?;
  let mut strip = vec![0u8; row_stride_bytes * strip_h_max as usize];
  let writer = open()?;

  // Rgba even for opaque stitches. PngColor says why
  let writer = write_png_streaming(
    out_w,
    out_h,
    compression,
    crate::png::PngColor::Rgba,
    writer,
    |encoder| {
      for ty in 0..tiles_tall {
        let tile_y0 = ty * tile_size;
        let tile_h = (out_h - tile_y0).min(tile_size);
        let strip_bytes = row_stride_bytes * tile_h as usize;
        // the band's tiles cover every strip byte, and gaps come out
        // transparent from each tile's LoadOp::Clear, so no reset between strips
        stitch_tile_row(ctx, &plan, ty, tile_size, &mut strip[..strip_bytes], 0)?;
        encoder
          .write_image_rows(&strip[..strip_bytes])
          .context("writing PNG rows")?;
      }
      Ok(())
    },
  )?;
  Ok(Some(((out_w, out_h), writer)))
}

/// refuses stitches that wouldn't safely fit in physical memory
///
/// MemAvailable is the kernel's optimistic estimate (it counts reclaimable
/// page cache), so an allocation near it can commit pages faster than
/// reclaim runs and trip the OOM killer. requiring 2x headroom keeps the
/// alloc inside truly-free RAM plus slack for mtpng workers, wgpu staging,
/// and the rest of the system
pub(crate) fn ensure_alloc_fits(width: u32, height: u32) -> Result<()> {
  // u128 because u32::MAX squared times 4 overflows u64
  let bytes_needed = u128::from(width) * u128::from(height) * 4;
  let Some(available) = available_memory_bytes() else {
    tracing::debug!("available memory unknown, skipping the stitch size check");
    return Ok(());
  };
  if bytes_needed * 2 > u128::from(available) {
    const GIB: f64 = (1u64 << 30) as f64;
    bail!(
      "{}x{} would need ~{:.1} GiB with headroom, only {:.1} GiB available",
      width,
      height,
      bytes_needed as f64 * 2.0 / GIB,
      available as f64 / GIB,
    );
  }
  Ok(())
}

/// reads MemAvailable from /proc/meminfo, in bytes
///
/// `None` when the file can't be read or parsed, which callers treat as
/// skip-the-check
#[cfg(target_os = "linux")]
fn available_memory_bytes() -> Option<u64> {
  let s = std::fs::read_to_string("/proc/meminfo").ok()?;
  for line in s.lines() {
    if let Some(rest) = line.strip_prefix("MemAvailable:") {
      let kib: u64 = rest.split_whitespace().next()?.parse().ok()?;
      return Some(kib * 1024);
    }
  }
  None
}

/// MemAvailable is linux-only, so elsewhere the check is skipped
#[cfg(not(target_os = "linux"))]
const fn available_memory_bytes() -> Option<u64> {
  None
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn uniforms_match_the_shader_struct() {
    let (wgsl, span) = crate::shader_layout::uniforms(STITCH_SHADER);
    let wgsl: Vec<_> = wgsl.iter().map(|(n, o)| (n.as_str(), *o)).collect();
    // the rust struct's trailing padding has no shader member, the span
    // check covers it
    let rust = [
      ("dst_clip", std::mem::offset_of!(StitchUniforms, dst_clip)),
      ("src_uv", std::mem::offset_of!(StitchUniforms, src_uv)),
      ("swap_axes", std::mem::offset_of!(StitchUniforms, swap_axes)),
    ];
    assert_eq!(wgsl, rust);
    assert_eq!(span, size_of::<StitchUniforms>());
  }

  #[test]
  fn intended_output_keeps_scale_below_one() {
    // a 1920x1080 mode shown as 3840x2160 logical stitches at its own buffer
    // size, the same as the shm path saves
    let p = OutputCapture::for_test(0, 0, 3840, 2160, 0.5);
    let plan =
      intended_output(std::slice::from_ref(&p), p.logical_rect()).expect("rect is on the output");
    assert_eq!(plan.dims, (1920, 1080));
  }
}

// MemAvailable, which the check reads, exists only on linux
#[cfg(all(test, target_os = "linux"))]
mod linux_tests {
  use super::*;

  #[test]
  fn alloc_check_rejects_sizes_past_u64() {
    // 2^31 * 2^31 * 4 bytes is 2^64, which wraps to 0 in u64 arithmetic
    assert!(ensure_alloc_fits(1 << 31, 1 << 31).is_err());
  }
}
