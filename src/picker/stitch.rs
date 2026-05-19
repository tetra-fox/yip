//! GPU-side region/full-desktop stitch: takes captured outputs (shm uploads
//! or imported dmabufs) and a logical-coord rect, renders the rect into a
//! destination texture, reads it back as RGBA bytes.
//!
//! Used in three places:
//! - The picker (drag-release -> final selection).
//! - The no-flag full-desktop capture (bounding box across all displays).
//! - Explicit `-r x,y,w,h` region capture (may span monitors).
//!
//! Picker-only state (windows, surfaces, render pipeline) lives in
//! [`super::render`]; this file is the stitch logic + the shared resources
//! both paths need (bind-group layout, stitch pipeline, screenshot upload)

use anyhow::{Result, anyhow};
use bytemuck::{Pod, Zeroable};
use wgpu::util::DeviceExt;

#[cfg(target_os = "linux")]
use crate::capture::dmabuf;
use crate::image::Picture;

use super::render::{Prewarmed, save_pipeline_cache};
use super::{OutputCapture, OutputSource};

/// drags smaller than this in either axis are treated as a misclick - the
/// picker keeps running rather than emitting a near-zero-pixel region
const MIN_DRAG_LOGICAL_PX: f64 = 2.0;

/// `pub(super)` so [`super::render::pipeline_cache_path`] can hash this
/// alongside the picker shader - the on-disk pipeline cache must invalidate
/// when either shader's source changes
pub(super) const STITCH_SHADER: &str = include_str!("../shaders/stitch.wgsl");

/// borrowed view of just the fields [`gpu_stitch`] needs. Both
/// [`super::render::PickerState`] (interactive picker path) and
/// [`HeadlessStitch`] (no-flag full-desktop path) produce one of these via
/// their `stitch_ctx()` method, so the actual stitch + readback code is
/// shared
pub(crate) struct StitchCtx<'a> {
    pub(crate) device: &'a wgpu::Device,
    pub(crate) queue: &'a wgpu::Queue,
    pub(crate) placements: &'a [OutputCapture],
    pub(crate) screenshot_views: &'a [wgpu::TextureView],
    pub(crate) stitch_pipeline: &'a wgpu::RenderPipeline,
    pub(crate) stitch_sampler: &'a wgpu::Sampler,
    pub(crate) bind_group_layout: &'a wgpu::BindGroupLayout,
}

/// owned bundle of stitch-relevant GPU + capture state, without any picker
/// UI (no windows, no picker pipeline). Built by [`create_headless_stitch`]
/// for the full-desktop / explicit-region capture paths
pub(crate) struct HeadlessStitch {
    device: wgpu::Device,
    queue: wgpu::Queue,
    placements: Vec<OutputCapture>,
    screenshot_views: Vec<wgpu::TextureView>,
    stitch_pipeline: wgpu::RenderPipeline,
    stitch_sampler: wgpu::Sampler,
    bind_group_layout: wgpu::BindGroupLayout,
}

