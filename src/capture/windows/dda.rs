//! desktop capture via DXGI Desktop Duplication. unlike Windows.Graphics.
//! Capture it draws no on-screen security border. we capture whole monitors
//! and the shared stitch path crops, so DDA's monitor-only scope is not a
//! limitation.
//!
//! DDA does not composite the OS cursor into the frame, so screenshots never
//! include it. an opt-in cursor would draw the pointer shape from the frame's
//! pointer info; not wired up yet

use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ,
    D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
    ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO, IDXGIAdapter1,
    IDXGIFactory1, IDXGIOutput1, IDXGIResource,
};
// duplication types used only by the continuous recording stream
#[cfg(feature = "rec")]
use windows::Win32::Graphics::Dxgi::{DXGI_ERROR_ACCESS_LOST, IDXGIOutputDuplication};
// refresh-rate query for the recording fps default
#[cfg(feature = "rec")]
use windows::Win32::Graphics::Gdi::{DEVMODEW, ENUM_CURRENT_SETTINGS, EnumDisplaySettingsW};
use windows::core::Interface;
#[cfg(feature = "rec")]
use windows::core::PCWSTR;

use crate::image::Picture;

/// give up if the desktop never presents a frame into the duplication surface
/// this long. a live desktop presents within a frame or two; a perfectly
/// static one may not present at all
const FRAME_DEADLINE: Duration = Duration::from_secs(2);

/// per-monitor duplication targets, built once and reused across a capture
/// batch. one d3d11 device per adapter, shared by that adapter's outputs
pub struct Duplicator {
    monitors: Vec<MonitorTarget>,
}

struct MonitorTarget {
    /// HMONITOR address, matches `OutputInfo::id`
    hmonitor: u64,
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    output: IDXGIOutput1,
}

impl Duplicator {
    pub fn new() -> Result<Self> {
        let factory: IDXGIFactory1 =
            unsafe { CreateDXGIFactory1() }.context("CreateDXGIFactory1")?;
        let mut monitors = Vec::new();
        let mut ai = 0u32;
        // SAFETY: enum indices walk until the api returns an error (NOT_FOUND)
        while let Ok(adapter) = unsafe { factory.EnumAdapters1(ai) } {
            ai += 1;
            // collect this adapter's attached outputs before creating a device.
            // most adapters DXGI reports own no monitor: WARP, plus the
            // duplicate entries a multi-monitor nvidia driver emits for the one
            // physical gpu (one per display). a d3d11 device per adapter is
            // wasted work, and creating several concurrently contends with the
            // wgpu prewarm's d3d12 adapter probing on the same driver, so skip
            // adapters that own no output
            let mut outs: Vec<(u64, IDXGIOutput1)> = Vec::new();
            let mut oi = 0u32;
            while let Ok(output) = unsafe { adapter.EnumOutputs(oi) } {
                oi += 1;
                let Ok(output1) = output.cast::<IDXGIOutput1>() else {
                    continue;
                };
                // SAFETY: output1 is a live output
                let Ok(desc) = (unsafe { output1.GetDesc() }) else {
                    continue;
                };
                if !desc.AttachedToDesktop.as_bool() {
                    continue;
                }
                outs.push((desc.Monitor.0 as usize as u64, output1));
            }
            if outs.is_empty() {
                continue;
            }
            let (device, context) = match create_device(&adapter) {
                Ok(dc) => dc,
                Err(e) => {
                    tracing::debug!("skipping adapter {ai}: {e}");
                    continue;
                }
            };
            for (hmonitor, output) in outs {
                monitors.push(MonitorTarget {
                    hmonitor,
                    device: device.clone(),
                    context: context.clone(),
                    output,
                });
            }
        }
        if monitors.is_empty() {
            bail!("no attached DXGI desktop outputs found");
        }
        Ok(Self { monitors })
    }

    pub fn capture(&self, monitor_id: u64) -> Result<Picture> {
        let t = self
            .monitors
            .iter()
            .find(|m| m.hmonitor == monitor_id)
            .context("requested monitor is not among the DXGI outputs")?;
        capture_output(&t.device, &t.context, &t.output)
    }
}

fn create_device(adapter: &IDXGIAdapter1) -> Result<(ID3D11Device, ID3D11DeviceContext)> {
    let mut device = None;
    let mut context = None;
    // a specific adapter requires D3D_DRIVER_TYPE_UNKNOWN. BGRA support keeps
    // the device compatible with the desktop's B8G8R8A8 format.
    // SAFETY: out-params are owned locals
    unsafe {
        D3D11CreateDevice(
            adapter,
            D3D_DRIVER_TYPE_UNKNOWN,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )
    }?;
    Ok((
        device.context("D3D11CreateDevice returned no device")?,
        context.context("D3D11CreateDevice returned no context")?,
    ))
}

