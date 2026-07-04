//! per-tick frame conversion for recording: each tick imports the
//! newest stream buffer into wgpu, renders it through the stitch
//! pipeline into an RGBA target, and reads it back. the render pass is
//! where the byte reorder (BGRA sources) and the y-flip happen, so the
//! cpu never touches a pixel until the converted frame lands in the
//! reused output buffer.
//!
//! the import is deliberately per frame, not once at startup: a fresh
//! VkImage gets a fresh layout acquire, which is what makes the
//! compositor's newest write to the shared memory visible to sampling.
//! importing once and sampling repeatedly freezes on the first frame,
//! because from wgpu's view nothing ever writes the texture again, so
//! no barrier is ever emitted for the foreign writes. the import costs
//! well under a millisecond against a 16.6 ms frame budget

use anyhow::{Context as _, Result, anyhow};
use wgpu::util::DeviceExt;

use crate::capture::dmabuf::{DmabufHandle, import_to_wgpu};
use crate::capture::wayland::stream::STREAM_BUFFERS;
use crate::gpu::Prewarmed;
use crate::stitch::{StitchUniforms, rgba8_texture};

/// a sub-rect of the source buffer, in physical pixels. the recording
/// region path crops at conversion time so the encoder only ever sees
/// region-sized frames
#[derive(Copy, Clone, Debug)]
pub struct Crop {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

pub struct FrameConverter {
    device: wgpu::Device,
    queue: wgpu::Queue,
    pipeline: wgpu::RenderPipeline,
    sampler: wgpu::Sampler,
    bind_group_layout: wgpu::BindGroupLayout,
    /// import descriptions for the stream's buffers; each convert dups
    /// the fd for its per-frame import
    sources: [DmabufHandle; STREAM_BUFFERS],
    /// uniform buffers indexed by y_invert
    uniforms: [wgpu::Buffer; 2],
    target: wgpu::Texture,
    staging: wgpu::Buffer,
    /// wgpu row alignment padding in the staging buffer
    bpr: u32,
    width: u32,
    height: u32,
    /// letterbox mode: clear the target each convert (black bars)
    clear: bool,
    /// the converted frame, reused across ticks. holding the last
    /// conversion here is what makes repeat-frame pacing free: a tick
    /// with no new capture just re-encodes this buffer
    pub rgba: Vec<u8>,
}

impl FrameConverter {
    /// `src_size` is the stream buffer's full dimensions; `crop` selects
    /// the sub-rect that becomes the output frame (`None` = whole buffer)
    pub fn new(
        warmed: &Prewarmed,
        handles: [DmabufHandle; STREAM_BUFFERS],
        src_size: (u32, u32),
        crop: Option<Crop>,
    ) -> Self {
        Self::build(warmed, handles, src_size, crop, None)
    }

    /// letterbox the whole source into a fixed `target`: used after a
    /// recorded window resizes, when the encoder's dimensions are
    /// locked but the buffer's changed. aspect is preserved; the bars
    /// are black
    pub fn new_fit(
        warmed: &Prewarmed,
        handles: [DmabufHandle; STREAM_BUFFERS],
        src_size: (u32, u32),
        target: (u32, u32),
    ) -> Self {
        Self::build(warmed, handles, src_size, None, Some(target))
    }

    fn build(
        warmed: &Prewarmed,
        handles: [DmabufHandle; STREAM_BUFFERS],
        src_size: (u32, u32),
        crop: Option<Crop>,
        fit: Option<(u32, u32)>,
    ) -> Self {
        let device = warmed.device.clone();
        let queue = warmed.queue.clone();
        let res = warmed.stitch_resources.clone();

        let (src_w, src_h) = (src_size.0 as f32, src_size.1 as f32);
        let crop = crop.unwrap_or(Crop {
            x: 0,
            y: 0,
            w: src_size.0,
            h: src_size.1,
        });
        let (width, height) = fit.unwrap_or((crop.w, crop.h));
        // letterbox: scale the source to fit the fixed target,
        // centered; full-quad otherwise
        let dst_clip = if let Some((tw, th)) = fit {
            let scale =
                (f64::from(tw) / f64::from(src_size.0)).min(f64::from(th) / f64::from(src_size.1));
            let qw = (f64::from(src_size.0) * scale / f64::from(tw)) as f32;
            let qh = (f64::from(src_size.1) * scale / f64::from(th)) as f32;
            [-qw, qh, qw, -qh]
        } else {
            [-1.0, 1.0, 1.0, -1.0]
        };
        // the crop's rows in an unflipped buffer are y..y+h top-down; in
        // a y-inverted buffer the same screen rows live at
        // (src_h - y - h)..(src_h - y), and sampling walks them bottom-up
        let quad = |y_invert: bool| {
            let u0 = crop.x as f32 / src_w;
            let u1 = (crop.x + crop.w) as f32 / src_w;
            let (v_top, v_bottom) = if y_invert {
                (
                    (src_size.1 - crop.y) as f32 / src_h,
                    (src_size.1 - crop.y - crop.h) as f32 / src_h,
                )
            } else {
                (crop.y as f32 / src_h, (crop.y + crop.h) as f32 / src_h)
            };
            StitchUniforms {
                dst_clip,
                src_uv: [u0, v_top, u1, v_bottom],
            }
        };
        let uniform = |y_invert: bool| {
            device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("rec-frame-uniforms"),
                contents: bytemuck::cast_slice(&[quad(y_invert)]),
                usage: wgpu::BufferUsages::UNIFORM,
            })
        };
        let uniforms = [uniform(false), uniform(true)];

