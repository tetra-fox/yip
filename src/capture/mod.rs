//! screen capture abstraction. backends impl [`Capturer`] under
//! [`wayland`] (and future `windows`). core code talks to the trait

use anyhow::Result;

#[cfg(target_os = "linux")]
pub mod dmabuf;

mod output;

#[cfg(target_os = "linux")]
pub mod wayland;

#[cfg(target_os = "windows")]
pub mod windows;

pub use output::{OutputCapture, OutputSource};

/// backend-neutral output metadata in compositor logical (VD) pixels
#[derive(Clone, Debug)]
pub struct OutputInfo {
    /// stable per-session opaque id. (Wayland: `wl_registry` global_name.
    /// Windows: `HMONITOR` cast.) don't compare across backends or persist
    pub id: u64,
    pub name: Option<String>,
    pub logical_x: i32,
    pub logical_y: i32,
    pub logical_width: i32,
    pub logical_height: i32,
    /// panel mode dimensions in physical pixels. zero when the backend
    /// advertised no current mode; treat as scale-unknown and skip
    /// scale-dependent optimizations
    pub physical_width: u32,
    pub physical_height: u32,
}

impl OutputInfo {
    /// this output's bounds projected into the physical max-scale space,
    /// `(x, y, w, h)`. `scale` is the desktop's global physical/logical
    /// ratio. the planner works in this space (`-R` units, the PNG's
    /// pixels), so both the single-output fast-path check and the
    /// region-intersection filter derive each output's footprint here
    pub(crate) fn physical_bounds(&self, scale: f64) -> (f64, f64, f64, f64) {
        (
            self.logical_x as f64 * scale,
            self.logical_y as f64 * scale,
            self.logical_width as f64 * scale,
            self.logical_height as f64 * scale,
        )
    }
}

/// render `outputs` as a table to `writer`, for `yip --list-displays`.
/// columns: index, name, logical position, logical size, scale
/// (physical/logical).
///
/// `aligned` false: tab-separated (cut/awk-friendly for pipes). true:
/// space-padded to the widest cell per column (readable on a tty). the
/// caller decides based on whether stdout is a terminal
pub fn write_display_list<W: std::io::Write>(
    writer: &mut W,
    outputs: &[OutputInfo],
    aligned: bool,
) -> std::io::Result<()> {
    let headers = ["index", "name", "position", "logical", "scale"];
    let rows: Vec<[String; 5]> = outputs
        .iter()
        .enumerate()
        .map(|(i, o)| {
            let scale = if o.logical_width > 0 {
                (o.physical_width as f64) / (o.logical_width as f64)
            } else {
                1.0
            };
            [
                i.to_string(),
                o.name.as_deref().unwrap_or("?").to_string(),
                format!("{},{}", o.logical_x, o.logical_y),
                format!("{}x{}", o.logical_width, o.logical_height),
                format!("{scale:.3}"),
            ]
        })
        .collect();
    if aligned {
        let mut widths = headers.map(str::len);
        for row in &rows {
            for (w, cell) in widths.iter_mut().zip(row) {
                *w = (*w).max(cell.len());
            }
        }
        // trailing column unpadded so there's no rightward whitespace
        write_row(writer, &headers, &widths)?;
        for row in &rows {
            let cells: [&str; 5] = std::array::from_fn(|i| row[i].as_str());
            write_row(writer, &cells, &widths)?;
        }
    } else {
        writeln!(writer, "{}", headers.join("\t"))?;
        for row in &rows {
            writeln!(writer, "{}", row.join("\t"))?;
        }
    }
    Ok(())
}

