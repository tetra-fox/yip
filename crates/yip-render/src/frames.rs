//! per-tick frame conversion for recording
//!
//! each tick imports the newest stream buffer into wgpu, renders it through the
//! stitch pipeline into an RGBA target, and reads it back. the render pass does
//! the byte reorder (BGRA sources), the crop and undoing the source's rotation
//! or mirroring, so the cpu never touches a pixel until the converted frame
//! lands in the reused output buffer
//!
//! the import happens every frame: a fresh VkImage gets a fresh layout acquire,
//! which is what makes the compositor's newest write to the shared memory
//! visible to sampling. importing once and sampling repeatedly freezes on the
//! first frame, because from wgpu's view nothing ever writes the texture again,
//! so no barrier is ever emitted for the foreign writes. the import costs well
//! under a millisecond against a 16.6 ms frame budget

use anyhow::{Context as _, Result};
use wgpu::util::DeviceExt;

use crate::gpu::Prewarmed;
use crate::stitch::{FULL_CLIP, StitchUniforms, rgba8_texture};
use yip_capture::{BufferTransform, DmabufHandle, import_to_wgpu};

/// a sub-rect of the source as it shows on screen, in physical pixels
///
/// the recording region path crops at conversion time so the encoder only ever
/// sees region-sized frames
#[derive(Copy, Clone, Debug)]
pub struct Crop {
  pub x: u32,
  pub y: u32,
  pub w: u32,
  pub h: u32,
}

/// builds the upright quad that draws `crop` over `dst_clip`
///
/// `screen` is the source's on-screen size
fn crop_uniforms(
  transform: BufferTransform,
  screen: (u32, u32),
  crop: Crop,
  dst_clip: [f32; 4],
) -> StitchUniforms {
  let (sw, sh) = (screen.0 as f32, screen.1 as f32);
  let screen_rect = [
    crop.x as f32 / sw,
    crop.y as f32 / sh,
    (crop.x + crop.w) as f32 / sw,
    (crop.y + crop.h) as f32 / sh,
  ];
  StitchUniforms::transformed(transform, screen_rect, dst_clip)
}

pub struct FrameConverter {
  device: wgpu::Device,
  queue: wgpu::Queue,
  pipeline: wgpu::RenderPipeline,
  sampler: wgpu::Sampler,
  bind_group_layout: wgpu::BindGroupLayout,
  /// the source transform this converter undoes
  ///
  /// a frame with another one needs a new converter
  transform: BufferTransform,
  uniforms: wgpu::Buffer,
  target: wgpu::Texture,
  staging: wgpu::Buffer,
  /// staging buffer bytes per row
  ///
  /// width*4 rounded up to wgpu's 256-byte copy alignment
  bpr: u32,
  width: u32,
  height: u32,
  /// letterbox mode: clear the target each convert (black bars)
  clear: bool,
  /// the device's fault record, checked before a frame is handed on
  faults: std::sync::Arc<crate::gpu::Faults>,
  /// the converted frame, reused across ticks
  ///
  /// holding the last conversion here is what makes repeat-frame pacing free: a
  /// tick with no new capture just re-encodes this buffer
  pub rgba: Vec<u8>,
}

impl FrameConverter {
  /// builds a converter whose frames are `crop` of the upright source
  ///
  /// `buffer_size` is the source buffer's full dimensions and `transform` how
  /// it's turned against the screen. `crop` selects the on-screen sub-rect that
  /// becomes the output frame (`None` = the whole source)
  pub fn new(
    warmed: &Prewarmed,
    buffer_size: (u32, u32),
    transform: BufferTransform,
    crop: Option<Crop>,
  ) -> Self {
    Self::build(warmed, buffer_size, transform, crop, None)
  }

  /// builds a converter that letterboxes the whole source into `target`
  ///
  /// used after a recorded source resizes or turns, when the encoder's
  /// dimensions are locked but the on-screen size changed. aspect is preserved
  /// and the bars are black
  pub fn new_fit(
    warmed: &Prewarmed,
    buffer_size: (u32, u32),
    transform: BufferTransform,
    target: (u32, u32),
  ) -> Self {
    Self::build(warmed, buffer_size, transform, None, Some(target))
  }

