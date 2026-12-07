//! turns captures into sampleable textures, upright and ready to stitch

use anyhow::Result;
#[cfg(target_os = "linux")]
use wgpu::util::DeviceExt;

#[cfg(target_os = "linux")]
use yip_capture::BufferTransform;
use yip_capture::{OutputCapture, OutputSource};

use super::StitchResources;
#[cfg(target_os = "linux")]
use super::{FULL_CLIP, StitchUniforms};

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
