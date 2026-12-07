//! GPU stitch of captured outputs into one image
//!
//! takes captured outputs (shm uploads or imported dmabufs) and a logical-coord
//! rect, renders the rect into a destination texture and reads it back as RGBA
//! bytes. the picker (drag-release), the no-flag full-desktop capture and
//! explicit-region capture (`-r` / `-R`, may span monitors) use it
//!
//! picker-only state (windows, surfaces, render pipeline) lives in
//! `picker::render`. this file holds the stitch logic and the resources both
//! paths share

use std::io::Write;

use anyhow::{Context, Result, bail};
use bytemuck::{Pod, Zeroable};
use rayon::prelude::*;
use wgpu::util::DeviceExt;

use crate::png::write_png_streaming;
#[cfg(target_os = "linux")]
use yip_capture::BufferTransform;
use yip_capture::{OutputCapture, OutputSource, Picture, Rect};

use crate::gpu::Prewarmed;

/// WGSL source of the stitch shader
///
/// `pub(crate)` so `gpu::pipeline_cache_path` can hash it alongside the picker
/// shader. the on-disk cache must invalidate when either shader's source changes
pub(crate) const STITCH_SHADER: &str = include_str!("shaders/stitch.wgsl");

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
/// pipeline. `Clone` is shallow (wgpu handles). built once in [`crate::gpu::prewarm`], cloned per request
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

/// what [`upload_screenshots`] returns
///
/// placements with sources emptied, one view per placement, and the
/// live-magnifier write targets (`Some` only for empty-shm placements allocated
/// at full size)
pub(crate) type UploadedScreenshots = (
  Vec<OutputCapture>,
  Vec<wgpu::TextureView>,
  Vec<Option<wgpu::Texture>>,
);

/// builds a sampleable texture view for each capture
///
/// shm sources upload their bytes. dmabuf sources import zero-copy, and a
/// rotated or mirrored one gets a one-shot GPU blit so downstream code sees
/// upright views. each view Arc-holds its texture. sources are emptied so the
/// original bytes drop, and `transform` comes back reset
#[cfg_attr(
  not(target_os = "linux"),
  expect(
    clippy::unnecessary_wraps,
    reason = "only the dmabuf import can fail, and dmabufs are linux-only"
  )
)]
pub(crate) fn upload_screenshots(
  device: &wgpu::Device,
  queue: &wgpu::Queue,
  placements: Vec<OutputCapture>,
  #[cfg_attr(
    not(target_os = "linux"),
    expect(unused_variables, reason = "only the dmabuf upright blit reads it")
  )]
  resources: &StitchResources,
  live_write_targets: bool,
) -> Result<UploadedScreenshots> {
  let mut views: Vec<wgpu::TextureView> = Vec::with_capacity(placements.len());
  let mut placements_out: Vec<OutputCapture> = Vec::with_capacity(placements.len());
  let mut live_targets: Vec<Option<wgpu::Texture>> = Vec::with_capacity(placements.len());
  for mut placement in placements {
    let source = std::mem::replace(&mut placement.source, OutputSource::Shm(Vec::new()));
    live_targets.push(None);
    let view = match source {
      OutputSource::Shm(rgba) => {
        // the recording picker supplies placements with no pixels, since
        // there is no capture and the overlay is transparent. with a
        // live-magnifier backend the texture is allocated at full size as a
        // write target (wgpu zero-inits it). otherwise a 1x1 transparent
        // texture satisfies the shared bind-group layout and the shader never
        // shows it
        if rgba.is_empty() {
          tracing::debug!(
            output = ?placement.name,
            live_write_target = live_write_targets,
            "screenshot texture empty",
          );
          let (w, h) = if live_write_targets {
            placement.physical_size
          } else {
            (1, 1)
          };
          let texture = rgba8_texture(
            device,
            "screenshot-dummy",
            w,
            h,
            wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
          );
          if !live_write_targets {
            queue.write_texture(
              wgpu::TexelCopyTextureInfo {
                texture: &texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
              },
              &[0u8; 4],
              wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(4),
                rows_per_image: Some(1),
              },
              wgpu::Extent3d {
                width: 1,
                height: 1,
                depth_or_array_layers: 1,
              },
            );
          }
          views.push(texture.create_view(&wgpu::TextureViewDescriptor::default()));
          if live_write_targets {
            *live_targets.last_mut().expect("pushed above") = Some(texture);
          }
          placements_out.push(placement);
          continue;
        }
        tracing::debug!(
          output = ?placement.name,
          size = ?placement.physical_size,
          "screenshot texture uploaded from shm",
        );
        let texture = rgba8_texture(
          device,
          "screenshot",
          placement.physical_size.0,
          placement.physical_size.1,
          wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        );
        queue.write_texture(
          wgpu::TexelCopyTextureInfo {
            texture: &texture,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
          },
          &rgba,
          wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(placement.physical_size.0 * 4),
            rows_per_image: Some(placement.physical_size.1),
          },
          wgpu::Extent3d {
            width: placement.physical_size.0,
            height: placement.physical_size.1,
            depth_or_array_layers: 1,
          },
        );
        texture.create_view(&wgpu::TextureViewDescriptor::default())
      }
      #[cfg(target_os = "linux")]
      OutputSource::Dmabuf(handle) => {
        let imported = yip_capture::import_to_wgpu(device, handle, "screenshot-dmabuf")?;
        tracing::debug!(
          output = ?placement.name,
          size = ?placement.physical_size,
          transform = ?placement.transform,
          "screenshot texture imported from dmabuf",
        );
        if placement.transform == BufferTransform::Normal {
          imported.create_view(&wgpu::TextureViewDescriptor::default())
        } else {
          let upright = blit_upright(device, queue, &imported, &placement, resources);
          placement.transform = BufferTransform::Normal;
          upright.create_view(&wgpu::TextureViewDescriptor::default())
        }
      }
    };
    views.push(view);
    placements_out.push(placement);
  }
  Ok((placements_out, views, live_targets))
}

