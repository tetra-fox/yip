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
use windows::core::Interface;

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

/// reorder a mapped BGRA staging texture (row pitch may exceed width*4) into
/// tightly packed RGBA with opaque alpha, since screenshots are opaque
fn bgra_to_rgba(src: *const u8, width: usize, height: usize, row_pitch: usize) -> Vec<u8> {
    let row_bytes = width * 4;
    let mut rgba = vec![0u8; row_bytes * height];
    for y in 0..height {
        // SAFETY: the mapped buffer holds `height` rows of `row_pitch` bytes;
        // we read the leading `row_bytes` of each row
        let srow = unsafe { std::slice::from_raw_parts(src.add(y * row_pitch), row_bytes) };
        let drow = &mut rgba[y * row_bytes..(y + 1) * row_bytes];
        for (s, d) in srow.chunks_exact(4).zip(drow.chunks_exact_mut(4)) {
            d[0] = s[2];
            d[1] = s[1];
            d[2] = s[0];
            d[3] = 0xff;
        }
    }
    rgba
}