fn capture_output(
    device: &ID3D11Device,
    context: &ID3D11DeviceContext,
    output: &IDXGIOutput1,
) -> Result<Picture> {
    // SAFETY: device is a live d3d11 device on this output's adapter
    let dupl = unsafe { output.DuplicateOutput(device) }.context("DuplicateOutput")?;

    // the surface right after DuplicateOutput is blank: DWM has not composited
    // the desktop into it yet, and that first (empty) frame is immediately
    // "available", so a plain acquire grabs black. skip priming frames and
    // wait for one that reports a real present
    let deadline = Instant::now() + FRAME_DEADLINE;
    let source: ID3D11Texture2D = loop {
        if Instant::now() >= deadline {
            bail!("duplication never presented a desktop frame");
        }
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource: Option<IDXGIResource> = None;
        // SAFETY: info and resource are valid out-params
        match unsafe { dupl.AcquireNextFrame(200, &mut info, &mut resource) } {
            Ok(()) if info.LastPresentTime != 0 => {
                break resource
                    .take()
                    .context("AcquireNextFrame returned no resource")?
                    .cast()
                    .context("frame resource is not a d3d11 texture")?;
            }
            Ok(()) => {
                // priming frame, no desktop content yet: release and retry
                drop(resource);
                // SAFETY: pairs the successful AcquireNextFrame
                unsafe { dupl.ReleaseFrame() }.context("ReleaseFrame")?;
            }
            Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => continue,
            Err(e) => return Err(e).context("AcquireNextFrame"),
        }
    };

    let picture = read_texture(device, context, &source);
    // SAFETY: pairs the successful AcquireNextFrame that produced `source`
    let _ = unsafe { dupl.ReleaseFrame() };
    picture
}

/// copy a gpu texture into a cpu-readable staging texture, map it, and
/// reorder BGRA rows to packed opaque RGBA
fn read_texture(
    device: &ID3D11Device,
    context: &ID3D11DeviceContext,
    source: &ID3D11Texture2D,
) -> Result<Picture> {
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    // SAFETY: source is a valid texture; desc is a valid out-param
    unsafe { source.GetDesc(&mut desc) };
    desc.Usage = D3D11_USAGE_STAGING;
    // staging copy: no gpu bind, cpu-readable, no misc flags. these desc
    // fields are plain u32; the flag constants are typed newtypes
    desc.BindFlags = 0;
    desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
    desc.MiscFlags = 0;

    let mut staging: Option<ID3D11Texture2D> = None;
    // SAFETY: desc describes a staging copy of source; staging is an owned
    // out-param
    unsafe { device.CreateTexture2D(&desc, None, Some(&mut staging)) }
        .context("create staging texture")?;
    let staging = staging.context("CreateTexture2D returned no texture")?;

    // SAFETY: staging and source are same-size textures
    unsafe { context.CopyResource(&staging, source) };

    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    // SAFETY: staging is cpu-readable; mapped receives the pointer + row pitch
    unsafe { context.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped)) }
        .context("map staging texture")?;

    let rgba = bgra_to_rgba(
        mapped.pData as *const u8,
        desc.Width as usize,
        desc.Height as usize,
        mapped.RowPitch as usize,
    );

    // SAFETY: pairs the successful Map above
    unsafe { context.Unmap(&staging, 0) };

    Ok(Picture {
        rgba,
        width: desc.Width,
        height: desc.Height,
    })
}

/// a live duplication of one monitor for continuous capture, as opposed to
/// [`Duplicator::capture`] which duplicates and tears down per shot. the
/// duplication interface, staging texture, and rgba buffer are kept and
/// reused across pumps so a recording allocates nothing per frame. the
/// recording loop drives it through the `FrameSource` seam in `rec::source`
#[cfg(feature = "rec")]
pub struct DuplicationStream {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    /// kept to re-duplicate after DXGI_ERROR_ACCESS_LOST (mode change,
    /// fullscreen app takes exclusive control, secure desktop)
    output: IDXGIOutput1,
    dupl: IDXGIOutputDuplication,
    /// reused cpu-readable copy target, (re)created when absent or resized
    staging: Option<ID3D11Texture2D>,
    width: u32,
    height: u32,
    /// the display's current refresh rate in Hz, the default recording fps
    refresh_hz: u32,
    /// reused tightly-packed rgba, the buffer the encoder reads
    rgba: Vec<u8>,
}

