//! GPU-side region/full-desktop stitch: takes captured outputs (shm uploads
//! or imported dmabufs) and a logical-coord rect, renders the rect into a
//! destination texture, reads it back as RGBA bytes.
//!
//! Used in three places:
//! - The picker (drag-release -> final selection).
//! - The no-flag full-desktop capture (bounding box across all displays).
//! - Explicit region capture via `-r` / `-R` (may span monitors).
//!
//! Picker-only state (windows, surfaces, render pipeline) lives in
//! [`super::render`]; this file is the stitch logic + the shared resources
//! both paths need (bind-group layout, stitch pipeline, screenshot upload)

use std::io::Write;

use anyhow::{Result, anyhow, bail};
use bytemuck::{Pod, Zeroable};
use rayon::prelude::*;
use wgpu::util::DeviceExt;

#[cfg(target_os = "linux")]
use crate::capture::dmabuf;
use crate::capture::{OutputCapture, OutputSource};
use crate::image::{Picture, write_png_streaming};

use crate::gpu::Prewarmed;

/// drags smaller than this in either axis are treated as a misclick - the
/// picker keeps running rather than emitting a near-zero-pixel region
const MIN_DRAG_LOGICAL_PX: f64 = 2.0;

/// `pub(crate)` so [`crate::gpu::pipeline_cache_path`] can hash this
/// alongside the picker shader - the on-disk pipeline cache must invalidate
/// when either shader's source changes
pub(crate) const STITCH_SHADER: &str = include_str!("../shaders/stitch.wgsl");

/// borrowed view of just the fields [`gpu_stitch`] needs. [`Stitch`]
/// produces one of these via `stitch_ctx()` so the actual stitch +
/// readback code is shared by all three entry paths (full-desktop,
/// explicit region, picker-on-release)
pub(crate) struct StitchCtx<'a> {
    pub(crate) device: &'a wgpu::Device,
    pub(crate) queue: &'a wgpu::Queue,
    pub(crate) placements: &'a [OutputCapture],
    pub(crate) screenshot_views: &'a [wgpu::TextureView],
    pub(crate) stitch_pipeline: &'a wgpu::RenderPipeline,
    pub(crate) stitch_sampler: &'a wgpu::Sampler,
    pub(crate) bind_group_layout: &'a wgpu::BindGroupLayout,
    pub(crate) staging_pool: &'a crate::gpu::StagingBufferPool,
}

/// owned bundle of stitch-relevant GPU + capture state: device, queue,
/// uploaded screenshot textures, and the shared stitch pipeline. built
/// by [`create_stitch`] for the full-desktop / explicit-region paths,
/// or moved out of a [`super::render::PickerState`] via
/// `into_stitch_assets` after the picker UI is dropped
pub(crate) struct Stitch {
    pub(super) device: wgpu::Device,
    pub(super) queue: wgpu::Queue,
    pub(super) placements: Vec<OutputCapture>,
    pub(super) screenshot_views: Vec<wgpu::TextureView>,
    pub(super) stitch_pipeline: wgpu::RenderPipeline,
    pub(super) stitch_sampler: wgpu::Sampler,
    pub(super) bind_group_layout: wgpu::BindGroupLayout,
    pub(super) staging_pool: std::sync::Arc<crate::gpu::StagingBufferPool>,
}

