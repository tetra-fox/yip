use anyhow::{Context, Result, anyhow, bail};
use bytemuck::{Pod, Zeroable};
use raw_window_handle::{RawDisplayHandle, RawWindowHandle};
use wgpu::util::DeviceExt;

use crate::NAME;

use super::OutputCapture;
use super::geom::{Modifiers, selection_corners};
use super::stitch::{STITCH_SHADER, StitchResources, build_stitch_resources, upload_screenshots};

/// backend-supplied raw handles for one picker window. The backend MUST
/// keep the native surface (wl_surface / HWND / etc.) alive for the
/// picker session
pub(crate) struct BackendSurface {
    pub(crate) display_handle: RawDisplayHandle,
    pub(crate) window_handle: RawWindowHandle,
    pub(crate) initial_size: (u32, u32),
    /// index into `captures` that this surface should display
    pub(crate) placement_index: usize,
}

/// windowless wgpu state, built off-thread by [`crate::picker::start_prewarm`]
pub(crate) struct Prewarmed {
    pub(super) instance: wgpu::Instance,
    pub(super) adapter: wgpu::Adapter,
    // crate-visible so the dmabuf modifier query can clone the device
    pub(crate) device: wgpu::Device,
    pub(super) queue: wgpu::Queue,
    /// persisted driver pipeline cache; `None` if unsupported or unwritable
    pub(super) pipeline_cache: Option<wgpu::PipelineCache>,
    /// shared stitch pipeline + BGL + sampler. built once here so the
    /// per-request paths (create_stitch, create_picker_state) just clone
    /// handles rather than re-running the pipeline build
    pub(super) stitch_resources: StitchResources,
}

pub(crate) fn prewarm() -> Result<Prewarmed> {
    pollster::block_on(async {
        let instance =
            wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env());
        let adapter = instance
            .request_adapter(&wgpu::RequestAdapterOptions {
                power_preference: wgpu::PowerPreference::HighPerformance,
                compatible_surface: None,
                force_fallback_adapter: false,
            })
            .await
            .context("no compatible gpu adapter found")?;

        // PIPELINE_CACHE: persist driver-compiled pipelines across runs
        let mut required_features = wgpu::Features::empty();
        if adapter.features().contains(wgpu::Features::PIPELINE_CACHE) {
            required_features |= wgpu::Features::PIPELINE_CACHE;
        }
        // full adapter limits -- need max_texture_dimension_2d > 8192 for
        // big stitch outputs (wgpu's downlevel default is too low)
        let device_desc = wgpu::DeviceDescriptor {
            required_features,
            required_limits: adapter.limits(),
            ..Default::default()
        };

        // Linux: open via wgpu-hal so we can push VK_EXT_image_drm_format_modifier
        // for tiled-dmabuf import. Windows (d3d12) and non-Linux skip this --
        // NT shared handles import natively
        #[cfg(target_os = "linux")]
        let extended = try_open_device_with_dmabuf_modifier(&adapter, &device_desc);
        #[cfg(not(target_os = "linux"))]
        let extended: Option<(wgpu::Device, wgpu::Queue)> = None;
        let (device, queue) = match extended {
            Some(pair) => pair,
            None => adapter
                .request_device(&device_desc)
                .await
                .map_err(|e| anyhow!("request_device: {e}"))?,
        };
        let pipeline_cache = load_pipeline_cache(&device, &adapter);
        let stitch_resources = build_stitch_resources(&device, pipeline_cache.as_ref());
        // persist the cache now so the stitch pipeline entries reach disk
        // even on non-picker invocations (`-r X,Y,W,H`, full-desktop). the
        // picker path saves again after building its own pipeline
        if let Some(cache) = pipeline_cache.as_ref() {
            save_pipeline_cache(cache, &adapter);
        }
        Ok(Prewarmed {
            instance,
            adapter,
            device,
            queue,
            pipeline_cache,
            stitch_resources,
        })
    })
}

/// stable per-(adapter, shader-set) cache file. `None` if no cache dir.
/// Bump the `"v1"` schema tag below when pipeline create-info (formats,
/// blend, topology) changes in a way that invalidates the on-disk cache
fn pipeline_cache_path(adapter: &wgpu::Adapter) -> Option<std::path::PathBuf> {
    use std::hash::{Hash, Hasher};
    let adapter_key = wgpu::util::pipeline_cache_key(&adapter.get_info())?;
    let shader_hash = {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        PICKER_SHADER.hash(&mut h);
        STITCH_SHADER.hash(&mut h);
        // bump this string when pipeline create-info (formats, blend, topology)
        // changes in a way that would invalidate compiled cache entries
        "v1".hash(&mut h);
        h.finish()
    };
    let cache_dir = std::env::var_os("XDG_CACHE_HOME")
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| std::path::PathBuf::from(h).join(".cache")))?
        .join(crate::NAME);
    let _ = std::fs::create_dir_all(&cache_dir);
    Some(cache_dir.join(format!(
        "pipeline-cache-{adapter_key}-{shader_hash:016x}.bin"
    )))
}

