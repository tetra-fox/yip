use anyhow::{Context, Result, bail};
use bytemuck::{Pod, Zeroable};
use raw_window_handle::{RawDisplayHandle, RawWindowHandle};
use wgpu::util::DeviceExt;

use crate::gpu::Prewarmed;
use crate::picker::Scene;
use yip_capture::{OutputCapture, Rect};

use super::app::mark_window_dirty;
use super::geom::{Modifiers, local_uv_for_selection};
use super::state::{DEFAULT_MAGNIFIER_VIEWPORT, MAGNIFIER_REGION_PAD, PickerMode, PickerState};
use crate::stitch::{StitchResources, upload_screenshots};

/// backend-supplied raw handles for one picker window
///
/// the backend must keep the native surface alive for the picker session
pub(crate) struct BackendSurface {
  pub(crate) display_handle: RawDisplayHandle,
  pub(crate) window_handle: RawWindowHandle,
  pub(crate) initial_size: (u32, u32),
  /// index into `captures` that this surface should display
  pub(crate) placement_index: usize,
}

pub(crate) struct WindowState {
  pub(crate) surface: wgpu::Surface<'static>,
  pub(crate) config: wgpu::SurfaceConfiguration,
  bind_group: wgpu::BindGroup,
  uniform_buffer: wgpu::Buffer,
  pub(super) placement_index: usize,
  last_uniforms: Option<Uniforms>,
  /// the picker state changed since `last_uniforms` was computed
  pub(super) stale: bool,
  tooltip: TooltipTexture,
}

/// the tooltip as drawn on the CPU, uploaded for the shader to blend
///
/// redrawn and uploaded only when its text or scale changes. the texture
/// only grows. the drawn part sits in its top-left corner
struct TooltipTexture {
  texture: wgpu::Texture,
  bind_group: wgpu::BindGroup,
  /// the lines and scale of the drawn tooltip
  drawn: Option<(Vec<String>, f32)>,
  /// the drawn part's size in physical px
  size: (u32, u32),
}

impl TooltipTexture {
  fn new(device: &wgpu::Device, layout: &wgpu::BindGroupLayout, size: (u32, u32)) -> Self {
    let texture = device.create_texture(&wgpu::TextureDescriptor {
      label: Some("tooltip"),
      size: wgpu::Extent3d {
        width: size.0,
        height: size.1,
        depth_or_array_layers: 1,
      },
      mip_level_count: 1,
      sample_count: 1,
      dimension: wgpu::TextureDimension::D2,
      format: wgpu::TextureFormat::Rgba8UnormSrgb,
      usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
      view_formats: &[],
    });
    let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
    let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
      label: Some("tooltip"),
      layout,
      entries: &[wgpu::BindGroupEntry {
        binding: 0,
        resource: wgpu::BindingResource::TextureView(&view),
      }],
    });
    Self {
      texture,
      bind_group,
      drawn: None,
      size: (0, 0),
    }
  }

  /// draws `lines` at `scale` and uploads them, unless they're already up
  ///
  /// returns the tooltip's size in physical px and whether it was redrawn
  fn update(
    &mut self,
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    layout: &wgpu::BindGroupLayout,
    lines: &[String],
    scale: f32,
  ) -> ((u32, u32), bool) {
    if self
      .drawn
      .as_ref()
      .is_some_and(|(l, s)| l.as_slice() == lines && *s == scale)
    {
      return (self.size, false);
    }
    let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
    let tip = crate::ui::tooltip(&refs, scale);
    let have = self.texture.size();
    if tip.width > have.width || tip.height > have.height {
      tracing::trace!(
        width = tip.width,
        height = tip.height,
        "tooltip texture grown"
      );
      *self = Self::new(
        device,
        layout,
        (tip.width.max(have.width), tip.height.max(have.height)),
      );
    }
    queue.write_texture(
      wgpu::TexelCopyTextureInfo {
        texture: &self.texture,
        mip_level: 0,
        origin: wgpu::Origin3d::ZERO,
        aspect: wgpu::TextureAspect::All,
      },
      &tip.rgba,
      wgpu::TexelCopyBufferLayout {
        offset: 0,
        bytes_per_row: Some(tip.width * 4),
        rows_per_image: None,
      },
      wgpu::Extent3d {
        width: tip.width,
        height: tip.height,
        depth_or_array_layers: 1,
      },
    );
    self.drawn = Some((lines.to_vec(), scale));
    self.size = (tip.width, tip.height);
    (self.size, true)
  }
}

/// 1.0 / the surface's physical size, the `pixel_size` uniform
fn surface_pixel_size(config: &wgpu::SurfaceConfiguration) -> [f32; 2] {
  [
    1.0 / config.width.max(1) as f32,
    1.0 / config.height.max(1) as f32,
  ]
}

