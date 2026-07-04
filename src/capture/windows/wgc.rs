//! one-shot output capture via Windows.Graphics.Capture. build a d3d11
//! device, make a GraphicsCaptureItem from an HMONITOR, pull a single frame
//! through a free-threaded frame pool, copy the d3d texture to a cpu-mapped
//! staging texture, and reorder BGRA -> RGBA. the frame pool delivers on a
//! system thread, so a condvar bridges that thread and this one

use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use windows::Foundation::TypedEventHandler;
use windows::Graphics::Capture::{Direct3D11CaptureFramePool, GraphicsCaptureItem};
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE, D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ,
    D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
    ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Gdi::HMONITOR;
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::core::{IInspectable, Interface};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Win32::Graphics::Dxgi::IDXGIDevice;

use crate::image::Picture;

/// initialize this thread's COM apartment as MTA, which WinRT activation
/// (the capture-item factory, the free-threaded frame pool) needs
pub fn ensure_com_mta() {
    // S_FALSE (already init this thread) and RPC_E_CHANGED_MODE (thread
    // already in another apartment) are both fine; a genuine apartment
    // problem surfaces on the first WinRT call below
    let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
}

/// d3d11 device + immediate context + its WinRT projection, reused across
/// every monitor in one capture batch
pub struct D3d {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    rt_device: IDirect3DDevice,
}

impl D3d {
    pub fn new() -> Result<Self> {
        let (device, context) = create_device()?;
        // WGC wants the device as a WinRT IDirect3DDevice; bridge through the
        // dxgi device
        let dxgi: IDXGIDevice = device.cast().context("d3d11 device is not a dxgi device")?;
        let inspectable = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi) }
            .context("CreateDirect3D11DeviceFromDXGIDevice")?;
        let rt_device: IDirect3DDevice = inspectable.cast().context("cast to IDirect3DDevice")?;
        Ok(Self {
            device,
            context,
            rt_device,
        })
    }
}

/// create a hardware d3d11 device, falling back to the WARP software
/// rasterizer (headless / RDP / no GPU) before giving up
fn create_device() -> Result<(ID3D11Device, ID3D11DeviceContext)> {
    match create_device_of_type(D3D_DRIVER_TYPE_HARDWARE) {
        Ok(pair) => Ok(pair),
        Err(e) => {
            tracing::debug!("hardware d3d11 device failed ({e}); trying WARP");
            create_device_of_type(D3D_DRIVER_TYPE_WARP).context("WARP d3d11 device")
        }
    }
}

fn create_device_of_type(kind: D3D_DRIVER_TYPE) -> Result<(ID3D11Device, ID3D11DeviceContext)> {
    let mut device: Option<ID3D11Device> = None;
    let mut context: Option<ID3D11DeviceContext> = None;
    // SAFETY: all out-params are owned locals; BGRA support is required for
    // the WinRT interop device
    unsafe {
        D3D11CreateDevice(
            None,
            kind,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )
    }?;
    let device = device.context("D3D11CreateDevice returned no device")?;
    let context = context.context("D3D11CreateDevice returned no context")?;
    Ok((device, context))
}

