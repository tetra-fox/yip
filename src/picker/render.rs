use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use bytemuck::{Pod, Zeroable};
use raw_window_handle::{RawDisplayHandle, RawWindowHandle};
use wgpu::util::DeviceExt;

use crate::capture::OutputCapture;
use crate::gpu::Prewarmed;

use super::geom::{Modifiers, selection_corners};
use super::stitch::{StitchResources, upload_screenshots};

/// pair of corners describing a selection rect in VD coords
pub(super) type Corners = ((f64, f64), (f64, f64));

/// how long the window-mode rect takes to slide from its previous
/// position to the newly-hovered window. 150ms with ease-out-cubic
/// (snappy start, gentle finish) reads as "responsive but smooth"
const TWEEN_DURATION: Duration = Duration::from_millis(150);

/// running tween between two rects. lives only in window-mode while
/// the rect is mid-flight to a new target; cleared as soon as it
/// settles
pub(super) struct Tween {
    pub(super) start: Corners,
    pub(super) end: Corners,
    pub(super) started: Instant,
}

impl Tween {
    pub(super) fn at(&self, now: Instant) -> Corners {
        let elapsed = now.duration_since(self.started);
        if elapsed >= TWEEN_DURATION {
            return self.end;
        }
        let t = elapsed.as_secs_f64() / TWEEN_DURATION.as_secs_f64();
        // ease-out-cubic
        let e = 1.0 - (1.0 - t).powi(3);
        let lerp = |a: f64, b: f64| a + (b - a) * e;
        (
            (
                lerp(self.start.0.0, self.end.0.0),
                lerp(self.start.0.1, self.end.0.1),
            ),
            (
                lerp(self.start.1.0, self.end.1.0),
                lerp(self.start.1.1, self.end.1.1),
            ),
        )
    }

    pub(super) fn done(&self, now: Instant) -> bool {
        now.duration_since(self.started) >= TWEEN_DURATION
    }
}

/// backend-supplied raw handles for one picker window. the backend MUST
/// keep the native surface (wl_surface / HWND / etc.) alive for the
/// picker session
pub(crate) struct BackendSurface {
    pub(crate) display_handle: RawDisplayHandle,
    pub(crate) window_handle: RawWindowHandle,
    pub(crate) initial_size: (u32, u32),
    /// index into `captures` that this surface should display
    pub(crate) placement_index: usize,
}

/// backend-injected hook for nudging the OS pointer with sub-pixel
/// precision. Wayland implements this via wlr-virtual-pointer-v1's
/// `motion` request (wl_fixed deltas, 24.8 fixed-point). future
/// backends supply their own impl (e.g. Windows SendInput). `None` if
/// the platform/compositor doesn't expose a warp mechanism -- cursor_vd
/// still updates internally and the rect/magnifier still respond. the
/// OS crosshair just doesn't follow arrow keys
pub(crate) trait OsCursorWarp {
    /// move the OS pointer by `(dx, dy)` in compositor logical pixels,
    /// sub-pixel precision preserved
    fn warp_relative(&self, dx_logical: f64, dy_logical: f64);
}