#[repr(C)]
#[derive(Copy, Clone, PartialEq, Pod, Zeroable)]
struct Uniforms {
  selection_min: [f32; 2],
  selection_max: [f32; 2],
  has_selection: u32,
  // which rect edges are real selection edges, not clipped at this
  // monitor's boundary: bit 0 = left, 1 = right, 2 = top, 3 = bottom
  edges: u32,
  // 1.0 / window physical size, for a true 1-pixel border and for
  // converting tooltip dims between window-pixel and UV in the shader
  pixel_size: [f32; 2],
  // the tooltip texture's drawn part near the cursor, origin + size in UV
  // (0..1). visible=0 skips it
  tooltip_origin: [f32; 2],
  tooltip_size: [f32; 2],
  tooltip_visible: u32,
  // magnifier: nearest-neighbor zoom around the cursor. 1 only on the
  // window under the cursor, else 0 and the shader skips it
  magnifier_visible: u32,
  // source square side in source pixels (9 -> 9x9). scroll-wheel adjusts
  // it. the CPU clamps the range
  magnifier_viewport_pixels: u32,
  // magnifier_origin is a vec2, 8-byte aligned in WGSL
  _pad: u32,
  // box position on screen in window UV (top-left, then size)
  magnifier_origin: [f32; 2],
  magnifier_size: [f32; 2],
  // cursor in screenshot-texture pixel coords. the shader floors it to
  // the center texel and offsets per cell
  magnifier_cursor_px: [f32; 2],
  // 1 = frozen capture base, 0 = live desktop base
  freeze: u32,
  // whole-overlay fade-in 0..1 on Windows, 1.0 elsewhere
  fade: f32,
  // palette colors as linear rgb + straight alpha. vec4s, which the fields
  // above leave 16-byte aligned
  border_color: [f32; 4],
  dim_color: [f32; 4],
}

impl Uniforms {
  fn empty(pixel_size: [f32; 2], freeze: bool) -> Self {
    let border_color = crate::ui::palette::WHITE.to_linear();
    let dim_color = crate::ui::palette::DIM.to_linear();
    Self {
      selection_min: [0.0; 2],
      selection_max: [0.0; 2],
      has_selection: 0,
      edges: 0,
      pixel_size,
      tooltip_origin: [0.0; 2],
      tooltip_size: [0.0; 2],
      tooltip_visible: 0,
      magnifier_visible: 0,
      magnifier_viewport_pixels: 0,
      _pad: 0,
      magnifier_origin: [0.0; 2],
      magnifier_size: [0.0; 2],
      magnifier_cursor_px: [0.0; 2],
      freeze: freeze as u32,
      // default fully faded-in. the windows backend ramps it during the
      // opening animation, every other path leaves it at 1.0
      fade: 1.0,
      border_color,
      dim_color,
    }
  }
}

/// recomputes the stale windows' uniforms and marks the changed ones dirty
///
/// the backends call it right before rendering. `ready` says whether a window
/// can take a frame now. one that can't stays stale for a later call
pub(crate) fn refresh_uniforms(state: &mut PickerState, ready: impl Fn(usize) -> bool) {
  if !state
    .windows
    .iter()
    .enumerate()
    .any(|(i, w)| w.stale && ready(i))
  {
    return;
  }
  let sel_rect = state.animated_rect();
  let cursor_vd = state.cursor_vd;
  let magnifier_viewport = state.magnifier_viewport_pixels;
  let fade = state.fade_value();
  for (i, win) in state.windows.iter_mut().enumerate() {
    if !win.stale || !ready(i) {
      continue;
    }
    win.stale = false;
    let pixel_size = surface_pixel_size(&win.config);
    let placement = &state.placements[win.placement_index];
    let sel = sel_rect.and_then(|r| local_uv_for_selection(r, placement));

    let mut uniforms = Uniforms::empty(pixel_size, state.scene.frozen());
    let mut tooltip_redrawn = false;
    uniforms.fade = fade;
    if let Some(sel) = sel {
      uniforms.selection_min = sel.min_uv.into();
      uniforms.selection_max = sel.max_uv.into();
      uniforms.has_selection = 1;
      uniforms.edges = sel.edges_mask;
    }
    if let Some(cv) = cursor_vd
      && state.hud_visible
    {
      // live magnifier: the tooltip and box must clear the capture
      // region around the cursor, or they'd be captured into their
      // own zoom. frozen picker keeps the tight default
      let chrome_clear = if state.live_mag {
        (state.magnifier_viewport_pixels / 2 + MAGNIFIER_REGION_PAD + 4) as f32
      } else {
        0.0
      };
      if let Some(lines) = tooltip_lines(
        cv,
        sel_rect,
        placement,
        &state.placements,
        state.tooltip_space,
      ) {
        let scale = placement.physical_per_logical().0 as f32;
        let (size, redrawn) = win.tooltip.update(
          &state.device,
          &state.queue,
          &state.tooltip_layout,
          &lines,
          scale,
        );
        tooltip_redrawn = redrawn;
        place_tooltip(&mut uniforms, size, cv, placement, pixel_size, chrome_clear);
      }
      if state.scene.frozen() || state.live_mag {
        fill_magnifier(
          &mut uniforms,
          cv,
          placement,
          pixel_size,
          magnifier_viewport,
          chrome_clear,
        );
      }
    }
    let uniforms_changed = win.last_uniforms != Some(uniforms);
    if uniforms_changed {
      win.last_uniforms = Some(uniforms);
      state
        .queue
        .write_buffer(&win.uniform_buffer, 0, bytemuck::cast_slice(&[uniforms]));
    }
    // a tooltip clamped at the monitor edge keeps its place while its text
    // changes, so new text can come with equal uniforms
    if uniforms_changed || tooltip_redrawn {
      mark_window_dirty(&mut state.dirty, i);
    }
  }
}