  fn build(
    warmed: &Prewarmed,
    buffer_size: (u32, u32),
    transform: BufferTransform,
    crop: Option<Crop>,
    fit: Option<(u32, u32)>,
  ) -> Self {
    let device = warmed.device.clone();
    let queue = warmed.queue.clone();
    let res = warmed.stitch_resources.clone();

    let screen = transform.screen_size(buffer_size);
    let crop = crop.unwrap_or(Crop {
      x: 0,
      y: 0,
      w: screen.0,
      h: screen.1,
    });
    let (width, height) = fit.unwrap_or((crop.w, crop.h));
    // letterbox: scale the source to fit the fixed target, centered. full-quad
    // otherwise
    let dst_clip = if let Some((tw, th)) = fit {
      let scale = (f64::from(tw) / f64::from(screen.0)).min(f64::from(th) / f64::from(screen.1));
      let qw = (f64::from(screen.0) * scale / f64::from(tw)) as f32;
      let qh = (f64::from(screen.1) * scale / f64::from(th)) as f32;
      [-qw, qh, qw, -qh]
    } else {
      FULL_CLIP
    };
    let uniforms = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
      label: Some("rec-frame-uniforms"),
      contents: bytemuck::cast_slice(&[crop_uniforms(transform, screen, crop, dst_clip)]),
      usage: wgpu::BufferUsages::UNIFORM,
    });

    let target = rgba8_texture(
      &device,
      "rec-frame-target",
      width,
      height,
      wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
    );
    let bpr = (width * 4).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
    tracing::debug!(
      ?buffer_size,
      ?transform,
      ?crop,
      width,
      height,
      letterbox = fit.is_some(),
      "frame converter built",
    );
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
      transform,
      uniforms,
      target,
      staging,
      bpr,
      width,
      height,
      clear: fit.is_some(),
      faults: warmed.faults.clone(),
      rgba: vec![0u8; (width * height * 4) as usize],
    }
  }

  /// returns the output frame's size
  ///
  /// a rebuild keeps it at the encoder's size
  pub const fn size(&self) -> (u32, u32) {
    (self.width, self.height)
  }

  /// returns the source transform this converter undoes
  pub const fn transform(&self) -> BufferTransform {
    self.transform
  }

  /// renders `frame` and reads it back into `self.rgba`
  ///
  /// `frame` is a dmabuf of the size and transform this converter was built
  /// for. synchronous: when this returns, the gpu is done with the source
  /// buffer and its producer may reuse it
  pub fn convert(&mut self, frame: DmabufHandle) -> Result<()> {
    // fresh import per frame. the module doc says why a once-only import
    // freezes on the first frame
    let texture =
      import_to_wgpu(&self.device, frame, "rec-capture").context("importing the frame's dmabuf")?;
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
          resource: self.uniforms.as_entire_binding(),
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
      // the receiver is gone only when an error path already dropped the readback
      let _ = sender.send(result);
    });
    let polled = self.device.poll(wgpu::PollType::Wait {
      submission_index: Some(submission),
      timeout: Some(crate::gpu::SUBMISSION_TIMEOUT),
    });
    // a fault is the cause of whatever the wait and the map report after it
    self.faults.check()?;
    polled.context("waiting for the gpu")?;
    recv
      .recv()
      .context("receiving the staging map result")?
      .context("mapping the staging buffer")?;
    {
      let mapped = slice
        .get_mapped_range()
        .context("reading the mapped staging buffer")?;
      let row = (self.width * 4) as usize;
      let src_stride = self.bpr as usize;
      // parallel rows: the mapped staging buffer is often
      // write-combined/uncached on the cpu, and splitting the read
      // across cores lifts the bandwidth, same as the stitch's
      // collect_tile
      use rayon::prelude::*;
      self
        .rgba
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

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn crop_samples_the_on_screen_rect_for_every_transform() {
    // a 4x6 screen, cropped to the 2x3 rect at (1, 2). each output pixel
    // must sample the buffer pixel that shows at the matching screen pixel
    let screen = (4, 6);
    let crop = Crop {
      x: 1,
      y: 2,
      w: 2,
      h: 3,
    };
    for t in [
      BufferTransform::Normal,
      BufferTransform::Rotate90,
      BufferTransform::Rotate180,
      BufferTransform::Rotate270,
      BufferTransform::Flipped,
      BufferTransform::Flipped90,
      BufferTransform::Flipped180,
      BufferTransform::Flipped270,
    ] {
      let buffer = t.screen_size(screen);
      let u = crop_uniforms(t, screen, crop, FULL_CLIP);
      for dy in 0..crop.h {
        for dx in 0..crop.w {
          let corner = (
            (dx as f32 + 0.5) / crop.w as f32,
            (dy as f32 + 0.5) / crop.h as f32,
          );
          let (su, sv) = u.sample_at(corner);
          let sampled = ((su * buffer.0 as f32) as u32, (sv * buffer.1 as f32) as u32);
          assert_eq!(
            sampled,
            t.buffer_pixel(crop.x + dx, crop.y + dy, buffer),
            "{t:?} output ({dx}, {dy})"
          );
        }
      }
    }
  }
}