        let target = rgba8_texture(
            &device,
            "rec-frame-target",
            width,
            height,
            wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        );
        let bpr = (width * 4).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
        let staging = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("rec-frame-staging"),
            size: u64::from(bpr) * u64::from(height),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });

        Self {
            device,
            queue,
            pipeline: res.stitch_pipeline,
            sampler: res.stitch_sampler,
            bind_group_layout: res.bind_group_layout,
            sources: handles,
            uniforms,
            target,
            staging,
            bpr,
            width,
            height,
            clear: fit.is_some(),
            rgba: vec![0u8; (width * height * 4) as usize],
        }
    }

    /// render stream buffer `index` into the RGBA target and read it
    /// back into `self.rgba`. synchronous: when this returns, the gpu is
    /// done with the source buffer and it's safe to re-arm
    pub fn convert(&mut self, index: usize, y_invert: bool) -> Result<()> {
        // fresh import per frame; see the module doc for why once-only
        // import freezes on the first frame
        let texture = import_to_wgpu(
            &self.device,
            self.sources[index].try_clone()?,
            "rec-capture",
        )
        .with_context(|| format!("importing stream buffer {index}"))?;
        let src_view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let bind_group = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("rec-frame-bg"),
            layout: &self.bind_group_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&src_view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(&self.sampler),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: self.uniforms[usize::from(y_invert)].as_entire_binding(),
                },
            ],
        });
        let view = self
            .target
            .create_view(&wgpu::TextureViewDescriptor::default());
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        {
            let mut rpass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("rec-frame"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    resolve_target: None,
                    depth_slice: None,
                    ops: wgpu::Operations {
                        load: if self.clear {
                            // letterboxed: black bars around the quad
                            wgpu::LoadOp::Clear(wgpu::Color::BLACK)
                        } else {
                            // the quad covers the whole target
                            wgpu::LoadOp::Load
                        },
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            rpass.set_pipeline(&self.pipeline);
            rpass.set_bind_group(0, &bind_group, &[]);
            rpass.draw(0..4, 0..1);
        }
        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture: &self.target,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &self.staging,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(self.bpr),
                    rows_per_image: Some(self.height),
                },
            },
            wgpu::Extent3d {
                width: self.width,
                height: self.height,
                depth_or_array_layers: 1,
            },
        );
        let submission = self.queue.submit(std::iter::once(encoder.finish()));

        let slice = self.staging.slice(..);
        let (sender, recv) = std::sync::mpsc::channel();
        slice.map_async(wgpu::MapMode::Read, move |result| {
            let _ = sender.send(result);
        });
        self.device
            .poll(wgpu::PollType::Wait {
                submission_index: Some(submission),
                timeout: None,
            })
            .map_err(|e| anyhow!("device.poll: {e}"))?;
        recv.recv()
            .map_err(|e| anyhow!("map channel: {e}"))?
            .map_err(|e| anyhow!("buffer map: {e}"))?;
        {
            let mapped = slice
                .get_mapped_range()
                .map_err(|e| anyhow!("get_mapped_range: {e}"))?;
            let row = (self.width * 4) as usize;
            let src_stride = self.bpr as usize;
            // parallel rows: the mapped staging buffer is often
            // write-combined/uncached on the cpu, and splitting the read
            // across cores lifts the bandwidth, same as the stitch's
            // collect_tile
            use rayon::prelude::*;
            self.rgba
                .par_chunks_exact_mut(row)
                .zip(mapped.par_chunks_exact(src_stride))
                .for_each(|(dst, src)| {
                    dst.copy_from_slice(&src[..row]);
                });
        }
        self.staging.unmap();
        Ok(())
    }
}
