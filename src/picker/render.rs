use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use bytemuck::{Pod, Zeroable};
use raw_window_handle::{RawDisplayHandle, RawWindowHandle};
use wgpu::util::DeviceExt;

use crate::capture::OutputCapture;
use crate::gpu::Prewarmed;

use super::geom::{Modifiers, selection_corners};
use crate::stitch::{StitchResources, upload_screenshots};

/// pair of corners describing a selection rect in VD coords
pub(super) type Corners = ((f64, f64), (f64, f64));

/// how long the window-mode rect takes to slide to a newly-hovered
/// window. 150ms with ease-out-cubic
const TWEEN_DURATION: Duration = Duration::from_millis(150);

/// how long the whole overlay takes to fade in at open (windows only; other
/// compositors animate the window themselves). ease-out-cubic
const FADE_DURATION: Duration = Duration::from_millis(250);

/// running tween between two rects, live only in window-mode while the
/// rect is mid-flight; cleared once it settles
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

/// backend-supplied raw handles for one picker window. the backend must
/// keep the native surface alive for the picker session
pub(crate) struct BackendSurface {
    pub(crate) display_handle: RawDisplayHandle,
    pub(crate) window_handle: RawWindowHandle,
    pub(crate) initial_size: (u32, u32),
    /// index into `captures` that this surface should display
    pub(crate) placement_index: usize,
}

/// backend hook for nudging the OS pointer with sub-pixel precision.
/// Wayland implements it via wlr-virtual-pointer-v1's `motion` request
/// (wl_fixed deltas, 24.8). `None` when the platform exposes no warp
/// mechanism: cursor_vd still updates and the rect/magnifier respond, but
/// the OS crosshair doesn't follow arrow keys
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
    /// one view per placement (parallel indexing), cached so the stitch
    /// loop doesn't recreate views per tile per monitor
    screenshot_views: Vec<wgpu::TextureView>,
    /// live-magnifier write targets, parallel to placements: the
    /// recording picker's otherwise-empty textures, written per
    /// screencopy region capture. `None` per slot on the frozen picker
    /// (its textures are the capture itself)
    pub(crate) live_textures: Vec<Option<wgpu::Texture>>,
    /// set by the backend when it can source live magnifier pixels
    /// (wlr-screencopy bound); gates the magnifier in the live picker
    pub(crate) live_mag: bool,
    /// stitch resources. `bind_group_layout` is shared with the picker
    /// pipeline; the nearest-neighbor sampler avoids softening at seams
    stitch_pipeline: wgpu::RenderPipeline,
    stitch_sampler: wgpu::Sampler,
    bind_group_layout: wgpu::BindGroupLayout,
    /// shared staging buffer pool, moved into the resulting `Stitch` on
    /// teardown so repeat picker invocations don't re-mmap the staging
    /// buffer
    staging_pool: std::sync::Arc<crate::gpu::StagingBufferPool>,
    pub(super) drag_start: Option<(f64, f64)>,
    /// cursor in VD coords. `None` until the first CursorMoved
    pub(super) cursor_vd: Option<(f64, f64)>,
    pub(super) modifiers: Modifiers,
    /// topmost-first. empty -> window-mode falls back to per-monitor
    pub(super) toplevels: Vec<crate::picker::toplevels::WindowRect>,
    pub(super) mode: PickerMode,
    /// true: the base scene is a frozen capture (screenshots). false:
    /// the live desktop shows through (recording); implies the
    /// recording drag rules (single-monitor clamp, even snapping) and
    /// no magnifier
    pub(super) freeze: bool,
    /// see [`DragClamp`]; `None` outside recording or before a press
    pub(super) drag_clamp: Option<DragClamp>,
    /// one-shot stderr-hint flag for backends without a toplevel source
    pub(super) window_mode_hint_shown: bool,
    /// backend-supplied OS pointer warp, set after `create_picker_state`.
    /// `None` when the platform can't warp (cursor_vd still updates)
    pub(crate) cursor_warp: Option<Box<dyn OsCursorWarp>>,
    /// magnifier source-rect side length in source pixels, adjusted by
    /// scroll wheel and clamped at the input handler
    pub(super) magnifier_viewport_pixels: u32,
    /// tab toggles the tooltip + magnifier; some selections want the
    /// pixels underneath unobstructed
    pub(super) hud_visible: bool,
    /// corners last shown in window-mode, the start point for a tween when
    /// the cursor moves to a new window. None outside window mode or before
    /// the first window-mode frame
    pub(super) last_window_corners: Option<Corners>,
    /// active rect-slide animation, set only while a tween is in progress
    pub(super) tween: Option<Tween>,
    /// start of the open fade-in, set by the windows backend once the overlay
    /// is shown. `None` on platforms whose compositor animates the window
    pub(super) fade_start: Option<Instant>,
    /// windows pending redraw; pushed from the input handler, drained
    /// between dispatches
    pub(crate) dirty: Vec<usize>,
}