/// returns the tooltip's text lines, `None` when the cursor is elsewhere
///
/// the tooltip shows on the monitor whose logical rect contains the cursor
fn tooltip_lines(
  cursor_vd: (f64, f64),
  sel: Option<Rect>,
  placement: &OutputCapture,
  all_placements: &[OutputCapture],
  tooltip_space: yip_capture::CoordinateSpace,
) -> Option<Vec<String>> {
  if !placement.logical_rect().contains(cursor_vd) {
    return None;
  }

  // the readout is in `tooltip_space`. internal math stays logical, and
  // physical multiplies by scale. line 1 is the cursor. line 2, shown whenever
  // a rect is, is the selection size, at the stitch's scale so it matches
  // what gpu_stitch writes. a rect over no monitor stitches nothing, so it
  // reads in -R units
  let global_scale = OutputCapture::global_scale(all_placements);
  let coord_scale = match tooltip_space {
    yip_capture::CoordinateSpace::Logical => 1.0,
    yip_capture::CoordinateSpace::Physical => global_scale,
  };
  let mut lines = vec![format!(
    "{}, {}",
    (cursor_vd.0 * coord_scale).round() as i64,
    (cursor_vd.1 * coord_scale).round() as i64,
  )];
  lines.extend(sel.map(|sel| {
    let size_scale = match tooltip_space {
      yip_capture::CoordinateSpace::Logical => 1.0,
      yip_capture::CoordinateSpace::Physical => all_placements
        .iter()
        .filter(|p| lies_on(&sel, &p.logical_rect()))
        .map(|p| p.physical_per_logical().0)
        .reduce(f64::max)
        .unwrap_or(global_scale),
    };
    let w = (sel.width() * size_scale).round() as i64;
    let h = (sel.height() * size_scale).round() as i64;
    format!("{w} x {h}")
  }));
  Some(lines)
}

/// returns whether `sel` covers part of `mon`, a flat selection included
///
/// an axis with extent must overlap the monitor's. a zero-extent axis must lie
/// on it, half-open like [`Rect::contains`]. for a rect with area this equals
/// [`Rect::intersects`]
fn lies_on(sel: &Rect, mon: &Rect) -> bool {
  let axis = |lo: f64, hi: f64, mon_lo: f64, mon_hi: f64| {
    if hi > lo {
      lo < mon_hi && hi > mon_lo
    } else {
      mon_lo <= lo && lo < mon_hi
    }
  };
  axis(sel.min_x, sel.max_x, mon.min_x, mon.max_x)
    && axis(sel.min_y, sel.max_y, mon.min_y, mon.max_y)
}

/// places a tooltip of `size` physical px beside the cursor
///
/// the cursor is over `placement`
fn place_tooltip(
  uniforms: &mut Uniforms,
  size: (u32, u32),
  cursor_vd: (f64, f64),
  placement: &OutputCapture,
  pixel_size: [f32; 2],
  chrome_clear_px: f32,
) {
  let mon = placement.logical_rect();
  let rel_x = cursor_vd.0 - mon.min_x;
  let rel_y = cursor_vd.1 - mon.min_y;
  let (tw_px, th_px) = (size.0 as f32, size.1 as f32);

  let win_w_px = 1.0 / pixel_size[0];
  let win_h_px = 1.0 / pixel_size[1];
  let cursor_px_x = (rel_x / mon.width()) as f32 * win_w_px;
  let cursor_px_y = (rel_y / mon.height()) as f32 * win_h_px;

  let display_scale = placement.physical_per_logical().0 as f32;
  let offset = (8.0 * display_scale).max(chrome_clear_px);
  // a whole-pixel origin puts each tooltip texel on one screen pixel
  let origin_x = (cursor_px_x + offset)
    .clamp(0.0, (win_w_px - tw_px).max(0.0))
    .round();
  let origin_y = (cursor_px_y + offset)
    .clamp(0.0, (win_h_px - th_px).max(0.0))
    .round();

  uniforms.tooltip_origin = [origin_x / win_w_px, origin_y / win_h_px];
  uniforms.tooltip_size = [tw_px / win_w_px, th_px / win_h_px];
  uniforms.tooltip_visible = 1;
}

/// fills the magnifier fields on `uniforms`
///
/// only when the cursor is over this monitor. the on-screen footprint stays
/// roughly constant across viewport sizes, so cell size shrinks/grows with
/// the source rect
fn fill_magnifier(
  uniforms: &mut Uniforms,
  cursor_vd: (f64, f64),
  placement: &OutputCapture,
  pixel_size: [f32; 2],
  viewport_pixels: u32,
  chrome_clear_px: f32,
) {
  let mon = placement.logical_rect();
  if !mon.contains(cursor_vd) {
    return;
  }
  let rel_x = cursor_vd.0 - mon.min_x;
  let rel_y = cursor_vd.1 - mon.min_y;

  // cursor in screenshot-texture (physical) pixel coords
  let (px_per_lx, py_per_ly) = placement.physical_per_logical();
  let cursor_phys_x = (rel_x * px_per_lx) as f32;
  let cursor_phys_y = (rel_y * py_per_ly) as f32;

  // box size: target ~180 logical pixels per side, snapped so each
  // source pixel maps to an integer number of screen pixels
  let display_scale = px_per_lx as f32;
  const TARGET_LOGICAL: f32 = 180.0;
  let cell_size = ((TARGET_LOGICAL * display_scale) / viewport_pixels as f32)
    .round()
    .max(1.0);
  let mag_size_px = cell_size * viewport_pixels as f32;

  let win_w_px = 1.0 / pixel_size[0];
  let win_h_px = 1.0 / pixel_size[1];
  let cursor_px_x = (rel_x / mon.width()) as f32 * win_w_px;
  let cursor_px_y = (rel_y / mon.height()) as f32 * win_h_px;

  let offset = (8.0 * display_scale).max(chrome_clear_px);
  // prefer upper-right of the cursor. flip below when there's no room
  // above. a partially-overlapping magnifier near the edge beats one
  // shoved off-screen
  let mut origin_y = cursor_px_y - offset - mag_size_px;
  if origin_y < 0.0 {
    origin_y = cursor_px_y + offset;
  }
  let origin_x = (cursor_px_x + offset)
    .clamp(0.0, (win_w_px - mag_size_px).max(0.0))
    .round();
  let origin_y = origin_y
    .clamp(0.0, (win_h_px - mag_size_px).max(0.0))
    .round();

  uniforms.magnifier_visible = 1;
  uniforms.magnifier_viewport_pixels = viewport_pixels;
  uniforms.magnifier_origin = [origin_x / win_w_px, origin_y / win_h_px];
  uniforms.magnifier_size = [mag_size_px / win_w_px, mag_size_px / win_h_px];
  uniforms.magnifier_cursor_px = [cursor_phys_x, cursor_phys_y];
}

