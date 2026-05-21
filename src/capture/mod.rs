//! screen capture abstraction. backends impl [`Capturer`] under
//! [`wayland`] (and future `windows`). core code talks to the trait

use anyhow::Result;

use crate::image::Picture;

#[cfg(target_os = "linux")]
pub mod dmabuf;

mod output;

#[cfg(target_os = "linux")]
pub mod wayland;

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
    /// panel mode dimensions in physical pixels. zero if the backend
    /// didn't advertise a current mode for this output (rare; treat as
    /// "scale unknown" and skip scale-dependent optimizations)
    pub physical_width: u32,
    pub physical_height: u32,
}

/// render `outputs` as a table to `writer`. backend-agnostic: takes
/// the cross-platform [`OutputInfo`] struct, so the future Windows
/// backend's enumeration flows through unchanged. used by
/// `yip --list-displays`. columns: index, name, logical position,
/// logical size, scale factor (physical/logical).
///
/// when `aligned` is false, columns are tab-separated (cut/awk-
/// friendly for pipes). when true, columns are space-padded to the
/// widest cell per column (readable on a tty). the caller decides
/// based on whether stdout is a terminal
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
    for i in 0..4 {
        write!(writer, "{:<w$}  ", cells[i], w = widths[i])?;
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
/// has a way to capture individual windows (Wayland with
/// ext-foreign-toplevel-list-v1 + ext-foreign-toplevel-image-capture-
/// source-manager-v1; on other backends the list is always empty)
#[derive(Clone, Debug)]
pub struct ToplevelInfo {
    /// compositor-assigned stable string. unique per mapped toplevel for
    /// the toplevel's lifetime; two independent clients see the same
    /// value (per ext-foreign-toplevel-list-v1). picker uses it as the
    /// cross-connection key into [`Capturer::capture_toplevel`]
    pub identifier: String,
    pub title: String,
    pub app_id: String,
}

/// every way the picker knows to identify a window the user clicked.
/// `hyprland_address` and `wayland_identifier` are alternatives: the
/// capturer picks whichever it can use, preferring `hyprland_address`
/// when both the field and the Hyprland-native protocol are present
/// (no metadata-matching ambiguity). either being `None` is fine; both
/// `None` is an error - the caller should fall back to a region capture
#[derive(Clone, Debug, Default)]
pub struct WindowHandles {
    /// hyprctl `address` field, hex form (e.g. `"0x55cba2a0c0a0"`).
    /// Hyprland's `hyprland-toplevel-export-v1` uses this directly so
    /// there's no metadata matching needed
    pub hyprland_address: Option<String>,
    /// ext-foreign-toplevel-list-v1 identifier. set only when the
    /// picker was able to disambiguate this window by `(app_id, title)`;
    /// portable across compositors that ship the ext protocol
    pub wayland_identifier: Option<String>,
}

impl WindowHandles {
    pub fn is_empty(&self) -> bool {
        self.hyprland_address.is_none() && self.wayland_identifier.is_none()
    }
}

/// enumerate + capture outputs. `&mut self` so the impl can own its
/// event queue / capture session / etc. behind the trait
pub trait Capturer {
    /// currently-ready outputs. re-read per request for hot-plug
    fn ready_outputs(&mut self) -> Vec<OutputInfo>;

    /// whether [`Self::capture_all`] can take the zero-copy path. reserved
    /// for callers that want to skip the dmabuf attempt (e.g. profiling)
    #[allow(dead_code)]
    fn dmabuf_available(&self) -> bool;

    /// SHM-only capture path. slower than dmabuf but always available.
    /// used by `-d X` (no GPU readback needed -- already CPU-side bytes).
    /// `include_cursor` -> protocol's `paint_cursors` option
    fn capture_shm(&mut self, outputs: &[OutputInfo], include_cursor: bool)
    -> Result<Vec<Picture>>;

    /// dmabuf-preferred with shm fallback. `modifier_query` returns the
    /// driver's supported dmabuf modifiers for a given fourcc; the caller
    /// builds it from whatever GPU state it owns (the trait stays decoupled
    /// from wgpu). `include_cursor` -> protocol's `paint_cursors` option
    fn capture_all(
        &mut self,
        outputs: &[OutputInfo],
        modifier_query: &dyn Fn(u32) -> Vec<u64>,
        include_cursor: bool,
    ) -> Result<Vec<OutputCapture>>;

    /// snapshot of currently-mapped toplevels. backends that have no
    /// per-window capture protocol return an empty list and the picker's
    /// window-mode silently falls back to crop-from-desktop
    fn enumerate_toplevels(&mut self) -> Vec<ToplevelInfo>;

    /// capture the named toplevel as a CPU-side Picture. the capturer
    /// dispatches internally: Hyprland's native protocol when both the
    /// `hyprland_address` and the protocol are available (preferred -
    /// no metadata-matching ambiguity), else
    /// `ext-foreign-toplevel-image-capture-source-manager-v1` with the
    /// `wayland_identifier`, else `Err`. caller falls back to a region
    /// capture on `Err`
    fn capture_toplevel(
        &mut self,
        handles: &WindowHandles,
        include_cursor: bool,
    ) -> Result<Picture>;
}

#[cfg(target_os = "linux")]
pub fn new_for_platform() -> Result<Box<dyn Capturer>> {
    Ok(Box::new(wayland::WaylandCapturer::new()?))
}

// stub so non-linux builds reach a clean runtime bail instead of an
// unresolved-symbol compile error. when a windows / mac backend lands it
// replaces this stub
#[cfg(not(target_os = "linux"))]
pub fn new_for_platform() -> Result<Box<dyn Capturer>> {
    anyhow::bail!("no capture backend implemented for this platform yet")
}