fn write_row<W: std::io::Write>(
    writer: &mut W,
    cells: &[&str; 5],
    widths: &[usize; 5],
) -> std::io::Result<()> {
    // pad every column but the last; the trailing cell stays flush so there's
    // no rightward whitespace
    for (cell, width) in cells[..4].iter().zip(&widths[..4]) {
        write!(writer, "{cell:<width$}  ")?;
    }
    writeln!(writer, "{}", cells[4])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn out(name: &str, lx: i32, ly: i32, lw: i32, lh: i32, pw: u32, ph: u32) -> OutputInfo {
        OutputInfo {
            id: 0,
            name: Some(name.into()),
            logical_x: lx,
            logical_y: ly,
            logical_width: lw,
            logical_height: lh,
            physical_width: pw,
            physical_height: ph,
        }
    }

    #[test]
    fn aligned_pads_to_widest_cell_per_column() {
        let outputs = vec![
            out("DP-1", 0, 0, 2304, 1296, 3840, 2160),
            out("HDMI-A-3", 2304, 0, 2304, 1296, 3840, 2160),
        ];
        let mut buf = Vec::new();
        write_display_list(&mut buf, &outputs, true).unwrap();
        let s = String::from_utf8(buf).unwrap();
        // name column widens to "HDMI-A-3" (8 chars); position to "2304,0" (6)
        assert_eq!(
            s,
            "index  name      position  logical    scale\n\
             0      DP-1      0,0       2304x1296  1.667\n\
             1      HDMI-A-3  2304,0    2304x1296  1.667\n"
        );
    }

    #[test]
    fn unaligned_emits_tabs_for_pipes() {
        let outputs = vec![out("DP-1", 0, 0, 2304, 1296, 3840, 2160)];
        let mut buf = Vec::new();
        write_display_list(&mut buf, &outputs, false).unwrap();
        let s = String::from_utf8(buf).unwrap();
        assert_eq!(
            s,
            "index\tname\tposition\tlogical\tscale\n\
             0\tDP-1\t0,0\t2304x1296\t1.667\n"
        );
    }
}

/// backend-neutral toplevel metadata. populated only when the platform
/// can capture individual windows (Wayland with ext-foreign-toplevel-
/// list-v1 + ext-foreign-toplevel-image-capture-source-manager-v1);
/// empty otherwise
#[derive(Clone, Debug)]
pub struct ToplevelInfo {
    /// compositor-assigned stable string, unique per mapped toplevel for
    /// its lifetime; two independent clients see the same value (per
    /// ext-foreign-toplevel-list-v1). picker uses it as the cross-
    /// connection key into [`Capturer::capture_toplevel`]
    pub identifier: String,
    pub title: String,
    pub app_id: String,
}

/// the ways the picker can identify a clicked window. `hyprland_address`
/// and `wayland_identifier` are alternatives; the capturer prefers
/// `hyprland_address` when both it and the Hyprland-native protocol are
/// present (no metadata-matching ambiguity). both `None` -> caller falls
/// back to a region capture
#[derive(Clone, Debug, Default)]
pub struct WindowHandles {
    /// hyprctl `address` field, hex form (e.g. `"0x55cba2a0c0a0"`).
    /// `hyprland-toplevel-export-v1` uses this directly, no metadata
    /// matching needed
    pub hyprland_address: Option<String>,
    /// ext-foreign-toplevel-list-v1 identifier. set only when the picker
    /// disambiguated this window by `(app_id, title)`; portable across
    /// compositors that ship the ext protocol
    pub wayland_identifier: Option<String>,
    /// win32 HWND as an isize address, set when the windows backend
    /// enumerated this window. `capture_toplevel` grabs it with PrintWindow
    pub windows_hwnd: Option<isize>,
}

impl WindowHandles {
    pub const fn is_empty(&self) -> bool {
        self.hyprland_address.is_none()
            && self.wayland_identifier.is_none()
            && self.windows_hwnd.is_none()
    }
}

/// query the driver's supported dmabuf modifiers for a DRM fourcc. the
/// backend calls this while negotiating a GPU-import capture; it's passed
/// in (rather than the trait depending on wgpu) so the capture layer stays
/// free of GPU types. [`crate::gpu::dmabuf_modifier_query`] builds one from
/// the warmed wgpu device
pub type ModifierQuery<'a> = &'a dyn Fn(u32) -> Vec<u64>;

/// how the caller wants an output capture's pixels delivered. the backend
/// picks the protocol path to satisfy it; the caller picks the variant from
/// whether it has a warmed gpu to import into
pub enum OutputDelivery<'a> {
    /// CPU-side RGBA via wl_shm. always available, no gpu needed. used by
    /// the single-output fast path where the bytes go straight to the
    /// encoder
    Cpu,
    /// prefer a zero-copy dmabuf the caller imports into wgpu, falling back
    /// to shm when dmabuf can't be negotiated. `ModifierQuery` reports the
    /// driver's supported modifiers during negotiation
    GpuPreferred(ModifierQuery<'a>),
}