impl PickerState {
    /// true while an animation is mid-flight; the wayland backend polls
    /// this to decide whether to schedule the next frame
    pub(crate) const fn tween_active(&self) -> bool {
        self.tween.is_some()
    }

    /// the open fade-in factor, 0..1. 1.0 (fully in) once the fade elapses or
    /// when no fade is running
    pub(crate) fn fade_value(&self) -> f32 {
        let Some(start) = self.fade_start else {
            return 1.0;
        };
        let elapsed = start.elapsed();
        if elapsed >= FADE_DURATION {
            return 1.0;
        }
        let t = elapsed.as_secs_f32() / FADE_DURATION.as_secs_f32();
        // ease-out-cubic, matching the rect tween's feel
        1.0 - (1.0 - t).powi(3)
    }

    /// true while the open fade-in is still ramping
    pub(crate) fn fade_active(&self) -> bool {
        self.fade_start
            .is_some_and(|start| start.elapsed() < FADE_DURATION)
    }

    /// true while any animation (rect tween or open fade) needs another frame
    pub(crate) fn animating(&self) -> bool {
        self.tween_active() || self.fade_active()
    }
}

/// recording-mode drag constraint, captured at mouse-down: the monitor
/// the drag started on plus its physical-per-logical ratios. the drag
/// clamps to this rect and snaps to even physical dimensions
#[derive(Copy, Clone)]
pub(crate) struct DragClamp {
    pub(super) rect: (f64, f64, f64, f64),
    pub(super) rx: f64,
    pub(super) ry: f64,
}

/// picker sub-mode. Drag <-> Window toggle with Space; Display is its own
/// entry point (no toggle), launched with -D
#[derive(Copy, Clone, PartialEq, Eq)]
pub(crate) enum PickerMode {
    /// click-and-drag a rectangle
    Drag,
    /// window snap: the rect tracks whichever toplevel (or monitor, in the
    /// fallback) is under the cursor
    Window,
    /// display snap: the rect tracks whichever monitor is under the cursor,
    /// skipping the toplevel layer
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
                let mut cursor = self.cursor_vd?;
                if let Some(c) = self.drag_clamp {
                    cursor = (
                        cursor.0.clamp(c.rect.0, c.rect.0 + c.rect.2),
                        cursor.1.clamp(c.rect.1, c.rect.1 + c.rect.3),
                    );
                }
                let corners = selection_corners(start, cursor, self.modifiers);
                Some(match self.drag_clamp {
                    Some(c) => snap_even_physical(corners, c),
                    None => corners,
                })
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

    /// the monitor under the cursor in logical coords, Display mode's
    /// rect-snap target. skips the toplevel layer, unlike
    /// `window_mode_rect_at`
    pub(super) fn display_rect_at(&self, cursor: (f64, f64)) -> Option<(f64, f64, f64, f64)> {
        for p in &self.placements {
            let (x, y, lw, lh) = p.logical_rect();
            if cursor.0 >= x && cursor.0 < x + lw && cursor.1 >= y && cursor.1 < y + lh {
                return Some((x, y, lw, lh));
            }
        }
        None
    }

    /// in window-mode, the rect to highlight: the topmost toplevel
    /// containing the cursor, falling back to the monitor under the cursor
    /// when no toplevel matches. `None` if the cursor is outside every
    /// monitor (possible under a hot-plug race)
    pub(super) fn window_mode_rect_at(&self, cursor: (f64, f64)) -> Option<(f64, f64, f64, f64)> {
        self.window_mode_rect_and_id_at(cursor).map(|(r, _)| r)
    }

    /// like [`Self::window_mode_rect_at`] but also returns the window
    /// handles resolved for that toplevel. all `None` on the monitor-
    /// fallback path or when no matcher had a usable id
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
                        windows_hwnd: w.windows_hwnd,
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