/// try to build a `PipelineCache` from a previously-saved file. Returns
/// `None` if the feature isn't enabled, the file doesn't exist or can't be
/// read, or `create_pipeline_cache` rejects it
fn load_pipeline_cache(
    device: &wgpu::Device,
    adapter: &wgpu::Adapter,
) -> Option<wgpu::PipelineCache> {
    if !device.features().contains(wgpu::Features::PIPELINE_CACHE) {
        return None;
    }
    let path = pipeline_cache_path(adapter)?;
    let data = std::fs::read(&path).ok();
    // SAFETY: `data` is either bytes we wrote ourselves via `get_data()` in
    // a previous run on this machine, or `None`. wgpu/Vulkan validates the
    // header internally and falls back to an empty cache on mismatch (we
    // pass `fallback: true`); the worst case is a wasted load attempt
    let cache = unsafe {
        device.create_pipeline_cache(&wgpu::PipelineCacheDescriptor {
            label: Some("awrf-pipeline-cache"),
            data: data.as_deref(),
            fallback: true,
        })
    };
    Some(cache)
}

/// best-effort save. if it fails the next cold start just rebuilds.
/// call after pipelines build
pub(crate) fn save_pipeline_cache(cache: &wgpu::PipelineCache, adapter: &wgpu::Adapter) {
    let Some(data) = cache.get_data() else { return };
    let Some(path) = pipeline_cache_path(adapter) else {
        return;
    };
    let _ = std::fs::write(&path, &data);
}

/// open the device via wgpu-hal so we can push `VK_EXT_image_drm_format_modifier`.
/// Returns `None` (-> caller uses `adapter.request_device`) when the backend
/// isn't vulkan or the extension isn't supported. The extension is the gate
/// for importing tiled-modifier dmabufs (most compositors advertise only tiled)
#[cfg(target_os = "linux")]
fn try_open_device_with_dmabuf_modifier(
    adapter: &wgpu::Adapter,
    desc: &wgpu::DeviceDescriptor<'_>,
) -> Option<(wgpu::Device, wgpu::Queue)> {
    use wgpu::hal::api::Vulkan;
    // SAFETY: we never store the guard across the open_with_callback call;
    // the resulting OpenDevice owns its own raw vk handles independently
    let hal_adapter = unsafe { adapter.as_hal::<Vulkan>() }?;
    if !hal_adapter
        .physical_device_capabilities()
        .supports_extension(ash::ext::image_drm_format_modifier::NAME)
    {
        return None;
    }
    let memory_hints = wgpu::MemoryHints::Performance;
    let open_device = unsafe {
        hal_adapter.open_with_callback(
            desc.required_features,
            &desc.required_limits,
            &memory_hints,
            Some(Box::new(
                |args: wgpu::hal::vulkan::CreateDeviceCallbackArgs<'_, '_, '_>| {
                    args.extensions
                        .push(ash::ext::image_drm_format_modifier::NAME);
                },
            )),
        )
    };
    drop(hal_adapter);
    let open_device = match open_device {
        Ok(d) => d,
        Err(e) => {
            eprintln!(
                "{NAME}: open_with_callback failed ({e}); falling back to \
                 wgpu device init without VK_EXT_image_drm_format_modifier"
            );
            return None;
        }
    };
    match unsafe { adapter.create_device_from_hal::<Vulkan>(open_device, desc) } {
        Ok((device, queue)) => Some((device, queue)),
        Err(e) => {
            eprintln!(
                "{NAME}: create_device_from_hal failed ({e}); falling back to \
                 wgpu device init"
            );
            None
        }
    }
}

/// backend-injected hook for nudging the OS pointer with sub-pixel
/// precision. Wayland implements this via wlr-virtual-pointer-v1's
/// `motion` request (wl_fixed deltas, 24.8 fixed-point). Future
/// backends supply their own impl (e.g. Windows SendInput). `None` if
/// the platform/compositor doesn't expose a warp mechanism -- cursor_vd
/// still updates internally and the rect/magnifier still respond; the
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
    /// one view per placement (parallel indexing). Cached to avoid
    /// recreating views per tile per monitor in the stitch loop
    screenshot_views: Vec<wgpu::TextureView>,
    /// stitch resources. `bind_group_layout` is shared with the picker
    /// pipeline; nearest-neighbor sampler avoids softening at sub-rect seams
    stitch_pipeline: wgpu::RenderPipeline,
    stitch_sampler: wgpu::Sampler,
    bind_group_layout: wgpu::BindGroupLayout,
    pub(super) drag_start: Option<(f64, f64)>,
    /// Cursor in VD coords. `None` until the first CursorMoved
    pub(super) cursor_vd: Option<(f64, f64)>,
    pub(super) modifiers: Modifiers,
    /// topmost-first. Empty -> window-mode falls back to per-monitor
    pub(super) toplevels: Vec<crate::picker::toplevels::WindowRect>,
    pub(super) mode: PickerMode,
    /// one-shot stderr-hint flag for backends without a toplevel source
    pub(super) window_mode_hint_shown: bool,
    /// backend-supplied OS pointer warp (sub-pixel precise). Set by the
    /// backend after `create_picker_state`; `None` when the platform
    /// doesn't support warping (cursor_vd still updates internally)
    pub(crate) cursor_warp: Option<Box<dyn OsCursorWarp>>,
    /// magnifier source-rect side length, in source pixels. Adjusted by
    /// scroll wheel; clamped at the input handler
    pub(super) magnifier_viewport_pixels: u32,
    /// Windows pending redraw. Push from input handler; drain between dispatches
    pub(crate) dirty: Vec<usize>,
}