/// a capture request: which outputs, how the pixels should arrive, and
/// whether to composite the OS cursor. the backend dispatches the best
/// protocol path internally to satisfy `delivery`
pub struct OutputRequest<'a> {
    pub outputs: &'a [OutputInfo],
    pub delivery: OutputDelivery<'a>,
    pub include_cursor: bool,
}

/// enumerate + capture outputs and toplevels. `&mut self` so the impl can
/// own its event queue / capture session behind the trait. the methods
/// describe *what* the caller wants; each backend picks the best protocol
/// path (dmabuf vs shm, hyprland-native vs ext-foreign-toplevel) internally
pub trait Capturer {
    /// currently-ready outputs. re-read per request for hot-plug
    fn ready_outputs(&mut self) -> Vec<OutputInfo>;

    /// optionally begin capturing `outputs` in the background so the grab can
    /// overlap other startup work (the wgpu prewarm). a later
    /// [`Self::capture_outputs`] for the same outputs picks up the result.
    /// default no-op: backends whose capture needs the warmed gpu (wayland's
    /// dmabuf negotiation) capture synchronously in the request instead.
    /// `include_cursor` must match the eventual request so a prefetch that
    /// composited (or skipped) the cursor is reusable
    fn start_background_capture(&mut self, _outputs: &[OutputInfo], _include_cursor: bool) {}

    /// capture the requested outputs. `OutputDelivery::Cpu` returns shm
    /// `OutputCapture`s (CPU rgba); `GpuPreferred` returns dmabuf handles
    /// where the compositor + driver allowed it and shm where they didn't,
    /// so the caller imports or uploads uniformly through `OutputCapture`
    fn capture_outputs(&mut self, request: OutputRequest<'_>) -> Result<Vec<OutputCapture>>;

    /// snapshot of currently-mapped toplevels. backends that have no
    /// per-window capture protocol return an empty list and the picker's
    /// window-mode silently falls back to crop-from-desktop
    fn enumerate_toplevels(&mut self) -> Vec<ToplevelInfo>;

    /// capture the named toplevel. dispatches internally: Hyprland's
    /// native protocol when both `hyprland_address` and the protocol are
    /// available, else `ext-foreign-toplevel-image-capture-source-manager-v1`
    /// with the `wayland_identifier`, else `Err` (caller falls back to a
    /// region capture).
    ///
    /// the dispatch is deliberately internal rather than a trait: both
    /// paths are wayland protocols negotiated through this connection's
    /// registry, so choosing between them is the same kind of decision
    /// as the dmabuf/shm ladder, and the choice depends on which handle
    /// the picker resolved per capture. compositor mechanisms that are
    /// out-of-band (ipc sockets, env detection) get trait seams instead:
    /// see [`crate::compositor::CompositorInfo`] and the picker's
    /// WindowSource. this shape expires if either happens: a third
    /// key/protocol pair joins WindowHandles (the ladder and the struct
    /// growing in lockstep means the pairing should become typed), or a
    /// consumer needs the key-to-protocol pairing enforced rather than
    /// conventional `GpuPreferred` yields a zero-copy dmabuf where the
    /// compositor + driver allow it and shm otherwise. the returned
    /// capture is placed at the origin with logical == physical size,
    /// since toplevel frames carry no compositor geometry
    fn capture_toplevel(
        &mut self,
        handles: &WindowHandles,
        delivery: OutputDelivery<'_>,
        include_cursor: bool,
    ) -> Result<OutputCapture>;
}

#[cfg(target_os = "linux")]
pub fn new_for_platform() -> Result<Box<dyn Capturer>> {
    Ok(Box::new(wayland::WaylandCapturer::new()?))
}

#[cfg(target_os = "windows")]
pub fn new_for_platform() -> Result<Box<dyn Capturer>> {
    Ok(Box::new(self::windows::WindowsCapturer::new()?))
}

// stub so other platforms reach a clean runtime bail instead of a link
// error. replaced when a mac backend lands
#[cfg(not(any(target_os = "linux", target_os = "windows")))]
pub fn new_for_platform() -> Result<Box<dyn Capturer>> {
    anyhow::bail!("no capture backend implemented for this platform yet")
}