pub(crate) const PICKER_SHADER: &str = include_str!("../shaders/picker.wgsl");

/// surface format the picker pipeline is pre-built against
///
/// every wlroots/Hyprland/Sway/KWin compositor advertises it, and it's
/// almost always what the "first sRGB format" heuristic lands on. surfaces
/// without it fall back to a per-session pipeline rebuild
pub(super) const PREWARMED_SURFACE_FORMAT: wgpu::TextureFormat =
  wgpu::TextureFormat::Bgra8UnormSrgb;

/// picker GPU resources built once in [`crate::gpu::prewarm`]
///
/// reused across invocations: shader + render pipeline against the
/// prewarmed surface format. `Clone` is shallow (wgpu Arc handles)
#[derive(Clone)]
pub(crate) struct PickerResources {
  pub(crate) shader: wgpu::ShaderModule,
  /// the stitch bind group, then the tooltip texture's
  pub(crate) pipeline_layout: wgpu::PipelineLayout,
  /// group 1, the tooltip texture
  pub(crate) tooltip_layout: wgpu::BindGroupLayout,
  /// pipeline pre-built for `PREWARMED_SURFACE_FORMAT`
  ///
  /// exotic formats fall back to a fresh pipeline built from `shader`
  pub(crate) pipeline: wgpu::RenderPipeline,
}

/// builds the picker shader, layouts and prewarmed pipeline
///
/// `stitch_layout` is group 0, shared with the stitch pipeline
pub(crate) fn build_picker_resources(
  device: &wgpu::Device,
  stitch_layout: &wgpu::BindGroupLayout,
  cache: Option<&wgpu::PipelineCache>,
) -> PickerResources {
  let tooltip_layout = tooltip_bind_group_layout(device);
  let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
    label: Some("picker"),
    bind_group_layouts: &[Some(stitch_layout), Some(&tooltip_layout)],
    immediate_size: 0,
  });
  let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
    label: Some("picker"),
    source: wgpu::ShaderSource::Wgsl(PICKER_SHADER.into()),
  });
  let pipeline = build_picker_pipeline(
    device,
    &pipeline_layout,
    &shader,
    PREWARMED_SURFACE_FORMAT,
    cache,
  );
  PickerResources {
    shader,
    pipeline_layout,
    tooltip_layout,
    pipeline,
  }
}

/// creates the bind group layout of the tooltip texture
fn tooltip_bind_group_layout(device: &wgpu::Device) -> wgpu::BindGroupLayout {
  device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
    label: Some("tooltip"),
    entries: &[wgpu::BindGroupLayoutEntry {
      binding: 0,
      visibility: wgpu::ShaderStages::FRAGMENT,
      ty: wgpu::BindingType::Texture {
        sample_type: wgpu::TextureSampleType::Float { filterable: false },
        view_dimension: wgpu::TextureViewDimension::D2,
        multisampled: false,
      },
      count: None,
    }],
  })
}