impl Stitch {
    pub(crate) fn placements(&self) -> &[OutputCapture] {
        &self.placements
    }
    pub(crate) fn stitch_ctx(&self) -> StitchCtx<'_> {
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

#[repr(C)]
#[derive(Copy, Clone, Pod, Zeroable)]
struct StitchUniforms {
    /// (clip_x_left, clip_y_top, clip_x_right, clip_y_bottom)
    dst_clip: [f32; 4],
    /// (u_left, v_top, u_right, v_bottom) in 0..1
    src_uv: [f32; 4],
}

/// GPU resources every stitch path needs: the shared bind-group layout +
/// pipeline layout (the picker reuses these for its own fragment
/// pipeline), and the stitch-specific sampler + pipeline.
///
/// `Clone` is shallow -- every field is a wgpu handle that internally
/// ref-counts its real resource, so cloning yields additional handles
/// to the same underlying pipeline / layout / sampler. built once in
/// [`crate::gpu::prewarm`] and cloned per request from
/// [`crate::gpu::Prewarmed`]
#[derive(Clone)]
pub(crate) struct StitchResources {
    pub(crate) bind_group_layout: wgpu::BindGroupLayout,
    pub(crate) pipeline_layout: wgpu::PipelineLayout,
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
                // stitch vertex shader reads dst_clip/src_uv to position the
                // quad; picker fragment shader reads the uniforms. one BGL
                // serves both pipelines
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
    // nearest-neighbor matches the prior CPU `floor()` indexing - sharp, no
    // smoothing across per-monitor sub-rect boundaries
    let stitch_sampler = device.create_sampler(&wgpu::SamplerDescriptor {
        label: Some("stitch"),
        mag_filter: wgpu::FilterMode::Nearest,
        min_filter: wgpu::FilterMode::Nearest,
        address_mode_u: wgpu::AddressMode::ClampToEdge,
        address_mode_v: wgpu::AddressMode::ClampToEdge,
        ..Default::default()
    });
    // stitch pipeline targets Rgba8UnormSrgb regardless of any surface format
    // (stitch renders to an offscreen texture we read back as PNG bytes)
    let stitch_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("stitch"),
        layout: Some(&pipeline_layout),
        vertex: wgpu::VertexState {
            module: &stitch_shader,
            entry_point: Some("vs_main"),
            compilation_options: Default::default(),
            buffers: &[],
        },
        fragment: Some(wgpu::FragmentState {
            module: &stitch_shader,
            entry_point: Some("fs_main"),
            compilation_options: Default::default(),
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
        pipeline_layout,
        stitch_pipeline,
        stitch_sampler,
    }
}

/// build the GPU-side assets needed to stitch a region from captured outputs:
/// uploaded screenshot textures (or imported dmabufs) plus cloned handles
/// to the shared stitch pipeline / sampler / BGL from `warmed`. used by
/// the full-desktop and explicit-region paths; the picker invokes
/// `create_picker_state` instead, which adds its own pipeline + windows
pub(crate) fn create_stitch(captures: Vec<OutputCapture>, warmed: &Prewarmed) -> Result<Stitch> {
    let device = warmed.device.clone();
    let queue = warmed.queue.clone();
    let StitchResources {
        bind_group_layout,
        stitch_pipeline,
        stitch_sampler,
        ..
    } = warmed.stitch_resources.clone();
    let (placements, screenshot_views) = upload_screenshots(
        &device,
        &queue,
        captures,
        &stitch_pipeline,
        &stitch_sampler,
        &bind_group_layout,
    )?;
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

/// build a sampleable wgpu Texture for each capture. for shm sources
/// the bytes are uploaded. for dmabuf sources the existing GPU buffer is
/// imported zero-copy; if `placement.y_invert` is set (compositor reported
/// `Transform::Flipped180`) we run a one-shot GPU blit through the stitch
/// pipeline with vertically reversed UVs, so downstream code can treat
/// every returned view as naturally oriented. returns the textures' views
/// (each holds an Arc to the texture, keeping it alive) alongside the
/// placements (with Shm sources replaced by empty vecs so the original
/// bytes can drop, and `y_invert` cleared since the post-flip texture
/// is in natural orientation)
pub(super) fn upload_screenshots(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    placements: Vec<OutputCapture>,
    stitch_pipeline: &wgpu::RenderPipeline,
    stitch_sampler: &wgpu::Sampler,
    bind_group_layout: &wgpu::BindGroupLayout,
) -> Result<(Vec<OutputCapture>, Vec<wgpu::TextureView>)> {
    let mut views: Vec<wgpu::TextureView> = Vec::with_capacity(placements.len());
    let mut placements_out: Vec<OutputCapture> = Vec::with_capacity(placements.len());
    for mut placement in placements {
        let source = std::mem::replace(&mut placement.source, OutputSource::Shm(Vec::new()));
        let view = match source {
            OutputSource::Shm(rgba) => {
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
                texture.create_view(&Default::default())
            }
            #[cfg(target_os = "linux")]
            OutputSource::Dmabuf(handle) => {
                let imported = dmabuf::import_to_wgpu(device, handle, "screenshot-dmabuf")?;
                if placement.y_invert {
                    let flipped = blit_y_flip(
                        device,
                        queue,
                        &imported,
                        placement.physical_size,
                        stitch_pipeline,
                        stitch_sampler,
                        bind_group_layout,
                    );
                    placement.y_invert = false;
                    flipped.create_view(&Default::default())
                } else {
                    imported.create_view(&Default::default())
                }
            }
        };
        views.push(view);
        placements_out.push(placement);
    }
    Ok((placements_out, views))
}

/// blit `source` into a fresh Rgba8UnormSrgb texture with the V coordinate
/// reversed, undoing a `Transform::Flipped180` capture. reuses the existing
/// stitch pipeline (full-screen quad, sampler, bind-group layout); the
/// only thing special is the `src_uv` rect, which goes 1->0 in V instead
/// of 0->1. one-shot per flipped output per session, so the cost is in
/// the noise versus capture itself
#[cfg(target_os = "linux")]
fn blit_y_flip(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    source: &wgpu::Texture,
    physical_size: (u32, u32),
    stitch_pipeline: &wgpu::RenderPipeline,
    stitch_sampler: &wgpu::Sampler,
    bind_group_layout: &wgpu::BindGroupLayout,
) -> wgpu::Texture {
    let dest = rgba8_texture(
        device,
        "screenshot-dmabuf-flipped",
        physical_size.0,
        physical_size.1,
        wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
    );
    let source_view = source.create_view(&Default::default());
    let dest_view = dest.create_view(&Default::default());
    let uniforms = StitchUniforms {
        dst_clip: [-1.0, 1.0, 1.0, -1.0],
        src_uv: [0.0, 1.0, 1.0, 0.0],
    };
    let buf = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
        label: Some("y-flip-uniforms"),
        contents: bytemuck::cast_slice(&[uniforms]),
        usage: wgpu::BufferUsages::UNIFORM,
    });
    let bg = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("y-flip-bg"),
        layout: bind_group_layout,
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::TextureView(&source_view),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: wgpu::BindingResource::Sampler(stitch_sampler),
            },
            wgpu::BindGroupEntry {
                binding: 2,
                resource: buf.as_entire_binding(),
            },
        ],
    });
    let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
        label: Some("y-flip"),
    });
    {
        let mut rpass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("y-flip"),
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
        rpass.set_pipeline(stitch_pipeline);
        rpass.set_bind_group(0, &bg, &[]);
        rpass.draw(0..4, 0..1);
    }
    queue.submit(Some(encoder.finish()));
    dest
}