pub(crate) struct PickerState {
    pub(crate) device: wgpu::Device,
    pub(crate) queue: wgpu::Queue,
    pub(super) pipeline: wgpu::RenderPipeline,
    pub(crate) windows: Vec<WindowState>,
    /// coords throughout are compositor logical (VD) pixels from xdg-output
    pub(crate) placements: Vec<OutputCapture>,
    /// which coordinate space the tooltip's cursor/size readout reports in.
    /// derived from the user's region flag at request start: `-r` -> logical,
    /// `-R` -> physical (max-scale)
    pub(super) tooltip_space: crate::cli::CoordinateSpace,
    /// one view per placement (parallel indexing). cached to avoid
    /// recreating views per tile per monitor in the stitch loop
    screenshot_views: Vec<wgpu::TextureView>,
    /// stitch resources. `bind_group_layout` is shared with the picker
    /// pipeline; nearest-neighbor sampler avoids softening at sub-rect seams
    stitch_pipeline: wgpu::RenderPipeline,
    stitch_sampler: wgpu::Sampler,
    bind_group_layout: wgpu::BindGroupLayout,
    /// shared staging buffer pool. moves into the resulting `Stitch`
    /// when the picker tears down -- daemon-lifetime cache so repeat
    /// picker invocations don't re-mmap a fresh 96 MB staging buffer
    staging_pool: std::sync::Arc<crate::gpu::StagingBufferPool>,
    pub(super) drag_start: Option<(f64, f64)>,
    /// cursor in VD coords. `None` until the first CursorMoved
    pub(super) cursor_vd: Option<(f64, f64)>,
    pub(super) modifiers: Modifiers,
    /// topmost-first. empty -> window-mode falls back to per-monitor
    pub(super) toplevels: Vec<crate::picker::toplevels::WindowRect>,
    pub(super) mode: PickerMode,
    /// one-shot stderr-hint flag for backends without a toplevel source
    pub(super) window_mode_hint_shown: bool,
    /// backend-supplied OS pointer warp (sub-pixel precise). set by the
    /// backend after `create_picker_state`. `None` when the platform
    /// doesn't support warping (cursor_vd still updates internally)
    pub(crate) cursor_warp: Option<Box<dyn OsCursorWarp>>,
    /// magnifier source-rect side length, in source pixels. adjusted by
    /// scroll wheel, clamped at the input handler
    pub(super) magnifier_viewport_pixels: u32,
    /// the corners last shown to the user in window-mode. used as the
    /// start point when the cursor moves to a new window and we begin
    /// a tween from where the rect currently sits. None outside window
    /// mode or before the first window-mode frame
    pub(super) last_window_corners: Option<Corners>,
    /// active rect-slide animation, set only while a tween is in
    /// progress. the wayland backend's tween-tick timer polls
    /// `tween.is_some()` to decide whether to keep firing
    pub(super) tween: Option<Tween>,
    /// windows pending redraw. push from input handler, drain between dispatches
    pub(crate) dirty: Vec<usize>,
}

impl PickerState {
    /// true while an animation is mid-flight. the wayland backend's
    /// tween-tick timer polls this every 16ms to decide whether to
    /// schedule the next frame
    pub(crate) fn tween_active(&self) -> bool {
        self.tween.is_some()
    }
}

/// picker sub-mode. Drag <-> Window toggle with Space; Display is its
/// own entry point (no toggle) when the picker is launched with -D
#[derive(Copy, Clone, PartialEq, Eq)]
pub(crate) enum PickerMode {
    /// default: click-and-drag a rectangle
    Drag,
    /// macOS-style window snap: the selection rect tracks whichever
    /// toplevel (or monitor, in the fallback case) is under the cursor
    Window,
    /// display snap: the selection rect tracks whichever monitor is
    /// under the cursor. like Window mode but skips the toplevel layer
    /// outright -- the user gets one full display per click
    Display,
}

impl PickerState {
    /// returns the two corners of the active selection rect after applying
    /// modifier-key constraints (1:1 / from-center). `None` when nothing
    /// should be highlighted (idle Drag mode, or no cursor position yet)
    pub(super) fn current_corners(&self) -> Option<((f64, f64), (f64, f64))> {
        match self.mode {
            PickerMode::Drag => {
                let start = self.drag_start?;
                let cursor = self.cursor_vd?;
                Some(selection_corners(start, cursor, self.modifiers))
            }
            PickerMode::Window => {
                let cursor = self.cursor_vd?;
                let (x, y, w, h) = self.window_mode_rect_at(cursor)?;
                Some(((x, y), (x + w, y + h)))
            }
            PickerMode::Display => {
                let cursor = self.cursor_vd?;
                let (x, y, w, h) = self.display_rect_at(cursor)?;
                Some(((x, y), (x + w, y + h)))
            }
        }
    }

    /// the monitor under the cursor, in logical coords. Display mode's
    /// rect-snap target. unlike `window_mode_rect_at`, this skips the
    /// toplevel layer outright -- the user only ever sees full-display
    /// rects
    pub(super) fn display_rect_at(&self, cursor: (f64, f64)) -> Option<(f64, f64, f64, f64)> {
        for p in &self.placements {
            let (x, y, lw, lh) = p.logical_rect();
            if cursor.0 >= x && cursor.0 < x + lw && cursor.1 >= y && cursor.1 < y + lh {
                return Some((x, y, lw, lh));
            }
        }
        None
    }

    /// in window-mode, the rect to highlight under the cursor: the topmost
    /// toplevel containing the cursor, falling back to the monitor under
    /// the cursor when no toplevel matches (or when no toplevel source is
    /// available at all). returns `None` if the cursor is outside every
    /// monitor - shouldn't happen in practice since the picker covers all
    /// outputs, but stays safe under hot-plug races
    pub(super) fn window_mode_rect_at(&self, cursor: (f64, f64)) -> Option<(f64, f64, f64, f64)> {
        self.window_mode_rect_and_id_at(cursor).map(|(r, _)| r)
    }