impl HeadlessStitch {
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

/// GPU resources both the picker and the headless stitch path build: the
/// shared bind-group layout + pipeline layout (the picker reuses these for
/// its own fragment pipeline), and the stitch-specific sampler + pipeline
pub(super) struct StitchResources {
    pub(super) bind_group_layout: wgpu::BindGroupLayout,
    pub(super) pipeline_layout: wgpu::PipelineLayout,
    pub(super) stitch_pipeline: wgpu::RenderPipeline,
    pub(super) stitch_sampler: wgpu::Sampler,
}

pub(super) fn build_stitch_resources(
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
/// uploaded screenshot textures (or imported dmabufs), stitch pipeline,
/// sampler, bind-group-layout. No picker UI. Both `create_picker_state` and
/// the headless full-desktop / region paths use this; the picker adds its
/// own pipeline + windows on top of the result
pub(crate) fn create_headless_stitch(
    captures: Vec<OutputCapture>,
    warmed: &Prewarmed,
) -> Result<HeadlessStitch> {
    let device = warmed.device.clone();
    let queue = warmed.queue.clone();
    let StitchResources {
        bind_group_layout,
        stitch_pipeline,
        stitch_sampler,
        ..
    } = build_stitch_resources(&device, warmed.pipeline_cache.as_ref());
    if let Some(cache) = warmed.pipeline_cache.as_ref() {
        save_pipeline_cache(cache, &warmed.adapter);
    }
    let (placements, screenshot_views) = upload_screenshots(
        &device,
        &queue,
        captures,
        &stitch_pipeline,
        &stitch_sampler,
        &bind_group_layout,
    )?;
    Ok(HeadlessStitch {
        device,
        queue,
        placements,
        screenshot_views,
        stitch_pipeline,
        stitch_sampler,
        bind_group_layout,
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
    let min_x = corner_a.0.min(corner_b.0);
    let min_y = corner_a.1.min(corner_b.1);
    let max_x = corner_a.0.max(corner_b.0);
    let max_y = corner_a.1.max(corner_b.1);
    if max_x - min_x < MIN_DRAG_LOGICAL_PX || max_y - min_y < MIN_DRAG_LOGICAL_PX {
        return Ok(None);
    }

    let intersecting: Vec<usize> = ctx
        .placements
        .iter()
        .enumerate()
        .filter_map(|(i, p)| {
            p.logical_intersects(min_x, min_y, max_x, max_y)
                .then_some(i)
        })
        .collect();
    if intersecting.is_empty() {
        return Ok(None);
    }

    // output resolution = highest physical-per-logical scale among intersecting
    // monitors, so a HiDPI region lands in the PNG at native resolution
    let max_scale = intersecting
        .iter()
        .map(|&i| ctx.placements[i].physical_per_logical().0)
        .fold(1.0_f64, f64::max);

    let out_w = ((max_x - min_x) * max_scale).round().max(1.0) as u32;
    let out_h = ((max_y - min_y) * max_scale).round().max(1.0) as u32;
    let tile_size = ctx.device.limits().max_texture_dimension_2d;

    let row_stride_bytes = (out_w as usize) * 4;
    let mut rgba = vec![0u8; row_stride_bytes * out_h as usize];
    let inv_scale = 1.0 / max_scale;

    let tiles_wide = out_w.div_ceil(tile_size);
    let tiles_tall = out_h.div_ceil(tile_size);
    for ty in 0..tiles_tall {
        for tx in 0..tiles_wide {
            let tile_x0 = tx * tile_size;
            let tile_y0 = ty * tile_size;
            let tile_w = (out_w - tile_x0).min(tile_size);
            let tile_h = (out_h - tile_y0).min(tile_size);
            // VD-coord rect this tile covers within the overall selection
            let tile_vd_min_x = min_x + tile_x0 as f64 * inv_scale;
            let tile_vd_max_x = min_x + (tile_x0 + tile_w) as f64 * inv_scale;
            let tile_vd_min_y = min_y + tile_y0 as f64 * inv_scale;
            let tile_vd_max_y = min_y + (tile_y0 + tile_h) as f64 * inv_scale;

            stitch_one_tile(
                ctx,
                &intersecting,
                (tile_vd_min_x, tile_vd_min_y, tile_vd_max_x, tile_vd_max_y),
                max_scale,
                tile_w,
                tile_h,
                TileTarget {
                    rgba: &mut rgba,
                    col_offset_bytes: tile_x0 as usize * 4,
                    row_start: tile_y0 as usize,
                    row_stride_bytes,
                },
            )?;
        }
    }

    Ok(Some(Picture {
        rgba,
        width: out_w,
        height: out_h,
    }))
}

/// where in the final output Vec a single tile's pixels should land
struct TileTarget<'a> {
    rgba: &'a mut [u8],
    col_offset_bytes: usize,
    row_start: usize,
    row_stride_bytes: usize,
}

/// render one tile of the stitch and copy it into the right slot of the
/// output buffer. The tile texture and staging buffer are sized to the
/// actual tile (not the GPU max), so the partial last-row/column tiles
/// don't waste memory
fn stitch_one_tile(
    ctx: &StitchCtx<'_>,
    intersecting: &[usize],
    tile_vd: (f64, f64, f64, f64),
    max_scale: f64,
    tile_w: u32,
    tile_h: u32,
    target: TileTarget,
) -> Result<()> {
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
    let staging = ctx.device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("stitch-staging"),
        size: bpr as u64 * tile_h as u64,
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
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
    ctx.queue.submit(std::iter::once(encoder.finish()));

    let slice = staging.slice(..);
    let (sender, receiver) = std::sync::mpsc::channel();
    slice.map_async(wgpu::MapMode::Read, move |result| {
        let _ = sender.send(result);
    });
    ctx.device
        .poll(wgpu::PollType::wait_indefinitely())
        .map_err(|e| anyhow!("device.poll: {e}"))?;
    receiver
        .recv()
        .map_err(|e| anyhow!("map channel: {e}"))?
        .map_err(|e| anyhow!("buffer map: {e}"))?;

    let mapped = slice.get_mapped_range();
    let row_bytes = (tile_w as usize) * 4;
    let src_stride = bpr as usize;
    // fast path: single contiguous tile (no wgpu padding, no column offset,
    // dst stride matches row width) -> one bulk memcpy. Common case at 4K-
    // and 8K-wide tiles where width%64 == 0 so bpr aligns to 256 naturally
    let tile_h_usize = tile_h as usize;
    let start = target.row_start * target.row_stride_bytes + target.col_offset_bytes;
    if src_stride == row_bytes
        && target.row_stride_bytes == row_bytes
        && target.col_offset_bytes == 0
    {
        target.rgba[start..start + tile_h_usize * row_bytes]
            .copy_from_slice(&mapped[..tile_h_usize * src_stride]);
    } else {
        for row in 0..tile_h_usize {
            let dst_offset =
                (target.row_start + row) * target.row_stride_bytes + target.col_offset_bytes;
            target.rgba[dst_offset..dst_offset + row_bytes]
                .copy_from_slice(&mapped[row * src_stride..row * src_stride + row_bytes]);
        }
    }
    drop(mapped);
    staging.unmap();

    Ok(())
}
