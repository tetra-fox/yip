//! per-tick frame conversion for recording: the stream's two dmabuf
//! buffers are imported into wgpu once, and each tick renders the
//! newest one through the stitch pipeline into an RGBA target and
//! reads it back. the render pass is where the byte reorder (BGRA
//! sources) and the y-flip happen, so the cpu never touches a pixel
//! until the converted frame lands in the reused output buffer

use anyhow::{Context as _, Result, anyhow};
use wgpu::util::DeviceExt;

use crate::capture::dmabuf::{DmabufHandle, import_to_wgpu};
use crate::capture::wayland::stream::STREAM_BUFFERS;
use crate::gpu::Prewarmed;
use crate::stitch::{StitchUniforms, rgba8_texture};

pub struct FrameConverter {
    device: wgpu::Device,
    queue: wgpu::Queue,
    pipeline: wgpu::RenderPipeline,
    /// per buffer, indexed [buffer][y_invert as usize]
    bind_groups: [[wgpu::BindGroup; 2]; STREAM_BUFFERS],
    target: wgpu::Texture,
    staging: wgpu::Buffer,
    /// wgpu row alignment padding in the staging buffer
    bpr: u32,
    width: u32,
    height: u32,
    /// the converted frame, reused across ticks. holding the last
    /// conversion here is what makes repeat-frame pacing free: a tick
    /// with no new capture just re-encodes this buffer
    pub rgba: Vec<u8>,
}

impl FrameConverter {
    pub fn new(
        warmed: &Prewarmed,
        handles: [DmabufHandle; STREAM_BUFFERS],
        width: u32,
        height: u32,
    ) -> Result<Self> {
        let device = warmed.device.clone();
        let queue = warmed.queue.clone();
        let res = warmed.stitch_resources.clone();

        let full_quad = |y_invert: bool| StitchUniforms {
            dst_clip: [-1.0, 1.0, 1.0, -1.0],
            src_uv: if y_invert {
                [0.0, 1.0, 1.0, 0.0]
            } else {
                [0.0, 0.0, 1.0, 1.0]
            },
        };
        let uniform = |y_invert: bool| {
            device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("rec-frame-uniforms"),
                contents: bytemuck::cast_slice(&[full_quad(y_invert)]),
                usage: wgpu::BufferUsages::UNIFORM,
            })
        };
        let uniforms = [uniform(false), uniform(true)];

        let mut bind_groups: Vec<[wgpu::BindGroup; 2]> = Vec::with_capacity(STREAM_BUFFERS);
        for (i, handle) in handles.into_iter().enumerate() {
            let texture = import_to_wgpu(&device, handle, "rec-capture")
                .with_context(|| format!("importing stream buffer {i}"))?;
            let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
            let bg = |uni: &wgpu::Buffer| {
                device.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("rec-frame-bg"),
                    layout: &res.bind_group_layout,
                    entries: &[
                        wgpu::BindGroupEntry {
                            binding: 0,
                            resource: wgpu::BindingResource::TextureView(&view),
                        },
                        wgpu::BindGroupEntry {
                            binding: 1,
                            resource: wgpu::BindingResource::Sampler(&res.stitch_sampler),
                        },
                        wgpu::BindGroupEntry {
                            binding: 2,
                            resource: uni.as_entire_binding(),
                        },
                    ],
                })
            };
            bind_groups.push([bg(&uniforms[0]), bg(&uniforms[1])]);
            // the imported texture stays alive through the bind groups'
            // view reference; no separate owner needed
        }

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

        Ok(Self {
            device,
            queue,
            pipeline: res.stitch_pipeline,
            bind_groups: bind_groups
                .try_into()
                .unwrap_or_else(|_| unreachable!("exactly STREAM_BUFFERS groups")),
            target,
            staging,
            bpr,
            width,
            height,
            rgba: vec![0u8; (width * height * 4) as usize],
        })
    }

    /// render stream buffer `index` into the RGBA target and read it
    /// back into `self.rgba`. synchronous: when this returns, the gpu is
    /// done with the source buffer and it's safe to re-arm
    pub fn convert(&mut self, index: usize, y_invert: bool) -> Result<()> {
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
                        // the quad covers the whole target; nothing to clear
                        load: wgpu::LoadOp::Load,
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            rpass.set_pipeline(&self.pipeline);
            rpass.set_bind_group(0, &self.bind_groups[index][usize::from(y_invert)], &[]);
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
            if src_stride == row {
                let len = self.rgba.len();
                self.rgba.copy_from_slice(&mapped[..len]);
            } else {
                for (dst, src) in self
                    .rgba
                    .chunks_exact_mut(row)
                    .zip(mapped.chunks_exact(src_stride))
                {
                    dst.copy_from_slice(&src[..row]);
                }
            }
        }
        self.staging.unmap();
        Ok(())
    }
}