    /// like [`Self::window_mode_rect_at`] but also returns whichever
    /// window handles the picker resolved for that toplevel. all
    /// handles `None` when the cursor is on the monitor-fallback path
    /// (no toplevel under the cursor) or when neither matcher had a
    /// usable id for that window
    pub(super) fn window_mode_rect_and_id_at(
        &self,
        cursor: (f64, f64),
    ) -> Option<((f64, f64, f64, f64), crate::capture::WindowHandles)> {
        for w in &self.toplevels {
            if w.contains(cursor.0, cursor.1) {
                return Some((
                    w.vd_rect,
                    crate::capture::WindowHandles {
                        hyprland_address: w.hyprland_address.clone(),
                        wayland_identifier: w.identifier.clone(),
                    },
                ));
            }
        }
        for p in &self.placements {
            let (x, y, lw, lh) = p.logical_rect();
            if cursor.0 >= x && cursor.0 < x + lw && cursor.1 >= y && cursor.1 < y + lh {
                return Some(((x, y, lw, lh), crate::capture::WindowHandles::default()));
            }
        }
        None
    }

    /// drop the picker UI state (wgpu surfaces, pipelines, per-window
    /// bindings) and keep only what gpu_stitch needs. lets the caller
    /// dismiss the wayland overlay before starting the slow stitch
    pub(crate) fn into_stitch_assets(self) -> super::stitch::Stitch {
        super::stitch::Stitch {
            device: self.device,
            queue: self.queue,
            placements: self.placements,
            screenshot_views: self.screenshot_views,
            stitch_pipeline: self.stitch_pipeline,
            stitch_sampler: self.stitch_sampler,
            bind_group_layout: self.bind_group_layout,
            staging_pool: self.staging_pool,
        }
    }
}

pub(crate) struct WindowState {
    pub(crate) surface: wgpu::Surface<'static>,
    pub(crate) config: wgpu::SurfaceConfiguration,
    pub(super) bind_group: wgpu::BindGroup,
    pub(super) uniform_buffer: wgpu::Buffer,
    pub(super) placement_index: usize,
    pub(super) last_uniforms: Option<Uniforms>,
}

impl WindowState {
    pub(super) fn pixel_size(&self) -> [f32; 2] {
        [
            1.0 / self.config.width.max(1) as f32,
            1.0 / self.config.height.max(1) as f32,
        ]
    }
}

#[repr(C)]
#[derive(Copy, Clone, PartialEq, Pod, Zeroable)]
pub(super) struct Uniforms {
    pub(super) selection_min: [f32; 2],
    pub(super) selection_max: [f32; 2],
    pub(super) has_selection: u32,
    // bitmask of which rect edges are real selection edges (not clipped at this
    // monitor's boundary): bit 0 = left, 1 = right, 2 = top, 3 = bottom
    pub(super) edges: u32,
    // 1.0 / window physical size, used to draw a true 1-pixel border AND to
    // convert tooltip dims between window-pixel and UV in the shader
    pub(super) pixel_size: [f32; 2],
    // tooltip: rectangular overlay near the cursor showing either the
    // cursor's VD coords (idle) or the in-progress selection size (drag).
    // origin + size are in UV space (0..1). count is the number of glyphs
    // active in `tooltip_glyphs` (0..16). visible=0 skips tooltip entirely
    pub(super) tooltip_origin: [f32; 2],
    pub(super) tooltip_size: [f32; 2],
    pub(super) tooltip_count: u32,
    pub(super) tooltip_visible: u32,
    // 4 glyph ids packed per u32 (8 bits each, little-endian). Glyph id is
    // an index into the shader's FONT table - see `encode_text` below
    pub(super) tooltip_glyphs: [u32; 4],
    // physical pixels per font-bitmap pixel. CPU sets this to
    // `base_logical_size * (physical_size / logical_size)` so the tooltip
    // appears at consistent apparent size across displays of different
    // scale (HiDPI / fractional / 1x). All tooltip-cell dims in the
    // shader are derived from this
    pub(super) tooltip_font_scale: f32,
    // optional second text line (drag mode shows "X, Y" on line 1 + the
    // "W x H" selection size on line 2). 0 = single-line tooltip; tooltip
    // height contracts to one row
    pub(super) tooltip_count2: u32,
    pub(super) tooltip_glyphs2: [u32; 4],
    // magnifier: nearest-neighbor zoom of a few source pixels around the
    // cursor, for pixel-precise alignment. Visible (= 1) only on the
    // window the cursor is over; otherwise 0 and the shader skips it
    pub(super) magnifier_visible: u32,
    // side length of the source square in source pixels (e.g. 9 -> 9×9).
    // Scroll-wheel adjusts this; CPU clamps to a sane range
    pub(super) magnifier_viewport_pixels: u32,
    // Box position on screen, in window UV (top-left, then size)
    pub(super) magnifier_origin: [f32; 2],
    pub(super) magnifier_size: [f32; 2],
    // Cursor position in *screenshot texture* pixel coords. Shader floors
    // this to pick the center texel; offsets out from there per cell
    pub(super) magnifier_cursor_px: [f32; 2],
}