/// allocate a 2D Rgba8UnormSrgb texture. Used for both source screenshots
/// (TEXTURE_BINDING | COPY_DST) and stitch destinations (RENDER_ATTACHMENT |
/// COPY_SRC)
fn rgba8_texture(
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

/// what gpu_stitch will produce for a selection: physical dims, the
/// indices of monitors that contribute, the max physical/logical scale
/// across them, and the canonical sorted bounds in logical coords. None
/// when the rect is sub-pixel or doesn't intersect any monitor. callers
/// use this to size-check before invoking gpu_stitch
pub(crate) struct IntendedOutput {
    pub(crate) dims: (u32, u32),
    pub(crate) intersecting: Vec<usize>,
    pub(crate) max_scale: f64,
    /// (min_x, min_y, max_x, max_y) in logical coords, with min<=max
    pub(crate) bounds: (f64, f64, f64, f64),
}

pub(crate) fn intended_output(
    placements: &[OutputCapture],
    corner_a: (f64, f64),
    corner_b: (f64, f64),
) -> Option<IntendedOutput> {
    let min_x = corner_a.0.min(corner_b.0);
    let min_y = corner_a.1.min(corner_b.1);
    let max_x = corner_a.0.max(corner_b.0);
    let max_y = corner_a.1.max(corner_b.1);
    if max_x - min_x < MIN_DRAG_LOGICAL_PX || max_y - min_y < MIN_DRAG_LOGICAL_PX {
        return None;
    }
    let intersecting: Vec<usize> = placements
        .iter()
        .enumerate()
        .filter_map(|(i, p)| {
            p.logical_intersects(min_x, min_y, max_x, max_y)
                .then_some(i)
        })
        .collect();
    if intersecting.is_empty() {
        return None;
    }
    let max_scale = intersecting
        .iter()
        .map(|&i| placements[i].physical_per_logical().0)
        .fold(1.0_f64, f64::max);
    let out_w = ((max_x - min_x) * max_scale).round().max(1.0) as u32;
    let out_h = ((max_y - min_y) * max_scale).round().max(1.0) as u32;
    Some(IntendedOutput {
        dims: (out_w, out_h),
        intersecting,
        max_scale,
        bounds: (min_x, min_y, max_x, max_y),
    })
}

/// GPU-resident final stitch. For each monitor that intersects the selection
/// rect, render a quad sampling the screenshot texture into the destination,
/// then read back as PNG-ready bytes.
///
/// Outputs larger than the GPU's `max_texture_dimension_2d` are split into
/// tiles and rendered sequentially; the per-tile readback writes directly
/// into its slot in the final RGBA buffer. Common case is a single tile
pub(crate) fn gpu_stitch(
    ctx: &StitchCtx<'_>,
    corner_a: (f64, f64),
    corner_b: (f64, f64),
) -> Result<Option<Picture>> {
    let Some(plan) = intended_output(ctx.placements, corner_a, corner_b) else {
        return Ok(None);
    };
    let (out_w, out_h) = plan.dims;
    let tile_size = ctx.device.limits().max_texture_dimension_2d;

    // bail before the rgba allocation commits pages we don't have. the
    // picker path runs this check earlier so wgpu state isn't touched on
    // the failure path; the explicit-region and full-desktop entries
    // arrive here without that pre-check, so we run it once more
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

/// stitch the selection directly into a PNG encoder, one tile-row strip at
/// a time. avoids the gpu_stitch path's full-rgba allocation by reusing a
/// single strip buffer sized to one tile-row band. mtpng's worker threads
/// compress in the background while the next strip's tiles render, so the
/// encode runs in parallel with the next strip's GPU+memcpy work.
///
/// returns the dimensions written, or `None` for a sub-pixel selection or
/// no-monitor-intersect rect (gpu_stitch's same conditions)
pub(crate) fn gpu_stitch_to_png<W: Write>(
    ctx: &StitchCtx<'_>,
    corner_a: (f64, f64),
    corner_b: (f64, f64),
    compression: crate::cli::Compression,
    writer: W,
) -> Result<Option<(u32, u32)>> {
    let Some(plan) = intended_output(ctx.placements, corner_a, corner_b) else {
        return Ok(None);
    };
    let (out_w, out_h) = plan.dims;
    let (min_x, min_y, max_x, max_y) = plan.bounds;
    let tile_size = ctx.device.limits().max_texture_dimension_2d;
    let tiles_tall = out_h.div_ceil(tile_size);

    // strip buffer covers one tile-row band. peak rgba memory is
    // strip_h_max * out_w * 4 instead of out_h * out_w * 4 -- for any stitch
    // taller than one tile this saves memory proportional to tiles_tall
    // and skips the alloc+zero of the rows we'd never have written
    let strip_h_max = tile_size.min(out_h);
    let row_stride_bytes = out_w as usize * 4;
    ensure_alloc_fits(out_w, strip_h_max)?;
    let mut strip = vec![0u8; row_stride_bytes * strip_h_max as usize];

    // when the selection sits fully inside a single monitor's logical
    // rect there are no gaps anywhere in the output. the per-strip fill
    // to transparent black is then pure wasted bandwidth, on the order
    // of out_w * tile_size * 4 per strip
    let no_gaps = plan.intersecting.len() == 1 && {
        let p = &ctx.placements[plan.intersecting[0]];
        let (lx, ly, lw, lh) = p.logical_rect();
        lx <= min_x && ly <= min_y && lx + lw >= max_x && ly + lh >= max_y
    };

    // streaming stays on TruecolorAlpha: the strip is ~99 MB on a 3x4k
    // stitch, and the RGBA->RGB repack would put ~12 ms of serial work on
    // the critical path. mtpng's parallel deflate (Fast + zlib-rs) runs
    // alongside the next strip's GPU+memcpy work, so shrinking the encode
    // here doesn't shorten total wall time -- but adding the repack would.
    // the buffered single-output path (write_png) still goes RGB because
    // there's no parallel encode to mask the repack against
    write_png_streaming(
        out_w,
        out_h,
        compression,
        crate::image::PngColor::Rgba,
        writer,
        |encoder| {
            for ty in 0..tiles_tall {
                let tile_y0 = ty * tile_size;
                let tile_h = (out_h - tile_y0).min(tile_size);
                let strip_bytes = row_stride_bytes * tile_h as usize;
                if !no_gaps {
                    strip[..strip_bytes].fill(0);
                }
                stitch_tile_row(ctx, &plan, ty, tile_size, &mut strip[..strip_bytes], 0)?;
                encoder
                    .write_image_rows(&strip[..strip_bytes])
                    .map_err(|e| anyhow!("mtpng write_image_rows: {e}"))?;
            }
            Ok(())
        },
    )?;
    Ok(Some((out_w, out_h)))
}

/// submit + collect all tiles in one horizontal tile-row band into `target`,
/// pipelined 2-deep so the GPU renders tile N+1 while the cpu scatters
/// tile N's pixels. `target_row_start` is the first destination row within
/// `target` -- the buffered path passes `ty * tile_size` (writing into the
/// full rgba); the streaming path passes 0 (writing into a reused strip).
/// dst stride is `plan.dims.0 * 4` for both paths
fn stitch_tile_row(
    ctx: &StitchCtx<'_>,
    plan: &IntendedOutput,
    ty: u32,
    tile_size: u32,
    target: &mut [u8],
    target_row_start: usize,
) -> Result<()> {
    let (out_w, out_h) = plan.dims;
    let (min_x, min_y, _, _) = plan.bounds;
    let inv_scale = 1.0 / plan.max_scale;
    let tile_y0 = ty * tile_size;
    let tile_h = (out_h - tile_y0).min(tile_size);
    let tiles_wide = out_w.div_ceil(tile_size);
    let row_stride_bytes = (out_w as usize) * 4;

    let mut prev: Option<InFlightTile> = None;
    for tx in 0..tiles_wide {
        let tile_x0 = tx * tile_size;
        let tile_w = (out_w - tile_x0).min(tile_size);
        let tile_vd = (
            min_x + tile_x0 as f64 * inv_scale,
            min_y + tile_y0 as f64 * inv_scale,
            min_x + (tile_x0 + tile_w) as f64 * inv_scale,
            min_y + (tile_y0 + tile_h) as f64 * inv_scale,
        );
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

/// a tile's GPU work has been submitted; this holds what `collect_tile`
/// needs to wait for it and copy the result into the output buffer. owns
/// the staging buffer rather than borrowing the destination slice so the
/// caller can submit the next tile while the previous one's `collect_tile`
/// still holds the dst `&mut`
struct InFlightTile {
    staging: wgpu::Buffer,
    recv: std::sync::mpsc::Receiver<Result<(), wgpu::BufferAsyncError>>,
    submission_index: wgpu::SubmissionIndex,
    tile_w: u32,
    tile_h: u32,
    /// wgpu's bytes-per-row in the staging buffer (next_multiple_of 256)
    bpr: u32,
    dest: TileDest,
}

/// submit one tile's render + texture-to-buffer copy, kick off the staging
/// buffer's map_async, and return an `InFlightTile` the caller can later
/// collect. the GPU runs the work in the background, so submitting the
/// next tile before collecting this one lets the next render overlap the
/// previous tile's CPU memcpy
fn submit_tile(
    ctx: &StitchCtx<'_>,
    intersecting: &[usize],
    tile_vd: (f64, f64, f64, f64),
    max_scale: f64,
    tile_w: u32,
    tile_h: u32,
    dest: TileDest,
) -> InFlightTile {
    let (vd_min_x, vd_min_y, vd_max_x, vd_max_y) = tile_vd;

    let tile_tex = rgba8_texture(
        ctx.device,
        "stitch-tile",
        tile_w,
        tile_h,
        wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
    );
    let tile_view = tile_tex.create_view(&Default::default());

    // build a quad per intersecting monitor that overlaps THIS tile. monitors
    // entirely outside this tile's VD rect contribute nothing
    let mut bind_groups: Vec<wgpu::BindGroup> = Vec::new();
    let mut uniforms_holder: Vec<wgpu::Buffer> = Vec::new();
    for &i in intersecting {
        let p = &ctx.placements[i];
        let (cx, cy, cw, ch) = p.logical_rect();
        let ix0 = cx.max(vd_min_x);
        let iy0 = cy.max(vd_min_y);
        let ix1 = (cx + cw).min(vd_max_x);
        let iy1 = (cy + ch).min(vd_max_y);
        if ix1 <= ix0 || iy1 <= iy0 {
            continue;
        }

        // dst pixel coords are tile-local (0..tile_w / 0..tile_h)
        let dst_x0 = (ix0 - vd_min_x) * max_scale;
        let dst_y0 = (iy0 - vd_min_y) * max_scale;
        let dst_x1 = (ix1 - vd_min_x) * max_scale;
        let dst_y1 = (iy1 - vd_min_y) * max_scale;

        // clip-space y=+1 top, y=-1 bottom; matches copy_texture_to_buffer's
        // top-row-first ordering
        let clip_x_left = (dst_x0 / tile_w as f64) * 2.0 - 1.0;
        let clip_x_right = (dst_x1 / tile_w as f64) * 2.0 - 1.0;
        let clip_y_top = 1.0 - (dst_y0 / tile_h as f64) * 2.0;
        let clip_y_bot = 1.0 - (dst_y1 / tile_h as f64) * 2.0;

        // u = (vd_offset_into_monitor * physical_per_logical) / physical_size
        // = vd_offset_into_monitor / logical_size - physical and the scale
        // factor cancel out, so we just divide by logical width/height
        let u_left = (ix0 - cx) / cw;
        let u_right = (ix1 - cx) / cw;
        let v_top = (iy0 - cy) / ch;
        let v_bot = (iy1 - cy) / ch;

        let uniforms = StitchUniforms {
            dst_clip: [
                clip_x_left as f32,
                clip_y_top as f32,
                clip_x_right as f32,
                clip_y_bot as f32,
            ],
            src_uv: [u_left as f32, v_top as f32, u_right as f32, v_bot as f32],
        };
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
        uniforms_holder.push(buf);
    }

    let mut encoder = ctx.device.create_command_encoder(&Default::default());
    {
        let mut rpass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("stitch-tile"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &tile_view,
                resolve_target: None,
                depth_slice: None,
                // clear to transparent: monitor-gap pixels not covered by
                // any quad keep alpha=0. covered pixels get alpha=1 from
                // the fragment shader (REPLACE blend), so the output is
                // solid monitors over transparent gaps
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

    // wgpu requires bytes_per_row to be a multiple of 256
    let bpr = (tile_w * 4).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
    // pool the staging buffer: across daemon requests with a stable
    // monitor layout the size matches and we skip ~96 MB of mmap+munmap
    let staging = ctx.staging_pool.acquire(bpr as u64 * tile_h as u64);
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

    let slice = staging.slice(..);
    let (sender, recv) = std::sync::mpsc::channel();
    slice.map_async(wgpu::MapMode::Read, move |result| {
        let _ = sender.send(result);
    });

    InFlightTile {
        staging,
        recv,
        submission_index,
        tile_w,
        tile_h,
        bpr,
        dest,
    }
}

/// wait for a submitted tile's GPU work and staging mapping, then copy the
/// pixels into `target`. uses `submission_index` so a poll here only waits
/// for this tile's submission -- pipelining works because any later
/// submission keeps progressing on the GPU while we're memcpying
fn collect_tile(ctx: &StitchCtx<'_>, t: InFlightTile, target: &mut [u8]) -> Result<()> {
    ctx.device
        .poll(wgpu::PollType::Wait {
            submission_index: Some(t.submission_index),
            timeout: None,
        })
        .map_err(|e| anyhow!("device.poll: {e}"))?;
    t.recv
        .recv()
        .map_err(|e| anyhow!("map channel: {e}"))?
        .map_err(|e| anyhow!("buffer map: {e}"))?;

    let mapped = t.staging.slice(..).get_mapped_range();
    let row_bytes = (t.tile_w as usize) * 4;
    let src_stride = t.bpr as usize;
    let tile_h_usize = t.tile_h as usize;
    let TileDest {
        col_offset_bytes,
        row_start,
        row_stride_bytes,
    } = t.dest;
    // fast path: one tile column, no wgpu row padding, no dst col offset.
    // the whole tile is one contiguous slice in both src and dst, so a
    // single bulk memcpy handles it
    if src_stride == row_bytes && row_stride_bytes == row_bytes && col_offset_bytes == 0 {
        let start = row_start * row_stride_bytes;
        target[start..start + tile_h_usize * row_bytes]
            .copy_from_slice(&mapped[..tile_h_usize * src_stride]);
    } else {
        // per-row scatter, rayon-parallel. the read side is the wgpu
        // host-mapped staging buffer, which is often write-combined or
        // otherwise uncached on the cpu side -- single-thread reads cap
        // around 2-3 GB/s. splitting rows across cores lifts that
        // proportionally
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

/// refuse stitches that would not safely fit in physical memory.
///
/// MemAvailable is the kernel's optimistic estimate, counting reclaimable
/// page cache. an allocation that consumes 70%+ of it forces page commits
/// faster than reclaim can run, and the OOM killer fires on the rgba
/// buffer before the encode even starts. requiring 2x headroom keeps the
/// alloc inside truly-free RAM plus normal slack for mtpng workers,
/// wgpu staging, and the rest of the system
pub(crate) fn ensure_alloc_fits(width: u32, height: u32) -> Result<()> {
    let bytes_needed: u64 = (width as u64) * (height as u64) * 4;
    let Some(available) = available_memory_bytes() else {
        return Ok(());
    };
    if bytes_needed.saturating_mul(2) > available {
        const GIB: f64 = (1u64 << 30) as f64;
        bail!(
            "{}x{} would need ~{:.1} GiB with headroom; only {:.1} GiB available",
            width,
            height,
            bytes_needed as f64 * 2.0 / GIB,
            available as f64 / GIB,
        );
    }
    Ok(())
}

/// parse MemAvailable from /proc/meminfo. None on non-linux or on any
/// parse failure - callers treat that as "skip the check"
fn available_memory_bytes() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let s = std::fs::read_to_string("/proc/meminfo").ok()?;
        for line in s.lines() {
            if let Some(rest) = line.strip_prefix("MemAvailable:") {
                let kib: u64 = rest.split_whitespace().next()?.parse().ok()?;
                return Some(kib * 1024);
            }
        }
        None
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}
