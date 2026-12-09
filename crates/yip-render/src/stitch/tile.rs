//! tiled render and readback, two tiles in flight

use anyhow::{Context, Result};
use rayon::prelude::*;
use wgpu::util::DeviceExt;

use yip_capture::Rect;

use super::{IntendedOutput, StitchCtx, StitchUniforms, rgba8_texture};

/// renders one tile-row band into `target`, two tiles in flight
///
/// the GPU renders tile N+1 while the cpu scatters tile N. `target_row_start` is
/// the first destination row in `target`: the buffered path passes
/// `ty * tile_size` (into the full rgba), the streaming path passes 0 (into a
/// reused strip). dst stride is `plan.dims.0 * 4` for both
pub(super) fn stitch_tile_row(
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
      timeout: Some(crate::gpu::SUBMISSION_TIMEOUT),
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
  scatter_rows(&mapped, t.bpr as usize, t.tile_w, t.tile_h, t.dest, target);
  drop(mapped);
  t.staging.unmap();
  ctx.staging_pool.release(t.staging);
  Ok(())
}

/// copies a tile's rows out of its staging bytes into their place in `target`
///
/// `src` holds `tile_h` rows of `src_stride` bytes, each starting with the
/// tile's `tile_w` pixels and padded to wgpu's row alignment. `target` holds
/// whole output rows
fn scatter_rows(
  src: &[u8],
  src_stride: usize,
  tile_w: u32,
  tile_h: u32,
  dest: TileDest,
  target: &mut [u8],
) {
  let row_bytes = (tile_w as usize) * 4;
  let tile_h = tile_h as usize;
  let TileDest {
    col_offset_bytes,
    row_start,
    row_stride_bytes,
  } = dest;
  // fast path: one tile column, no row padding, no dst col offset, so
  // the whole tile is one contiguous slice on both sides
  if src_stride == row_bytes && row_stride_bytes == row_bytes && col_offset_bytes == 0 {
    let start = row_start * row_stride_bytes;
    target[start..start + tile_h * row_bytes].copy_from_slice(&src[..tile_h * src_stride]);
  } else {
    // per-row scatter, rayon-parallel. the read side is the host-mapped
    // staging buffer, often write-combined/uncached on the cpu, so
    // single-thread reads are slow. splitting rows across cores lifts the read
    // bandwidth
    let dst_start = row_start * row_stride_bytes;
    let dst_end = dst_start + tile_h * row_stride_bytes;
    target[dst_start..dst_end]
      .par_chunks_exact_mut(row_stride_bytes)
      .zip(src.par_chunks_exact(src_stride))
      .for_each(|(dst_row, src_row)| {
        dst_row[col_offset_bytes..col_offset_bytes + row_bytes]
          .copy_from_slice(&src_row[..row_bytes]);
      });
  }
}

#[cfg(test)]
mod tests {
  use super::{TileDest, scatter_rows};

  /// a 2x2 tile whose staging rows carry padding the copy must skip
  const PADDED: [u8; 24] = [
    1, 1, 1, 1, 2, 2, 2, 2, 9, 9, 9, 9, //
    3, 3, 3, 3, 4, 4, 4, 4, 9, 9, 9, 9,
  ];

  #[test]
  fn a_tile_lands_at_its_column_and_row_without_its_padding() {
    // a 3x3 output. the tile is the right two columns of the bottom two rows
    let mut target = [0u8; 36];
    let dest = TileDest {
      col_offset_bytes: 4,
      row_start: 1,
      row_stride_bytes: 12,
    };
    scatter_rows(&PADDED, 12, 2, 2, dest, &mut target);
    #[rustfmt::skip]
    let expected = [
      0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
      0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2,
      0, 0, 0, 0, 3, 3, 3, 3, 4, 4, 4, 4,
    ];
    assert_eq!(target, expected);
  }

  #[test]
  fn an_unpadded_full_width_tile_copies_as_one_block() {
    let src = [1u8, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4];
    // a 2x3 output whose last two rows are the tile
    let mut target = [0u8; 24];
    let dest = TileDest {
      col_offset_bytes: 0,
      row_start: 1,
      row_stride_bytes: 8,
    };
    scatter_rows(&src, 8, 2, 2, dest, &mut target);
    assert_eq!(target[..8], [0; 8]);
    assert_eq!(target[8..], src);
  }
}