#[cfg(feature = "rec")]
impl DuplicationStream {
    /// duplicate the monitor with the given HMONITOR id (matches
    /// [`crate::capture::OutputInfo::id`]). errors if that monitor is not
    /// among the DXGI outputs
    pub fn new(monitor_id: u64) -> Result<Self> {
        let target = Duplicator::new()?
            .monitors
            .into_iter()
            .find(|m| m.hmonitor == monitor_id)
            .context("requested monitor is not among the DXGI outputs")?;
        let MonitorTarget {
            device,
            context,
            output,
            ..
        } = target;
        // SAFETY: device is a live d3d11 device on this output's adapter
        let dupl = unsafe { output.DuplicateOutput(&device) }.context("DuplicateOutput")?;
        // SAFETY: dupl is live
        let desc = unsafe { dupl.GetDesc() };
        let (width, height) = (desc.ModeDesc.Width, desc.ModeDesc.Height);
        let refresh_hz = output_refresh_hz(&output);
        Ok(Self {
            device,
            context,
            output,
            dupl,
            staging: None,
            width,
            height,
            refresh_hz,
            rgba: vec![0u8; width as usize * height as usize * 4],
        })
    }

    /// the duplicated surface size in physical pixels, the dimensions the
    /// encoder opens with
    pub fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// the display's current refresh rate in Hz, the default recording fps
    pub fn refresh_hz(&self) -> u32 {
        self.refresh_hz
    }

    /// the newest converted frame, tightly packed rgba. all zeros until the
    /// first `next_frame` returns true
    pub fn rgba(&self) -> &[u8] {
        &self.rgba
    }

    /// wait up to `deadline` for the next present, convert it to rgba, and
    /// return true. returns false if the deadline passed with no new frame.
    /// the capture producer calls this in a loop, so it returns on the first
    /// real present rather than draining every queued frame to the deadline
    pub fn next_frame(&mut self, deadline: Instant) -> Result<bool> {
        loop {
            let now = Instant::now();
            if now >= deadline {
                return Ok(false);
            }
            let timeout_ms = u32::try_from((deadline - now).as_millis()).unwrap_or(u32::MAX);
            let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut resource: Option<IDXGIResource> = None;
            // SAFETY: info and resource are valid out-params; dupl is live
            match unsafe { self.dupl.AcquireNextFrame(timeout_ms, &mut info, &mut resource) } {
                Ok(()) => {
                    // LastPresentTime == 0 is a pointer-only update (or the
                    // blank priming frame right after DuplicateOutput): no new
                    // desktop pixels, so release and keep waiting
                    let got = info.LastPresentTime != 0;
                    if got {
                        let res = resource
                            .as_ref()
                            .context("AcquireNextFrame returned no resource")?;
                        let frame: ID3D11Texture2D =
                            res.cast().context("frame resource is not a d3d11 texture")?;
                        self.copy_to_staging(&frame)?;
                    }
                    drop(resource);
                    // SAFETY: pairs the successful AcquireNextFrame
                    unsafe { self.dupl.ReleaseFrame() }.context("ReleaseFrame")?;
                    if got {
                        self.map_staging()?;
                        return Ok(true);
                    }
                }
                // no new frame within the deadline
                Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => return Ok(false),
                // the duplication went stale (mode switch, fullscreen app,
                // secure desktop); re-duplicate and keep waiting
                Err(e) if e.code() == DXGI_ERROR_ACCESS_LOST => self.recreate()?,
                Err(e) => return Err(e).context("AcquireNextFrame"),
            }
        }
    }

    /// copy an acquired frame into the reused staging texture, (re)creating it
    /// when absent or when the source size changed
    fn copy_to_staging(&mut self, source: &ID3D11Texture2D) -> Result<()> {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: source is a valid texture; desc is a valid out-param
        unsafe { source.GetDesc(&mut desc) };
        let stale = match &self.staging {
            Some(_) => desc.Width != self.width || desc.Height != self.height,
            None => true,
        };
        if stale {
            let mut sdesc = desc;
            sdesc.Usage = D3D11_USAGE_STAGING;
            sdesc.BindFlags = 0;
            sdesc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
            sdesc.MiscFlags = 0;
            let mut staging: Option<ID3D11Texture2D> = None;
            // SAFETY: sdesc describes a staging copy of source; staging is an
            // owned out-param
            unsafe { self.device.CreateTexture2D(&sdesc, None, Some(&mut staging)) }
                .context("create staging texture")?;
            self.staging = Some(staging.context("CreateTexture2D returned no texture")?);
            self.width = desc.Width;
            self.height = desc.Height;
            self.rgba
                .resize(desc.Width as usize * desc.Height as usize * 4, 0);
        }
        let staging = self.staging.as_ref().expect("staging set above");
        // SAFETY: staging and source are same-size textures on the same device
        unsafe { self.context.CopyResource(staging, source) };
        Ok(())
    }