    /// drop the picker UI state (surfaces, pipelines, per-window bindings)
    /// and keep only what gpu_stitch needs, so the caller can dismiss the
    /// overlay before the slow stitch
    pub(crate) fn into_stitch_assets(self) -> crate::stitch::Stitch {
        crate::stitch::Stitch {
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

/// shrink the selection so its physical dimensions are even (H.265
/// 4:2:0 encodes even sizes only; the picker shows what will encode).
/// shrinks toward the min corner so the rect never escapes the monitor
fn snap_even_physical(corners: Corners, c: DragClamp) -> Corners {
    let ((ax, ay), (bx, by)) = corners;
    let (min_x, max_x) = if ax <= bx { (ax, bx) } else { (bx, ax) };
    let (min_y, max_y) = if ay <= by { (ay, by) } else { (by, ay) };
    let w_even = ((max_x - min_x) * c.rx).floor() as u64 & !1;
    let h_even = ((max_y - min_y) * c.ry).floor() as u64 & !1;
    (
        (min_x, min_y),
        (min_x + w_even as f64 / c.rx, min_y + h_even as f64 / c.ry),
    )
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
    // which rect edges are real selection edges, not clipped at this
    // monitor's boundary: bit 0 = left, 1 = right, 2 = top, 3 = bottom
    pub(super) edges: u32,
    // 1.0 / window physical size, for a true 1-pixel border and for
    // converting tooltip dims between window-pixel and UV in the shader
    pub(super) pixel_size: [f32; 2],
    // tooltip overlay near the cursor: cursor VD coords (idle) or the
    // selection size (drag). origin + size in UV (0..1); count is the
    // active glyph count (0..16); visible=0 skips it
    pub(super) tooltip_origin: [f32; 2],
    pub(super) tooltip_size: [f32; 2],
    pub(super) tooltip_count: u32,
    pub(super) tooltip_visible: u32,
    // 4 glyph ids per u32 (8 bits each, little-endian). glyph id indexes
    // the shader's FONT table; see `encode_text`
    pub(super) tooltip_glyphs: [u32; 4],
    // physical pixels per font-bitmap pixel. set to `base_logical *
    // (physical_size / logical_size)` so the tooltip's apparent size holds
    // across display scales; the shader derives all cell dims from it
    pub(super) tooltip_font_scale: f32,
    // optional second line (drag mode: "X, Y" on line 1, "W x H" on line
    // 2). 0 contracts the tooltip to one row
    pub(super) tooltip_count2: u32,
    pub(super) tooltip_glyphs2: [u32; 4],
    // magnifier: nearest-neighbor zoom around the cursor. 1 only on the
    // window under the cursor, else 0 and the shader skips it
    pub(super) magnifier_visible: u32,
    // source square side in source pixels (9 -> 9x9). scroll-wheel adjusts
    // it; the CPU clamps the range
    pub(super) magnifier_viewport_pixels: u32,
    // box position on screen in window UV (top-left, then size)
    pub(super) magnifier_origin: [f32; 2],
    pub(super) magnifier_size: [f32; 2],
    // cursor in screenshot-texture pixel coords; the shader floors it to
    // the center texel and offsets per cell
    pub(super) magnifier_cursor_px: [f32; 2],
    // 1 = frozen capture base, 0 = live desktop base
    pub(super) freeze: u32,
    // whole-overlay fade-in 0..1 (windows); 1.0 elsewhere
    pub(super) fade: f32,
    pub(super) _pad: [u32; 2],
}

impl Uniforms {
    pub(super) const fn empty(pixel_size: [f32; 2], freeze: bool) -> Self {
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
            freeze: freeze as u32,
            // default fully faded-in; the windows backend ramps it during the
            // opening animation, every other path leaves it at 1.0
            fade: 1.0,
            _pad: [0; 2],
        }
    }
}

pub(crate) const PICKER_SHADER: &str = include_str!("../shaders/picker.wgsl");

/// the surface format the picker pipeline is pre-built against. every
/// wlroots/Hyprland/Sway/KWin compositor advertises it, and it's almost
/// always what the "first sRGB format" heuristic lands on. surfaces
/// without it fall back to a per-session pipeline rebuild
pub(super) const PREWARMED_SURFACE_FORMAT: wgpu::TextureFormat =
    wgpu::TextureFormat::Bgra8UnormSrgb;

/// picker GPU resources built once in [`crate::gpu::prewarm`] and reused
/// across invocations: shader + render pipeline against the prewarmed
/// surface format. `Clone` is shallow (wgpu Arc handles)
#[derive(Clone)]
pub(crate) struct PickerResources {
    pub(crate) shader: wgpu::ShaderModule,
    /// pipeline pre-built for `PREWARMED_SURFACE_FORMAT`; exotic formats
    /// fall back to a fresh pipeline built from `shader`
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

/// what the picker's base scene is made of, and whether a live
/// magnifier source exists when it's the live desktop
#[derive(Copy, Clone)]
pub(crate) enum PickerBase {
    /// frozen captures: the screenshot picker. magnifier samples them
    Frozen,
    /// transparent overlay on the live desktop: the recording picker.
    /// `magnifier` is true when the backend can stream region captures
    /// into the placement textures (wlr-screencopy bound)
    Live { magnifier: bool },
}

pub(crate) fn create_picker_state(
    captures: Vec<OutputCapture>,
    warmed: &Prewarmed,
    surfaces: Vec<BackendSurface>,
    toplevels: Vec<crate::picker::toplevels::WindowRect>,
    tooltip_space: crate::cli::CoordinateSpace,
    initial_mode: PickerMode,
    base: PickerBase,
) -> Result<PickerState> {
    let freeze = matches!(base, PickerBase::Frozen);
    let live_mag = matches!(base, PickerBase::Live { magnifier: true });
    // wgpu handles are Arc-backed; cloning yields handles to the same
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
        pipeline_layout,
        stitch_pipeline,
        stitch_sampler,
    } = warmed.stitch_resources.clone();
    // prewarm pre-builds the picker pipeline when the plan is a picker (and
    // always for the daemon); build it here if it didn't, so this stays
    // correct if a picker ever runs off a prewarm that skipped it
    let PickerResources {
        shader: picker_shader,
        pipeline: prewarmed_pipeline,
    } = warmed.picker_resources.clone().unwrap_or_else(|| {
        build_picker_resources(&device, &pipeline_layout, warmed.pipeline_cache.as_ref())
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
        &stitch_pipeline,
        &stitch_sampler,
        &bind_group_layout,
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
        // prefer `PREWARMED_SURFACE_FORMAT` to hit the pre-built pipeline,
        // else any sRGB format, else the first offered. an empty format
        // list means the surface is unusable (a wayland protocol error
        // killed the connection during setup), so error rather than index
        // into nothing
        let format = if let Some(f) = surface_format {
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
            // Auto reproduces the pre-wgpu-30 behavior (sRGB for these
            // formats); the picker has no HDR/wide-gamut ambitions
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
                surface_caps.alpha_modes[0]
            } else {
                surface_caps
                    .alpha_modes
                    .iter()
                    .copied()
                    .find(|m| {
                        matches!(
                            m,
                            wgpu::CompositeAlphaMode::PreMultiplied
                                | wgpu::CompositeAlphaMode::PostMultiplied
                        )
                    })
                    .context("recording picker needs surface transparency; this compositor offers only opaque")?
            },
            view_formats: vec![],
            // the picker draws one fullscreen quad, so an extra in-flight
            // frame is pure input lag
            desired_maximum_frame_latency: 1,
        };
        surface.configure(&device, &config);
        let pixel_size = [1.0 / config.width as f32, 1.0 / config.height as f32];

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
            // matching format reuses prewarm's pipeline; exotic format
            // rebuilds against this surface's format from the shared shader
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
        freeze,
        hud_visible: true,
        drag_clamp: None,
        window_mode_hint_shown: false,
        cursor_warp: None,
        magnifier_viewport_pixels: DEFAULT_MAGNIFIER_VIEWPORT,
        last_window_corners: None,
        tween: None,
        fade_start: None,
        dirty: Vec::new(),
    })
}

/// default magnifier source-rect side in source pixels. odd so the center
/// is a real pixel under the cursor
pub(super) const DEFAULT_MAGNIFIER_VIEWPORT: u32 = 9;
/// min/max viewport size clamping scroll-wheel adjustments. both odd so
/// center-pixel highlighting stays well-defined across the range
pub(super) const MIN_MAGNIFIER_VIEWPORT: u32 = 3;
pub(super) const MAX_MAGNIFIER_VIEWPORT: u32 = 41;
/// extra physical pixels the live magnifier's capture region extends
/// past the source square, absorbing pointer motion between the request
/// and the copy. chrome placement also clears this much so the tooltip
/// and the magnifier box can't be captured into their own zoom
pub(crate) const MAGNIFIER_REGION_PAD: u32 = 8;

/// apply the current `config` to the wgpu surface. the backend mutates
/// `windows[idx].config` first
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
        rpass.draw(0..4, 0..1);
    }

    state.queue.submit(std::iter::once(encoder.finish()));
    state.queue.present(surface_texture);
    Ok(())
}