/// blits `source` upright into a fresh texture
///
/// the Rgba8UnormSrgb texture has the placement's on-screen size. reuses the
/// stitch pipeline with mirrored and swapped UVs to undo `transform`
#[cfg(target_os = "linux")]
fn blit_upright(
  device: &wgpu::Device,
  queue: &wgpu::Queue,
  source: &wgpu::Texture,
  placement: &OutputCapture,
  resources: &StitchResources,
) -> wgpu::Texture {
  let dest = rgba8_texture(
    device,
    "screenshot-dmabuf-upright",
    placement.physical_size.0,
    placement.physical_size.1,
    wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
  );
  let source_view = source.create_view(&wgpu::TextureViewDescriptor::default());
  let dest_view = dest.create_view(&wgpu::TextureViewDescriptor::default());
  let uniforms = StitchUniforms::transformed(placement.transform, [0.0, 0.0, 1.0, 1.0], FULL_CLIP);
  let buf = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
    label: Some("upright-uniforms"),
    contents: bytemuck::cast_slice(&[uniforms]),
    usage: wgpu::BufferUsages::UNIFORM,
  });
  let bg = device.create_bind_group(&wgpu::BindGroupDescriptor {
    label: Some("upright-bg"),
    layout: &resources.bind_group_layout,
    entries: &[
      wgpu::BindGroupEntry {
        binding: 0,
        resource: wgpu::BindingResource::TextureView(&source_view),
      },
      wgpu::BindGroupEntry {
        binding: 1,
        resource: wgpu::BindingResource::Sampler(&resources.stitch_sampler),
      },
      wgpu::BindGroupEntry {
        binding: 2,
        resource: buf.as_entire_binding(),
      },
    ],
  });
  let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
    label: Some("upright"),
  });
  {
    let mut rpass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
      label: Some("upright"),
      color_attachments: &[Some(wgpu::RenderPassColorAttachment {
        view: &dest_view,
        resolve_target: None,
        depth_slice: None,
        ops: wgpu::Operations {
          load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
          store: wgpu::StoreOp::Store,
        },
      })],
      depth_stencil_attachment: None,
      timestamp_writes: None,
      occlusion_query_set: None,
      multiview_mask: None,
    });
    rpass.set_pipeline(&resources.stitch_pipeline);
    rpass.set_bind_group(0, &bg, &[]);
    rpass.draw(0..4, 0..1);
  }
  queue.submit(Some(encoder.finish()));
  dest
}