/// Picker sub-mode. Toggled with Space; Escape backs out to Drag
#[derive(Copy, Clone, PartialEq, Eq)]
pub(crate) enum PickerMode {
    /// default: click-and-drag a rectangle
    Drag,
    /// macOS-style window snap: the selection rect tracks whichever
    /// toplevel (or monitor, in the fallback case) is under the cursor
    Window,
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
        }
    }

    /// in window-mode, the rect to highlight under the cursor: the topmost
    /// toplevel containing the cursor, falling back to the monitor under
    /// the cursor when no toplevel matches (or when no toplevel source is
    /// available at all). Returns `None` if the cursor is outside every
    /// monitor - shouldn't happen in practice since the picker covers all
    /// outputs, but stays safe under hot-plug races
    pub(super) fn window_mode_rect_at(&self, cursor: (f64, f64)) -> Option<(f64, f64, f64, f64)> {
        for w in &self.toplevels {
            if w.contains(cursor.0, cursor.1) {
                return Some(w.vd_rect);
            }
        }
        for p in &self.placements {
            let (x, y, lw, lh) = p.logical_rect();
            if cursor.0 >= x && cursor.0 < x + lw && cursor.1 >= y && cursor.1 < y + lh {
                return Some((x, y, lw, lh));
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

const PICKER_SHADER: &str = include_str!("../shaders/picker.wgsl");

pub(crate) fn create_picker_state(
    captures: Vec<OutputCapture>,
    warmed: &Prewarmed,
    surfaces: Vec<BackendSurface>,
    toplevels: Vec<crate::picker::toplevels::WindowRect>,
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
    let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("picker"),
        source: wgpu::ShaderSource::Wgsl(PICKER_SHADER.into()),
    });

    let debug = std::env::var_os("AWRF_DEBUG").is_some();
    if debug {
        eprintln!("[diag] {} captures to place:", captures.len());
        for (i, c) in captures.iter().enumerate() {
            eprintln!(
                "[diag]  cap {}: name={:?} physical={}x{} logical_origin={:?} logical_size={}x{}",
                i,
                c.name,
                c.physical_size.0,
                c.physical_size.1,
                c.logical_origin,
                c.logical_size.0,
                c.logical_size.1,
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
        let format = *surface_format.get_or_insert_with(|| {
            surface_caps
                .formats
                .iter()
                .copied()
                .find(|f| f.is_srgb())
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
            pipeline = Some(
                device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                    label: None,
                    layout: Some(&pipeline_layout),
                    vertex: wgpu::VertexState {
                        module: &shader,
                        entry_point: Some("vs_main"),
                        compilation_options: Default::default(),
                        buffers: &[],
                    },
                    fragment: Some(wgpu::FragmentState {
                        module: &shader,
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
                    cache: warmed.pipeline_cache.as_ref(),
                }),
            );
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

    // both pipelines built - persist the (possibly updated) cache so the
    // next process can skip recompilation
    if let Some(cache) = warmed.pipeline_cache.as_ref() {
        save_pipeline_cache(cache, &warmed.adapter);
    }

    Ok(PickerState {
        device,
        queue,
        pipeline,
        windows,
        placements,
        screenshot_views,
        stitch_pipeline,
        stitch_sampler,
        bind_group_layout,
        drag_start: None,
        cursor_vd: None,
        modifiers: Modifiers::default(),
        toplevels,
        mode: PickerMode::Drag,
        window_mode_hint_shown: false,
        cursor_warp: None,
        magnifier_viewport_pixels: DEFAULT_MAGNIFIER_VIEWPORT,
        dirty: Vec::new(),
    })
}

/// default source-rect side for the magnifier (in source pixels). Odd
/// so the center is a real pixel under the cursor
pub(super) const DEFAULT_MAGNIFIER_VIEWPORT: u32 = 9;
/// min/max viewport size -- clamps scroll-wheel adjustments. Both are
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