/// capture one monitor and return its pixels as RGBA
pub fn capture_monitor(d3d: &D3d, hmon: HMONITOR, include_cursor: bool) -> Result<Picture> {
    let item = create_item_for_monitor(hmon)?;
    let size = item.Size().context("capture item size")?;
    if size.Width <= 0 || size.Height <= 0 {
        bail!("monitor capture item has non-positive size {size:?}");
    }

    let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
        &d3d.rt_device,
        DirectXPixelFormat::B8G8R8A8UIntNormalized,
        1,
        size,
    )
    .context("create frame pool")?;
    let session = pool.CreateCaptureSession(&item).context("create capture session")?;
    if let Err(e) = session.SetIsCursorCaptureEnabled(include_cursor) {
        // older builds lack the setter; capture still succeeds with the
        // default cursor behavior
        tracing::warn!("SetIsCursorCaptureEnabled({include_cursor}) failed: {e}");
    }

    // FrameArrived fires on a system thread; flip a flag and wake this one
    let ready = Arc::new((Mutex::new(false), Condvar::new()));
    let ready_cb = Arc::clone(&ready);
    let handler = TypedEventHandler::<Direct3D11CaptureFramePool, IInspectable>::new(
        move |_pool, _args| {
            let (lock, cvar) = &*ready_cb;
            *lock.lock().unwrap() = true;
            cvar.notify_all();
            Ok(())
        },
    );
    let _token = pool.FrameArrived(&handler).context("subscribe FrameArrived")?;

    session.StartCapture().context("start capture")?;
    wait_for_frame(&ready)?;

    let frame = pool.TryGetNextFrame().context("get first frame")?;
    let picture = read_frame(d3d, &frame);

    // tear down before returning either way
    let _ = session.Close();
    let _ = pool.Close();
    picture
}

fn create_item_for_monitor(hmon: HMONITOR) -> Result<GraphicsCaptureItem> {
    let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
        .context("GraphicsCaptureItem interop factory")?;
    // SAFETY: hmon is a live monitor handle from EnumDisplayMonitors
    let item = unsafe { interop.CreateForMonitor(hmon) }.context("CreateForMonitor")?;
    Ok(item)
}

fn wait_for_frame(ready: &Arc<(Mutex<bool>, Condvar)>) -> Result<()> {
    let (lock, cvar) = &**ready;
    let mut got = lock.lock().unwrap();
    while !*got {
        let (g, timeout) = cvar
            .wait_timeout(got, Duration::from_secs(3))
            .expect("frame-ready mutex poisoned");
        got = g;
        if timeout.timed_out() && !*got {
            bail!("timed out waiting for the first capture frame");
        }
    }
    Ok(())
}

/// copy the frame's d3d texture into a cpu-readable staging texture, map it,
/// and reorder BGRA rows to packed RGBA
fn read_frame(
    d3d: &D3d,
    frame: &windows::Graphics::Capture::Direct3D11CaptureFrame,
) -> Result<Picture> {
    let surface = frame.Surface().context("frame surface")?;
    let access: IDirect3DDxgiInterfaceAccess =
        surface.cast().context("surface dxgi interface access")?;
    // SAFETY: the surface wraps a d3d11 texture; GetInterface hands back that
    // COM interface
    let source: ID3D11Texture2D = unsafe { access.GetInterface() }.context("frame texture")?;

    let mut desc = D3D11_TEXTURE2D_DESC::default();
    // SAFETY: source is a valid texture; desc is a valid out-param
    unsafe { source.GetDesc(&mut desc) };
    desc.Usage = D3D11_USAGE_STAGING;
    // staging copy: no gpu bind, cpu-readable, no misc flags. the desc's
    // flag fields are plain u32; the flag constants are typed newtypes
    desc.BindFlags = 0;
    desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
    desc.MiscFlags = 0;

    let mut staging: Option<ID3D11Texture2D> = None;
    // SAFETY: desc describes a staging copy of source; staging is an owned
    // out-param
    unsafe { d3d.device.CreateTexture2D(&desc, None, Some(&mut staging)) }
        .context("create staging texture")?;
    let staging = staging.context("CreateTexture2D returned no texture")?;

    // SAFETY: staging and source are both valid textures of the same size
    unsafe { d3d.context.CopyResource(&staging, &source) };

    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    // SAFETY: staging is CPU-readable (usage STAGING, cpu access READ);
    // mapped receives the pointer + row pitch
    unsafe {
        d3d.context
            .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
    }
    .context("map staging texture")?;

    let rgba = bgra_to_rgba(
        mapped.pData as *const u8,
        desc.Width as usize,
        desc.Height as usize,
        mapped.RowPitch as usize,
    );

    // SAFETY: pairs the successful Map above
    unsafe { d3d.context.Unmap(&staging, 0) };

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
        // we read the first `row_bytes` of each row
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