impl Uniforms {
    pub(super) fn empty(pixel_size: [f32; 2]) -> Self {
        Self {
            selection_min: [0.0; 2],
            selection_max: [0.0; 2],
            has_selection: 0,
            edges: 0,
            pixel_size,
            tooltip_origin: [0.0; 2],
            tooltip_size: [0.0; 2],
            tooltip_count: 0,
            tooltip_visible: 0,
            tooltip_glyphs: [0; 4],
            tooltip_font_scale: 0.0,
            tooltip_count2: 0,
            tooltip_glyphs2: [0; 4],
            magnifier_visible: 0,
            magnifier_viewport_pixels: 0,
            magnifier_origin: [0.0; 2],
            magnifier_size: [0.0; 2],
            magnifier_cursor_px: [0.0; 2],
        }
    }
}

pub(crate) const PICKER_SHADER: &str = include_str!("../shaders/picker.wgsl");

/// the surface format we pre-build the picker pipeline against. picked
/// because every wlroots/Hyprland/Sway/KWin compositor on Linux advertises
/// it, and it's almost always what the existing "first sRGB format"
/// heuristic lands on. surfaces that don't offer it fall back to a
/// per-session pipeline rebuild
pub(super) const PREWARMED_SURFACE_FORMAT: wgpu::TextureFormat =
    wgpu::TextureFormat::Bgra8UnormSrgb;

/// picker GPU resources built once in [`crate::gpu::prewarm`] and reused
/// across picker invocations: shader + pre-built render pipeline against
/// the prewarmed surface format. `Clone` is shallow (wgpu Arc handles)
#[derive(Clone)]
pub(crate) struct PickerResources {
    pub(crate) shader: wgpu::ShaderModule,
    /// pipeline pre-built for `PREWARMED_SURFACE_FORMAT`. exotic surface
    /// formats fall back to building a fresh pipeline against the actual
    /// format using `shader`
    pub(crate) pipeline: wgpu::RenderPipeline,
}