fn build_picker_pipeline(
  device: &wgpu::Device,
  pipeline_layout: &wgpu::PipelineLayout,
  shader: &wgpu::ShaderModule,
  format: wgpu::TextureFormat,
  cache: Option<&wgpu::PipelineCache>,
) -> wgpu::RenderPipeline {
  device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
    label: Some("picker"),
    layout: Some(pipeline_layout),
    vertex: wgpu::VertexState {
      module: shader,
      entry_point: Some("vs_main"),
      compilation_options: wgpu::PipelineCompilationOptions::default(),
      buffers: &[],
    },
    fragment: Some(wgpu::FragmentState {
      module: shader,
      entry_point: Some("fs_main"),
      compilation_options: wgpu::PipelineCompilationOptions::default(),
      targets: &[Some(wgpu::ColorTargetState {
        format,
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
  })
}

#[tracing::instrument(
  level = "debug",
  name = "picker_setup",
  skip_all,
  fields(surfaces = surfaces.len())
)]
#[expect(
  clippy::too_many_arguments,
  reason = "each is a separate input from the backend, and a struct would only rename them"
)]
pub(crate) fn create_picker_state(
  captures: Vec<OutputCapture>,
  warmed: &Prewarmed,
  surfaces: Vec<BackendSurface>,
  toplevels: Vec<crate::picker::toplevels::WindowRect>,
  tooltip_space: yip_capture::CoordinateSpace,
  initial_mode: PickerMode,
  scene: Scene,
  magnifier: bool,
) -> Result<PickerState> {
  let freeze = scene.frozen();
  // a frozen picker's magnifier samples its captures, so a live source only
  // matters over the live desktop
  let live_mag = !freeze && magnifier;
  // wgpu handles are Arc-backed. cloning yields handles to the same
  // instance/adapter/device/queue, so the daemon keeps its long-lived
  // `Prewarmed` across picker invocations
  let instance = warmed.instance.clone();
  let adapter = warmed.adapter.clone();
  let device = warmed.device.clone();
  let queue = warmed.queue.clone();

  let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
    mag_filter: wgpu::FilterMode::Linear,
    min_filter: wgpu::FilterMode::Linear,
    ..Default::default()
  });
  let StitchResources {
    bind_group_layout,
    stitch_pipeline,
    stitch_sampler,
    ..
  } = warmed.stitch_resources.clone();
  // prewarm pre-builds the picker pipeline when the plan is a picker (and
  // always for the daemon). build it here if it didn't, so this stays
  // correct if a picker ever runs off a prewarm that skipped it
  let PickerResources {
    shader: picker_shader,
    pipeline_layout,
    tooltip_layout,
    pipeline: prewarmed_pipeline,
  } = warmed.picker_resources.clone().unwrap_or_else(|| {
    tracing::debug!("picker pipeline not prewarmed, building it");
    build_picker_resources(&device, &bind_group_layout, warmed.pipeline_cache.as_ref())
  });

  tracing::debug!(count = captures.len(), "captures to place");
  if tracing::enabled!(tracing::Level::TRACE) {
    for (i, c) in captures.iter().enumerate() {
      tracing::trace!(
          cap = i,
          name = ?c.name,
          physical = format!("{}x{}", c.physical_size.0, c.physical_size.1),
          logical_origin = ?c.logical_origin,
          logical = format!("{}x{}", c.logical_size.0, c.logical_size.1),
          "placement",
      );
    }
  }

  // build a wgpu Texture per output (shm upload or dmabuf import),
  // shared with the non-picker stitch paths via `upload_screenshots`
  let (placements, screenshot_views, live_textures) = upload_screenshots(
    &device,
    &queue,
    captures,
    &warmed.stitch_resources,
    live_mag,
  )?;

  let mut windows: Vec<WindowState> = Vec::with_capacity(surfaces.len());
  let mut pipeline: Option<wgpu::RenderPipeline> = None;
  let mut surface_format: Option<wgpu::TextureFormat> = None;

  for backend_surface in surfaces {
    let BackendSurface {
      display_handle,
      window_handle,
      initial_size,
      placement_index,
    } = backend_surface;
    // SAFETY: the backend guarantees the underlying native surface
    // (wl_surface on Linux, HWND on Windows) outlives this wgpu::Surface
    // for the picker session lifetime
    let surface = unsafe {
      instance.create_surface_unsafe(wgpu::SurfaceTargetUnsafe::RawHandle {
        raw_display_handle: Some(display_handle),
        raw_window_handle: window_handle,
      })?
    };
    let surface_caps = surface.get_capabilities(&adapter);
    // prefer `PREWARMED_SURFACE_FORMAT` to hit the pre-built pipeline,
    // else any sRGB format, else the first offered. an empty format
    // list means the surface is unusable (a wayland protocol error
    // killed the connection during setup), so error rather than index
    // into nothing. every surface shares the first one's pipeline, so a
    // later surface must offer the same format
    let format = if let Some(f) = surface_format {
      if !surface_caps.formats.contains(&f) {
        bail!(
          "picker surface {placement_index} doesn't offer {f:?}, the format the other surfaces use"
        );
      }
      f
    } else {
      let f = surface_caps
        .formats
        .iter()
        .copied()
        .find(|f| *f == PREWARMED_SURFACE_FORMAT)
        .or_else(|| {
          surface_caps
            .formats
            .iter()
            .copied()
            .find(wgpu::TextureFormat::is_srgb)
        })
        .or_else(|| surface_caps.formats.first().copied())
        .context("surface reports no supported formats")?;
      surface_format = Some(f);
      f
    };

    // prefer Mailbox: vsynced (no tearing) but doesn't stall on vblank,
    // newest submitted frame wins, saving ~1 frame of cursor->rect
    // latency per drag move. falls back to AutoVsync without
    // wp_presentation
    let present_mode = if surface_caps
      .present_modes
      .contains(&wgpu::PresentMode::Mailbox)
    {
      wgpu::PresentMode::Mailbox
    } else {
      wgpu::PresentMode::AutoVsync
    };
    let config = wgpu::SurfaceConfiguration {
      usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
      format,
      // Auto picks sRGB for these formats. the picker has no use for HDR or
      // wide gamut
      color_space: wgpu::SurfaceColorSpace::Auto,
      width: initial_size.0.max(1),
      height: initial_size.1.max(1),
      present_mode,
      // the live picker's dim is a translucent overlay, which needs a
      // non-opaque compositing mode from the compositor. the frozen
      // windows overlay stays opaque and fades via a shader cross-fade
      // instead (wgpu's transparent dx12 path sets ALLOW_TEARING, which
      // CreateSwapChainForComposition rejects)
      alpha_mode: if freeze {
        surface_caps
          .alpha_modes
          .first()
          .copied()
          .context("surface reports no alpha modes")?
      } else {
        surface_caps
          .alpha_modes
          .iter()
          .copied()
          .find(|m| {
            matches!(
              m,
              wgpu::CompositeAlphaMode::PreMultiplied | wgpu::CompositeAlphaMode::PostMultiplied
            )
          })
          .context(
            "recording picker needs surface transparency; this compositor offers only opaque",
          )?
      },
      view_formats: vec![],
      // the picker draws one fullscreen quad, so an extra in-flight
      // frame is pure input lag
      desired_maximum_frame_latency: 1,
    };
    tracing::debug!(
      placement_index,
      ?format,
      ?present_mode,
      alpha_mode = ?config.alpha_mode,
      width = config.width,
      height = config.height,
      "picker surface configured",
    );
    surface.configure(&device, &config);
    let pixel_size = surface_pixel_size(&config);

    let texture_view = &screenshot_views[placement_index];

    let uniforms = Uniforms::empty(pixel_size, freeze);
    let uniform_buffer = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
      label: Some("uniforms"),
      contents: bytemuck::cast_slice(&[uniforms]),
      usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
    });

    let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
      label: None,
      layout: &bind_group_layout,
      entries: &[
        wgpu::BindGroupEntry {
          binding: 0,
          resource: wgpu::BindingResource::TextureView(texture_view),
        },
        wgpu::BindGroupEntry {
          binding: 1,
          resource: wgpu::BindingResource::Sampler(&sampler),
        },
        wgpu::BindGroupEntry {
          binding: 2,
          resource: uniform_buffer.as_entire_binding(),
        },
      ],
    });

    if pipeline.is_none() {
      // matching format reuses prewarm's pipeline. exotic format
      // rebuilds against this surface's format from the shared shader
      pipeline = Some(if format == PREWARMED_SURFACE_FORMAT {
        prewarmed_pipeline.clone()
      } else {
        tracing::debug!(?format, "picker pipeline rebuilt for the surface format");
        build_picker_pipeline(
          &device,
          &pipeline_layout,
          &picker_shader,
          format,
          warmed.pipeline_cache.as_ref(),
        )
      });
    }

    windows.push(WindowState {
      surface,
      config,
      bind_group,
      uniform_buffer,
      placement_index,
      last_uniforms: Some(uniforms),
      stale: false,
      // grows on the first tooltip drawn on this window
      tooltip: TooltipTexture::new(&device, &tooltip_layout, (1, 1)),
    });
  }

  let pipeline = pipeline.context("no windows were created")?;

  let staging_pool = warmed.staging_pool.clone();
  Ok(PickerState {
    device,
    queue,
    pipeline,
    windows,
    placements,
    tooltip_space,
    tooltip_layout,
    screenshot_views,
    live_textures,
    live_mag,
    stitch_pipeline,
    stitch_sampler,
    bind_group_layout,
    staging_pool,
    drag_start: None,
    cursor_vd: None,
    modifiers: Modifiers::default(),
    toplevels,
    mode: initial_mode,
    scene,
    hud_visible: true,
    drag_clamp: None,
    window_mode_hint_shown: false,
    pending_nudge: None,
    magnifier_viewport_pixels: DEFAULT_MAGNIFIER_VIEWPORT,
    last_window_rect: None,
    tween: None,
    fade_start: None,
    dirty: Vec::new(),
  })
}