/// allocates a 2D Rgba8UnormSrgb texture with `usage`
pub(crate) fn rgba8_texture(
  device: &wgpu::Device,
  label: &str,
  width: u32,
  height: u32,
  usage: wgpu::TextureUsages,
) -> wgpu::Texture {
  device.create_texture(&wgpu::TextureDescriptor {
    label: Some(label),
    size: wgpu::Extent3d {
      width,
      height,
      depth_or_array_layers: 1,
    },
    mip_level_count: 1,
    sample_count: 1,
    dimension: wgpu::TextureDimension::D2,
    format: wgpu::TextureFormat::Rgba8UnormSrgb,
    usage,
    view_formats: &[],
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
    .fold(1.0_f64, f64::max);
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
/// returns the dimensions written, or `None` when the rect intersects no
/// monitor (same as [`gpu_stitch`]). a sub-pixel rect rounds up to 1x1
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
) -> Result<Option<(u32, u32)>> {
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
  write_png_streaming(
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
  Ok(Some((out_w, out_h)))
}

/// renders one tile-row band into `target`, two tiles in flight
///
/// the GPU renders tile N+1 while the cpu scatters tile N. `target_row_start` is
/// the first destination row in `target`: the buffered path passes
/// `ty * tile_size` (into the full rgba), the streaming path passes 0 (into a
/// reused strip). dst stride is `plan.dims.0 * 4` for both
fn stitch_tile_row(
  ctx: &StitchCtx<'_>,
  plan: &IntendedOutput,
  ty: u32,
  tile_size: u32,
  target: &mut [u8],
  target_row_start: usize,
) -> Result<()> {
  let (out_w, out_h) = plan.dims;
  let Rect { min_x, min_y, .. } = plan.bounds;
  let inv_scale = 1.0 / plan.max_scale;
  let tile_y0 = ty * tile_size;
  let tile_h = (out_h - tile_y0).min(tile_size);
  let tiles_wide = out_w.div_ceil(tile_size);
  let row_stride_bytes = (out_w as usize) * 4;

  let mut prev: Option<InFlightTile> = None;
  for tx in 0..tiles_wide {
    let tile_x0 = tx * tile_size;
    let tile_w = (out_w - tile_x0).min(tile_size);
    let tile_vd = Rect {
      min_x: min_x + tile_x0 as f64 * inv_scale,
      min_y: min_y + tile_y0 as f64 * inv_scale,
      max_x: min_x + (tile_x0 + tile_w) as f64 * inv_scale,
      max_y: min_y + (tile_y0 + tile_h) as f64 * inv_scale,
    };
    let new = submit_tile(
      ctx,
      &plan.intersecting,
      tile_vd,
      plan.max_scale,
      tile_w,
      tile_h,
      TileDest {
        col_offset_bytes: tile_x0 as usize * 4,
        row_start: target_row_start,
        row_stride_bytes,
      },
    );
    if let Some(p) = prev.take() {
      collect_tile(ctx, p, target)?;
    }
    prev = Some(new);
  }
  if let Some(p) = prev.take() {
    collect_tile(ctx, p, target)?;
  }
  Ok(())
}

/// where in the output buffer `collect_tile` should land this tile
#[derive(Copy, Clone)]
struct TileDest {
  col_offset_bytes: usize,
  row_start: usize,
  row_stride_bytes: usize,
}

/// a submitted tile that `collect_tile` waits for and copies out
///
/// it owns its staging buffer and holds no borrow of the dst slice, so the
/// caller can submit the next tile while the previous `collect_tile` still
/// holds the dst `&mut`
struct InFlightTile {
  /// pooled, so it can be larger than this tile needs
  staging: wgpu::Buffer,
  /// the mapped prefix of `staging`: `bpr * tile_h`
  staging_bytes: u64,
  recv: std::sync::mpsc::Receiver<Result<(), wgpu::BufferAsyncError>>,
  submission_index: wgpu::SubmissionIndex,
  tile_w: u32,
  tile_h: u32,
  /// wgpu's bytes-per-row in the staging buffer (next_multiple_of 256)
  bpr: u32,
  dest: TileDest,
}

/// submits one tile's render and copy-out without waiting for them
///
/// starts the staging map_async and returns an `InFlightTile` to collect later.
/// submitting the next tile before collecting this one overlaps its render with
/// this tile's CPU memcpy
fn submit_tile(
  ctx: &StitchCtx<'_>,
  intersecting: &[usize],
  tile_vd: Rect,
  max_scale: f64,
  tile_w: u32,
  tile_h: u32,
  dest: TileDest,
) -> InFlightTile {
  let tile_tex = rgba8_texture(
    ctx.device,
    "stitch-tile",
    tile_w,
    tile_h,
    wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
  );
  let tile_view = tile_tex.create_view(&wgpu::TextureViewDescriptor::default());
  tracing::trace!(tile_w, tile_h, ?tile_vd, "stitch tile submitted");

  // one quad per intersecting monitor that overlaps this tile. each bind group
  // holds an Arc ref to its uniform buffer, so the buffers stay alive through
  // the render pass without a separate owner
  let mut bind_groups: Vec<wgpu::BindGroup> = Vec::new();
  for &i in intersecting {
    let p = &ctx.placements[i];
    let mon = p.logical_rect();
    let Some(part) = mon.intersect(&tile_vd) else {
      continue;
    };

    // dst pixel coords are tile-local (0..tile_w / 0..tile_h)
    let dst_x0 = (part.min_x - tile_vd.min_x) * max_scale;
    let dst_y0 = (part.min_y - tile_vd.min_y) * max_scale;
    let dst_x1 = (part.max_x - tile_vd.min_x) * max_scale;
    let dst_y1 = (part.max_y - tile_vd.min_y) * max_scale;

    // clip-space y=+1 top, y=-1 bottom. matches copy_texture_to_buffer's
    // top-row-first ordering
    let clip_x_left = (dst_x0 / tile_w as f64) * 2.0 - 1.0;
    let clip_x_right = (dst_x1 / tile_w as f64) * 2.0 - 1.0;
    let clip_y_top = 1.0 - (dst_y0 / tile_h as f64) * 2.0;
    let clip_y_bot = 1.0 - (dst_y1 / tile_h as f64) * 2.0;

    // u = vd_offset_into_monitor / logical_size: the physical size and
    // scale factor cancel, leaving a divide by logical width/height
    let u_left = (part.min_x - mon.min_x) / mon.width();
    let u_right = (part.max_x - mon.min_x) / mon.width();
    let v_top = (part.min_y - mon.min_y) / mon.height();
    let v_bot = (part.max_y - mon.min_y) / mon.height();

    let uniforms = StitchUniforms::new(
      [
        clip_x_left as f32,
        clip_y_top as f32,
        clip_x_right as f32,
        clip_y_bot as f32,
      ],
      [u_left as f32, v_top as f32, u_right as f32, v_bot as f32],
    );
    let buf = ctx
      .device
      .create_buffer_init(&wgpu::util::BufferInitDescriptor {
        label: Some("stitch-uniforms"),
        contents: bytemuck::cast_slice(&[uniforms]),
        usage: wgpu::BufferUsages::UNIFORM,
      });
    let bg = ctx.device.create_bind_group(&wgpu::BindGroupDescriptor {
      label: Some("stitch-bg"),
      layout: ctx.bind_group_layout,
      entries: &[
        wgpu::BindGroupEntry {
          binding: 0,
          resource: wgpu::BindingResource::TextureView(&ctx.screenshot_views[i]),
        },
        wgpu::BindGroupEntry {
          binding: 1,
          resource: wgpu::BindingResource::Sampler(ctx.stitch_sampler),
        },
        wgpu::BindGroupEntry {
          binding: 2,
          resource: buf.as_entire_binding(),
        },
      ],
    });
    bind_groups.push(bg);
  }

  let mut encoder = ctx
    .device
    .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
  {
    let mut rpass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
      label: Some("stitch-tile"),
      color_attachments: &[Some(wgpu::RenderPassColorAttachment {
        view: &tile_view,
        resolve_target: None,
        depth_slice: None,
        // clear to transparent: gap pixels keep alpha=0, covered
        // pixels get alpha=1 from the shader (REPLACE blend)
        ops: wgpu::Operations {
          load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
          store: wgpu::StoreOp::Store,
        },
      })],
      depth_stencil_attachment: None,
      timestamp_writes: None,
      occlusion_query_set: None,
      multiview_mask: None,
    });
    rpass.set_pipeline(ctx.stitch_pipeline);
    for bg in &bind_groups {
      rpass.set_bind_group(0, bg, &[]);
      rpass.draw(0..4, 0..1);
    }
  }

  let bpr = (tile_w * 4).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
  let staging_bytes = u64::from(bpr) * u64::from(tile_h);
  let staging = ctx.staging_pool.acquire(staging_bytes);
  encoder.copy_texture_to_buffer(
    wgpu::TexelCopyTextureInfo {
      texture: &tile_tex,
      mip_level: 0,
      origin: wgpu::Origin3d::ZERO,
      aspect: wgpu::TextureAspect::All,
    },
    wgpu::TexelCopyBufferInfo {
      buffer: &staging,
      layout: wgpu::TexelCopyBufferLayout {
        offset: 0,
        bytes_per_row: Some(bpr),
        rows_per_image: Some(tile_h),
      },
    },
    wgpu::Extent3d {
      width: tile_w,
      height: tile_h,
      depth_or_array_layers: 1,
    },
  );
  let submission_index = ctx.queue.submit(std::iter::once(encoder.finish()));

  let slice = staging.slice(..staging_bytes);
  let (sender, recv) = std::sync::mpsc::channel();
  slice.map_async(wgpu::MapMode::Read, move |result| {
    // the receiver is gone only when an error path already dropped the readback
    let _ = sender.send(result);
  });

  InFlightTile {
    staging,
    staging_bytes,
    recv,
    submission_index,
    tile_w,
    tile_h,
    bpr,
    dest,
  }
}

/// waits for a submitted tile and copies its pixels into `target`
///
/// polls on `submission_index` so it waits only for this tile, letting a later
/// submission keep running on the GPU during the memcpy
fn collect_tile(ctx: &StitchCtx<'_>, t: InFlightTile, target: &mut [u8]) -> Result<()> {
  ctx
    .device
    .poll(wgpu::PollType::Wait {
      submission_index: Some(t.submission_index),
      timeout: None,
    })
    .context("waiting for the gpu")?;
  t.recv
    .recv()
    .context("receiving the staging map result")?
    .context("mapping the staging buffer")?;

  let mapped = t
    .staging
    .slice(..t.staging_bytes)
    .get_mapped_range()
    .context("reading the mapped staging buffer")?;
  let row_bytes = (t.tile_w as usize) * 4;
  let src_stride = t.bpr as usize;
  let tile_h_usize = t.tile_h as usize;
  let TileDest {
    col_offset_bytes,
    row_start,
    row_stride_bytes,
  } = t.dest;
  // fast path: one tile column, no row padding, no dst col offset, so
  // the whole tile is one contiguous slice on both sides
  if src_stride == row_bytes && row_stride_bytes == row_bytes && col_offset_bytes == 0 {
    let start = row_start * row_stride_bytes;
    target[start..start + tile_h_usize * row_bytes]
      .copy_from_slice(&mapped[..tile_h_usize * src_stride]);
  } else {
    // per-row scatter, rayon-parallel. the read side is the host-mapped
    // staging buffer, often write-combined/uncached on the cpu, so
    // single-thread reads are slow. splitting rows across cores lifts the read
    // bandwidth
    let dst_start = row_start * row_stride_bytes;
    let dst_end = dst_start + tile_h_usize * row_stride_bytes;
    let dst_sub = &mut target[dst_start..dst_end];
    let src: &[u8] = &mapped;
    dst_sub
      .par_chunks_exact_mut(row_stride_bytes)
      .zip(src.par_chunks_exact(src_stride))
      .for_each(|(dst_row, src_row)| {
        dst_row[col_offset_bytes..col_offset_bytes + row_bytes]
          .copy_from_slice(&src_row[..row_bytes]);
      });
  }
  drop(mapped);
  t.staging.unmap();
  ctx.staging_pool.release(t.staging);
  Ok(())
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
