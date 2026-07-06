//! the windows recording front: resolve the target monitor, build the
//! continuous DDA frame source, install a console ctrl handler so Ctrl-C
//! finalizes instead of killing the process mid-file, then hand off to the
//! platform-neutral loop in [`super::session`]. the loop and the finalize
//! policy are the same code the wayland front uses
//!
//! scope for now: the non-interactive whole-monitor targets (-d, and
//! --fullscreen = the monitor under the cursor). region crops, the
//! interactive picker, chrome, and desktop audio are later milestones; the
//! picker in particular is blocked on a wgpu dx12 transparency bug

use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result, bail};
use windows::Win32::Foundation::POINT;
use windows::Win32::Graphics::Gdi::{MONITOR_DEFAULTTONEAREST, MonitorFromPoint};
use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;

use crate::capture::OutputInfo;
use crate::capture::windows::DuplicationStream;

use super::{RecCli, RecTarget, encoder, session};

/// set by the console ctrl handler; the recording loop polls it and
/// finalizes. mirrors the linux front's signal-set STOP
static STOP: AtomicBool = AtomicBool::new(false);

/// windows console control handler for Ctrl-C / console close. returns TRUE
/// so windows does not run the default handler, which would terminate the
/// process before [`session::finalize`] writes the mp4 trailer
unsafe extern "system" fn console_ctrl_handler(_ctrl_type: u32) -> windows::core::BOOL {
    STOP.store(true, Ordering::Release);
    windows::core::BOOL(1)
}

fn install_stop_handler() {
    use windows::Win32::System::Console::SetConsoleCtrlHandler;
    // SAFETY: console_ctrl_handler is a valid extern "system" fn that only
    // does an atomic store
    if let Err(e) = unsafe { SetConsoleCtrlHandler(Some(console_ctrl_handler), true) } {
        // best-effort: without it Ctrl-C kills the process and the file gets
        // no trailer, but --duration and a clean exit still finalize
        tracing::warn!("console ctrl handler not installed: {e}");
    }
}

/// the monitor under the cursor, for --fullscreen
fn monitor_under_cursor(outputs: &[OutputInfo]) -> Result<OutputInfo> {
    let mut pt = POINT::default();
    // SAFETY: pt is a valid out-param
    unsafe { GetCursorPos(&mut pt) }.context("GetCursorPos")?;
    // SAFETY: pt is a valid screen point
    let hmon = unsafe { MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST) };
    let id = hmon.0 as usize as u64;
    outputs
        .iter()
        .find(|o| o.id == id)
        .cloned()
        .context("the cursor is not over any enumerated monitor")
}

/// map the resolved target to a single monitor. region and picker targets
/// are not implemented on windows yet
fn resolve_monitor(target: &RecTarget, outputs: &[OutputInfo]) -> Result<OutputInfo> {
    match target {
        RecTarget::Display(sel) => Ok(outputs[sel.resolve(outputs)?].clone()),
        RecTarget::CursorMonitor => monitor_under_cursor(outputs),
        RecTarget::Region(_) | RecTarget::RegionPhysical(_) => bail!(
            "region recording (-r/-R) is not implemented on windows yet; \
             record a whole display with -d"
        ),
        RecTarget::Picker(_) => bail!(
            "the interactive recording picker is not implemented on windows yet; \
             pick a display with -d"
        ),
    }
}

pub fn record(rec: &RecCli) -> Result<()> {
    if rec.audio {
        bail!("--audio is not implemented on windows yet");
    }
    let target = rec.target();

    let mut capturer = crate::capture::new_for_platform()?;
    let outputs = capturer.ready_outputs();
    let output = resolve_monitor(&target, &outputs)?;

    let mut stream = DuplicationStream::new(output.id)?;
    let (width, height) = stream.dimensions();
    if !width.is_multiple_of(2) || !height.is_multiple_of(2) {
        bail!("monitor is {width}x{height}; H.265 4:2:0 needs even dimensions");
    }

    // default to the display's native refresh; --fps overrides
    let fps = rec.fps.unwrap_or_else(|| stream.refresh_hz());
    // fail fast on encoder availability before the countdown, so a cancelled
    // countdown leaves no file behind
    let codec = encoder::pick(rec.encoder, fps)?;

    eprintln!(
        "recording {} ({width}x{height} @ {fps}fps, {codec}); Ctrl-C to stop",
        output.name.as_deref().unwrap_or("?"),
    );
    install_stop_handler();

    let control = session::UiControl::new();
    session::countdown(rec.countdown, &control, &STOP)?;
    control
        .phase
        .store(session::PHASE_RECORDING, Ordering::Release);

    let params = session::RecordParams {
        choice: rec.encoder,
        output: rec.output.clone(),
        width,
        height,
        fps,
        audio: false,
        max_frames: rec.duration.map(|secs| i64::from(secs) * i64::from(fps)),
    };
    session::run_recording(&mut stream, params, &control, &STOP, None)
}