/// returns the window's next swapchain texture
///
/// `None` when it can't take a frame yet
fn acquire_texture(
  win: &WindowState,
  device: &wgpu::Device,
) -> Result<Option<wgpu::SurfaceTexture>> {
  let mut reconfigured = false;
  loop {
    match win.surface.get_current_texture() {
      wgpu::CurrentSurfaceTexture::Success(t) | wgpu::CurrentSurfaceTexture::Suboptimal(t) => {
        return Ok(Some(t));
      }
      // hidden, or the compositor still holds every buffer. the next
      // pump after an event tries again
      wgpu::CurrentSurfaceTexture::Timeout | wgpu::CurrentSurfaceTexture::Occluded => {
        tracing::trace!("picker surface not ready for a frame");
        return Ok(None);
      }
      // the swapchain no longer matches the surface. configure it again
      // from the current config, once per frame so a surface that stays
      // outdated can't spin here
      wgpu::CurrentSurfaceTexture::Outdated if !reconfigured => {
        tracing::trace!("picker surface outdated, reconfiguring");
        win.surface.configure(device, &win.config);
        reconfigured = true;
      }
      wgpu::CurrentSurfaceTexture::Outdated => return Ok(None),
      wgpu::CurrentSurfaceTexture::Lost | wgpu::CurrentSurfaceTexture::Validation => {
        bail!("picker surface lost");
      }
    }
  }
}

/// applies the window's current `config` to its wgpu surface
///
/// the backend mutates `windows[idx].config` first
pub(crate) fn reconfigure_surface(state: &mut PickerState, idx: usize) {
  let win = &state.windows[idx];
  tracing::debug!(
    window = idx,
    width = win.config.width,
    height = win.config.height,
    "picker surface reconfigured",
  );
  win.surface.configure(&state.device, &win.config);
}