pub(crate) fn build_picker_resources(
    device: &wgpu::Device,
    pipeline_layout: &wgpu::PipelineLayout,
    cache: Option<&wgpu::PipelineCache>,
) -> PickerResources {
    let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("picker"),
        source: wgpu::ShaderSource::Wgsl(PICKER_SHADER.into()),
    });
    let pipeline = build_picker_pipeline(
        device,
        pipeline_layout,
        &shader,
        PREWARMED_SURFACE_FORMAT,
        cache,
    );
    PickerResources { shader, pipeline }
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
            compilation_options: Default::default(),
            buffers: &[],
        },
        fragment: Some(wgpu::FragmentState {
            module: shader,
            entry_point: Some("fs_main"),
            compilation_options: Default::default(),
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

pub(crate) fn create_picker_state(
    captures: Vec<OutputCapture>,
    warmed: &Prewarmed,
    surfaces: Vec<BackendSurface>,
    toplevels: Vec<crate::picker::toplevels::WindowRect>,
    tooltip_space: crate::cli::CoordinateSpace,
    initial_mode: PickerMode,
) -> Result<PickerState> {
    // wgpu handles are Arc-wrapped under the hood; cloning here yields
    // additional handles to the same instance/adapter/device/queue, letting
    // the daemon retain its long-lived `Prewarmed` across picker invocations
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
        pipeline_layout,
        stitch_pipeline,
        stitch_sampler,
    } = warmed.stitch_resources.clone();
    let PickerResources {
        shader: picker_shader,
        pipeline: prewarmed_pipeline,
    } = warmed.picker_resources.clone();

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

    // build a wgpu Texture for each output (shm upload or dmabuf import).
    // shared with the non-picker stitch paths -- see `upload_screenshots`
    let (placements, screenshot_views) = upload_screenshots(
        &device,
        &queue,
        captures,
        &stitch_pipeline,
        &stitch_sampler,
        &bind_group_layout,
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
        // (wl_surface on Linux; HWND on Windows) outlives this wgpu::Surface
        // for the picker session lifetime. We never move the backend windows
        // out from under us
        let surface = unsafe {
            instance.create_surface_unsafe(wgpu::SurfaceTargetUnsafe::RawHandle {
                raw_display_handle: Some(display_handle),
                raw_window_handle: window_handle,
            })?
        };
        let surface_caps = surface.get_capabilities(&adapter);
        // prefer `PREWARMED_SURFACE_FORMAT` so we hit the pre-built picker
        // pipeline. fall back through any sRGB format then the first
        // offered format -- matches the prior heuristic for exotic
        // compositors that don't advertise Bgra8UnormSrgb
        let format = *surface_format.get_or_insert_with(|| {
            surface_caps
                .formats
                .iter()
                .copied()
                .find(|f| *f == PREWARMED_SURFACE_FORMAT)
                .or_else(|| surface_caps.formats.iter().copied().find(|f| f.is_srgb()))
                .unwrap_or(surface_caps.formats[0])
        });

        // prefer Mailbox: still vsynced (no tearing) but doesn't stall on
        // vblank - newest submitted frame wins. saves ~1 frame of cursor->rect
        // latency on every drag move. falls back to FIFO/AutoVsync when the
        // compositor doesn't expose wp_presentation (rare on modern wlroots)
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
            width: initial_size.0.max(1),
            height: initial_size.1.max(1),
            present_mode,
            alpha_mode: surface_caps.alpha_modes[0],
            view_formats: vec![],
            // single-frame pipelining: the picker draws one fullscreen quad,
            // throughput is irrelevant and an extra in-flight frame is pure
            // input lag
            desired_maximum_frame_latency: 1,
        };
        surface.configure(&device, &config);
        let pixel_size = [1.0 / config.width as f32, 1.0 / config.height as f32];

        let texture_view = &screenshot_views[placement_index];

        let uniforms = Uniforms::empty(pixel_size);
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
            // matching format -> reuse the pipeline prewarm already
            // built. exotic format -> rebuild against this surface's
            // format using the shared shader module
            pipeline = Some(if format == PREWARMED_SURFACE_FORMAT {
                prewarmed_pipeline.clone()
            } else {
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
        screenshot_views,
        stitch_pipeline,
        stitch_sampler,
        bind_group_layout,
        staging_pool,
        drag_start: None,
        cursor_vd: None,
        modifiers: Modifiers::default(),
        toplevels,
        mode: initial_mode,
        window_mode_hint_shown: false,
        cursor_warp: None,
        magnifier_viewport_pixels: DEFAULT_MAGNIFIER_VIEWPORT,
        last_window_corners: None,
        tween: None,
        dirty: Vec::new(),
    })
}

/// default source-rect side for the magnifier (in source pixels). odd
/// so the center is a real pixel under the cursor
pub(super) const DEFAULT_MAGNIFIER_VIEWPORT: u32 = 9;
/// min/max viewport size -- clamps scroll-wheel adjustments. both are
/// odd so center-pixel highlighting stays well-defined across the range
pub(super) const MIN_MAGNIFIER_VIEWPORT: u32 = 3;
pub(super) const MAX_MAGNIFIER_VIEWPORT: u32 = 41;

/// apply the current `config` to the wgpu surface. The backend mutates
/// `windows[idx].config` first; this picks up the change
pub(crate) fn reconfigure_surface(state: &mut PickerState, idx: usize) {
    let win = &state.windows[idx];
    win.surface.configure(&state.device, &win.config);
}

pub(super) fn render_window(state: &mut PickerState, idx: usize) -> Result<()> {
    let win = &state.windows[idx];
    let surface_texture = match win.surface.get_current_texture() {
        wgpu::CurrentSurfaceTexture::Success(t) | wgpu::CurrentSurfaceTexture::Suboptimal(t) => t,
        wgpu::CurrentSurfaceTexture::Timeout
        | wgpu::CurrentSurfaceTexture::Occluded
        | wgpu::CurrentSurfaceTexture::Outdated => return Ok(()),
        wgpu::CurrentSurfaceTexture::Lost | wgpu::CurrentSurfaceTexture::Validation => {
            bail!("surface lost or invalid; recreate required");
        }
    };
    let view = surface_texture.texture.create_view(&Default::default());
    let mut encoder = state.device.create_command_encoder(&Default::default());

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
        rpass.draw(0..4, 0..1);
    }

    state.queue.submit(std::iter::once(encoder.finish()));
    surface_texture.present();
    Ok(())
}