    /// map the staging texture and reorder its BGRA rows into the reused rgba
    /// buffer
    fn map_staging(&mut self) -> Result<()> {
        let staging = self.staging.as_ref().context("no frame to map")?;
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: staging is cpu-readable; mapped receives the pointer + pitch
        unsafe { self.context.Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped)) }
            .context("map staging texture")?;
        bgra_to_rgba_into(
            mapped.pData as *const u8,
            self.width as usize,
            self.height as usize,
            mapped.RowPitch as usize,
            &mut self.rgba,
        );
        // SAFETY: pairs the successful Map above
        unsafe { self.context.Unmap(staging, 0) };
        Ok(())
    }

    /// re-acquire the duplication after DXGI_ERROR_ACCESS_LOST; the staging
    /// texture is dropped so it rebuilds against the (possibly new) size
    fn recreate(&mut self) -> Result<()> {
        // SAFETY: output and device are live
        self.dupl = unsafe { self.output.DuplicateOutput(&self.device) }
            .context("re-DuplicateOutput after access loss")?;
        self.staging = None;
        tracing::debug!("duplication access lost; re-duplicated the output");
        Ok(())
    }
}

/// the current refresh rate of the monitor behind `output`, in Hz, from its
/// active display mode. 60 if the query fails or reports the hardware default
#[cfg(feature = "rec")]
fn output_refresh_hz(output: &IDXGIOutput1) -> u32 {
    // SAFETY: output is a live DXGI output
    let Ok(desc) = (unsafe { output.GetDesc() }) else {
        return 60;
    };
    let mut dm = DEVMODEW::default();
    dm.dmSize = size_of::<DEVMODEW>() as u16;
    // SAFETY: DeviceName is the null-terminated wide device name; dm is a valid
    // out-param
    let ok = unsafe {
        EnumDisplaySettingsW(PCWSTR(desc.DeviceName.as_ptr()), ENUM_CURRENT_SETTINGS, &mut dm)
    };
    // dmDisplayFrequency of 0 or 1 means "hardware default"; treat as unknown
    if ok.as_bool() && dm.dmDisplayFrequency > 1 {
        dm.dmDisplayFrequency
    } else {
        60
    }
}

/// reorder a mapped BGRA staging texture (row pitch may exceed width*4) into
/// tightly packed RGBA with opaque alpha, into the caller's buffer (resized to
/// fit). screenshots and recordings are opaque, so alpha is forced 0xff
fn bgra_to_rgba_into(
    src: *const u8,
    width: usize,
    height: usize,
    row_pitch: usize,
    dst: &mut Vec<u8>,
) {
    use rayon::prelude::*;
    let row_bytes = width * 4;
    dst.resize(row_bytes * height, 0);
    // bulk-copy each row out of the mapped staging memory into the packed dst.
    // reading the mapped texture with the small strided accesses a per-pixel
    // reorder wants is ~10x slower than a streaming copy; a per-row
    // copy_nonoverlapping reads it at full memory bandwidth
    for y in 0..height {
        // SAFETY: the mapped buffer holds `height` rows of `row_pitch` bytes;
        // we copy the leading `row_bytes` of each into the packed destination
        unsafe {
            std::ptr::copy_nonoverlapping(
                src.add(y * row_pitch),
                dst.as_mut_ptr().add(y * row_bytes),
                row_bytes,
            );
        }
    }
    // reorder BGRA -> RGBA in place on the now-cached buffer, forcing opaque
    // alpha. operate on u32 pixels with word-wide ALU ops, which the compiler
    // vectorizes; the equivalent per-byte swap stays scalar and costs ~30 ms
    // for a 4k frame vs ~2 ms this way. little-endian only, which windows is
    let pixels: &mut [u32] = bytemuck::cast_slice_mut(dst.as_mut_slice());
    pixels.par_chunks_mut(width).for_each(|row| {
        for p in row {
            let v = *p;
            // memory [B,G,R,A] is 0xAARRGGBB; produce [R,G,B,A] as 0xFFBBGGRR
            *p = ((v >> 16) & 0xFF) | (v & 0x0000_FF00) | ((v & 0xFF) << 16) | 0xFF00_0000;
        }
    });
}

/// allocating form of [`bgra_to_rgba_into`], for the single-shot screenshot
/// path
fn bgra_to_rgba(src: *const u8, width: usize, height: usize, row_pitch: usize) -> Vec<u8> {
    let mut rgba = Vec::new();
    bgra_to_rgba_into(src, width, height, row_pitch, &mut rgba);
    rgba
}