/// draws and presents one window, returning whether it presented
///
/// a frame the surface can't take right now goes back on the dirty queue:
/// its uniforms and tooltip are already written and the dedupe in
/// `refresh_uniforms` won't queue it again
pub(super) fn render_window(state: &mut PickerState, idx: usize) -> Result<bool> {
  let Some(surface_texture) = acquire_texture(&state.windows[idx], &state.device)? else {
    mark_window_dirty(&mut state.dirty, idx);
    return Ok(false);
  };
  let win = &state.windows[idx];
  let view = surface_texture
    .texture
    .create_view(&wgpu::TextureViewDescriptor::default());
  let mut encoder = state
    .device
    .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());

  {
    let mut rpass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
      label: None,
      color_attachments: &[Some(wgpu::RenderPassColorAttachment {
        view: &view,
        resolve_target: None,
        depth_slice: None,
        ops: wgpu::Operations {
          load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
          store: wgpu::StoreOp::Store,
        },
      })],
      depth_stencil_attachment: None,
      timestamp_writes: None,
      occlusion_query_set: None,
      multiview_mask: None,
    });
    rpass.set_pipeline(&state.pipeline);
    rpass.set_bind_group(0, &win.bind_group, &[]);
    rpass.set_bind_group(1, &win.tooltip.bind_group, &[]);
    rpass.draw(0..4, 0..1);
  }

  state.queue.submit(std::iter::once(encoder.finish()));
  state.queue.present(surface_texture);
  tracing::trace!(window = idx, "picker frame presented");
  Ok(true)
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::picker::app::{PickerOutcome, handle_picker_input};
  use crate::picker::input::{PickerButton, PickerInput, PickerKey};

  #[test]
  fn uniforms_match_the_shader_struct() {
    let (wgsl, span) = crate::shader_layout::uniforms(PICKER_SHADER);
    macro_rules! offsets {
      ($($field:ident),* $(,)?) => {
        [$((stringify!($field), std::mem::offset_of!(Uniforms, $field))),*]
      };
    }
    let rust = offsets!(
      selection_min,
      selection_max,
      has_selection,
      edges,
      pixel_size,
      tooltip_origin,
      tooltip_size,
      tooltip_visible,
      magnifier_visible,
      magnifier_viewport_pixels,
      _pad,
      magnifier_origin,
      magnifier_size,
      magnifier_cursor_px,
      freeze,
      fade,
      border_color,
      dim_color,
    );
    let wgsl: Vec<_> = wgsl.iter().map(|(n, o)| (n.as_str(), *o)).collect();
    assert_eq!(wgsl, rust);
    assert_eq!(span, size_of::<Uniforms>());
  }

  #[test]
  fn flat_drag_reads_its_size_at_the_monitor_scale() {
    let placements = [OutputCapture::for_test(0, 0, 1920, 1080, 2.0)];
    let size_line = |sel: Rect| {
      tooltip_lines(
        (300.0, 100.0),
        Some(sel),
        &placements[0],
        &placements,
        yip_capture::CoordinateSpace::Physical,
      )
      .expect("cursor is on the monitor")
      .pop()
      .expect("a selection adds its size line")
    };
    let flat = Rect::from_corners((100.0, 100.0), (300.0, 100.0));
    let tall = Rect::from_corners((100.0, 100.0), (300.0, 101.0));
    assert_eq!(size_line(flat), "400 x 0");
    assert_eq!(size_line(tall), "400 x 2");
  }

  #[test]
  fn flat_drag_across_a_seam_reads_at_the_max_scale() {
    let placements = [
      OutputCapture::for_test(0, 0, 1920, 1080, 1.0),
      OutputCapture::for_test(1920, 0, 1920, 1080, 2.0),
    ];
    // the cursor is on the 1x monitor, the anchor on the 2x one
    let size_line = |sel: Rect| {
      tooltip_lines(
        (100.0, 100.0),
        Some(sel),
        &placements[0],
        &placements,
        yip_capture::CoordinateSpace::Physical,
      )
      .expect("cursor is on the monitor")
      .pop()
      .expect("a selection adds its size line")
    };
    let flat = Rect::from_corners((100.0, 100.0), (2500.0, 100.0));
    let tall = Rect::from_corners((100.0, 100.0), (2500.0, 101.0));
    assert_eq!(size_line(flat), "4800 x 0");
    assert_eq!(size_line(tall), "4800 x 2");
  }

  /// builds a live picker without a magnifier source on the wgpu noop backend
  fn noop_live_picker(captures: Vec<OutputCapture>) -> PickerState {
    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
      backends: wgpu::Backends::NOOP,
      backend_options: wgpu::BackendOptions {
        noop: wgpu::NoopBackendOptions::enabled(),
        ..Default::default()
      },
      ..wgpu::InstanceDescriptor::new_without_display_handle()
    });
    let adapter =
      pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions::default()))
        .expect("noop backend is enabled");
    let (device, queue) =
      pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor::default()))
        .expect("noop adapter has a device");
    let stitch = crate::stitch::build_stitch_resources(&device, None);
    let resources = build_picker_resources(&device, &stitch.bind_group_layout, None);
    let (placements, screenshot_views, live_textures) =
      upload_screenshots(&device, &queue, captures, &stitch, false).expect("shm upload");
    let sampler = device.create_sampler(&wgpu::SamplerDescriptor::default());
    let windows = screenshot_views
      .iter()
      .zip(&placements)
      .enumerate()
      .map(|(placement_index, (view, p))| {
        // SAFETY: the noop backend never reads the handles, and wgpu-core
        // only checks that a display handle is present
        let surface = unsafe {
          instance.create_surface_unsafe(wgpu::SurfaceTargetUnsafe::RawHandle {
            raw_display_handle: Some(RawDisplayHandle::Web(
              raw_window_handle::WebDisplayHandle::new(),
            )),
            raw_window_handle: RawWindowHandle::Web(raw_window_handle::WebWindowHandle::new(1)),
          })
        }
        .expect("noop surface");
        // noop surfaces offer no formats, so the config is never applied
        let config = wgpu::SurfaceConfiguration {
          usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
          format: PREWARMED_SURFACE_FORMAT,
          color_space: wgpu::SurfaceColorSpace::Auto,
          width: p.physical_size.0,
          height: p.physical_size.1,
          present_mode: wgpu::PresentMode::AutoVsync,
          alpha_mode: wgpu::CompositeAlphaMode::PreMultiplied,
          view_formats: vec![],
          desired_maximum_frame_latency: 1,
        };
        let uniforms = Uniforms::empty(surface_pixel_size(&config), false);
        let uniform_buffer = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
          label: None,
          contents: bytemuck::cast_slice(&[uniforms]),
          usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        });
        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
          label: None,
          layout: &stitch.bind_group_layout,
          entries: &[
            wgpu::BindGroupEntry {
              binding: 0,
              resource: wgpu::BindingResource::TextureView(view),
            },
            wgpu::BindGroupEntry {
              binding: 1,
              resource: wgpu::BindingResource::Sampler(&sampler),
            },
            wgpu::BindGroupEntry {
              binding: 2,
              resource: uniform_buffer.as_entire_binding(),
            },
          ],
        });
        WindowState {
          surface,
          config,
          bind_group,
          uniform_buffer,
          placement_index,
          last_uniforms: Some(uniforms),
          stale: false,
          tooltip: TooltipTexture::new(&device, &resources.tooltip_layout, (1, 1)),
        }
      })
      .collect();
    PickerState {
      staging_pool: std::sync::Arc::new(crate::gpu::StagingBufferPool::new(device.clone())),
      device,
      queue,
      pipeline: resources.pipeline,
      windows,
      placements,
      tooltip_space: yip_capture::CoordinateSpace::Logical,
      tooltip_layout: resources.tooltip_layout,
      screenshot_views,
      live_textures,
      live_mag: false,
      stitch_pipeline: stitch.stitch_pipeline,
      stitch_sampler: stitch.stitch_sampler,
      bind_group_layout: stitch.bind_group_layout,
      drag_start: None,
      cursor_vd: None,
      modifiers: Modifiers::default(),
      toplevels: Vec::new(),
      mode: PickerMode::Drag,
      scene: Scene::Recording,
      hud_visible: true,
      drag_clamp: None,
      window_mode_hint_shown: false,
      pending_nudge: None,
      magnifier_viewport_pixels: DEFAULT_MAGNIFIER_VIEWPORT,
      last_window_rect: None,
      tween: None,
      fade_start: None,
      dirty: Vec::new(),
    }
  }

  #[test]
  fn tooltip_text_change_at_the_edge_redraws_with_equal_uniforms() {
    let mut state = noop_live_picker(vec![OutputCapture::for_test(0, 0, 1920, 1080, 1.0)]);
    let move_to = |state: &mut PickerState, position: (f64, f64)| {
      handle_picker_input(state, PickerInput::PointerMoved { position });
      refresh_uniforms(state, |_| true);
    };
    // the tooltip clamps against the right edge here, so a one-pixel move
    // changes only its text
    move_to(&mut state, (1900.0, 500.0));
    let before = state.windows[0].last_uniforms;
    state.dirty.clear();
    move_to(&mut state, (1901.0, 500.0));
    assert!(state.windows[0].last_uniforms == before);
    assert_eq!(state.dirty, [0]);
  }

  fn one_monitor() -> PickerState {
    noop_live_picker(vec![OutputCapture::for_test(0, 0, 1920, 1080, 1.0)])
  }

  fn key(state: &mut PickerState, key: PickerKey, repeat: bool) -> PickerOutcome {
    handle_picker_input(state, PickerInput::KeyPressed { key, repeat })
  }

  fn press_at(state: &mut PickerState, position: (f64, f64)) {
    handle_picker_input(state, PickerInput::PointerMoved { position });
    handle_picker_input(
      state,
      PickerInput::PointerButton {
        button: PickerButton::Left,
        pressed: true,
      },
    );
  }

  #[test]
  fn space_toggles_window_mode_and_drops_the_drag() {
    let mut state = one_monitor();
    press_at(&mut state, (100.0, 100.0));
    assert!(state.drag_start.is_some());
    key(&mut state, PickerKey::Space, false);
    assert_eq!(state.mode, PickerMode::Window);
    assert!(state.drag_start.is_none());
    key(&mut state, PickerKey::Space, false);
    assert_eq!(state.mode, PickerMode::Drag);
  }

  #[test]
  fn escape_backs_out_one_step_at_a_time() {
    let mut state = one_monitor();
    key(&mut state, PickerKey::Space, false);
    assert!(matches!(
      key(&mut state, PickerKey::Escape, false),
      PickerOutcome::Continue
    ));
    assert_eq!(
      state.mode,
      PickerMode::Drag,
      "window mode backs out to drag"
    );
    press_at(&mut state, (100.0, 100.0));
    assert!(matches!(
      key(&mut state, PickerKey::Escape, false),
      PickerOutcome::Continue
    ));
    assert!(state.drag_start.is_none(), "a drag in progress is dropped");
    assert!(matches!(
      key(&mut state, PickerKey::Escape, false),
      PickerOutcome::Cancelled
    ));
  }

  #[test]
  fn a_held_key_acts_once_unless_it_nudges() {
    let mut state = one_monitor();
    press_at(&mut state, (100.0, 100.0));
    // a held Esc drops the drag on its press. its repeats must not cancel
    key(&mut state, PickerKey::Escape, false);
    assert!(matches!(
      key(&mut state, PickerKey::Escape, true),
      PickerOutcome::Continue
    ));
    key(&mut state, PickerKey::Tab, false);
    key(&mut state, PickerKey::Tab, true);
    assert!(!state.hud_visible, "a held Tab toggles the hud once");
    key(&mut state, PickerKey::Space, false);
    key(&mut state, PickerKey::Space, true);
    assert_eq!(state.mode, PickerMode::Window, "a held Space toggles once");

    let before = state.cursor_vd.expect("the pointer moved");
    key(&mut state, PickerKey::ArrowRight, false);
    key(&mut state, PickerKey::ArrowRight, true);
    let after = state.cursor_vd.expect("the pointer moved");
    assert_eq!(after.0 - before.0, 2.0, "a held arrow keeps nudging");
    assert!(state.pending_nudge.is_some(), "the backend is told to warp");
  }
}
