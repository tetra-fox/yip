//! captured-frame output type, shared between backends and the picker.
//! lives here (not in picker) so the `Capturer` trait can name its own
//! return type without crossing back up into the frontend

use super::OutputInfo;
#[cfg(target_os = "linux")]
use super::dmabuf::DmabufHandle;
use crate::image::Picture;

/// per-monitor source pixels: CPU-side RGBA (shm) or a GPU-shared
/// handle imported into wgpu zero-copy. GPU variants are OS-specific --
/// today only Linux dmabuf, Windows would add `SharedTexture(_)`
pub enum OutputSource {
    Shm(Vec<u8>),
    #[cfg(target_os = "linux")]
    Dmabuf(DmabufHandle),
}

pub struct OutputCapture {
    /// capture buffer dimensions in physical pixels
    pub physical_size: (u32, u32),
    /// top-left of the monitor in compositor logical coords (from xdg-output)
    pub logical_origin: (i32, i32),
    /// monitor dimensions in compositor logical coords (from xdg-output)
    pub logical_size: (u32, u32),
    pub name: Option<String>,
    pub source: OutputSource,
    /// true if the underlying buffer is y-inverted relative to the
    /// compositor's logical orientation. shm captures flip CPU-side during
    /// decode so this stays false for them. set only on the dmabuf path,
    /// consumed by `upload_screenshots` which blits a flipped copy so
    /// downstream (stitch + picker) can treat the texture as natural
    pub y_invert: bool,
}

impl OutputCapture {
    pub fn from_shm_frame(info: &OutputInfo, frame: Picture) -> Self {
        Self {
            physical_size: (frame.width, frame.height),
            logical_origin: (info.logical_x, info.logical_y),
            logical_size: (info.logical_width as u32, info.logical_height as u32),
            name: info.name.clone(),
            source: OutputSource::Shm(frame.rgba),
            y_invert: false,
        }
    }

    /// linux-only because dmabufs are. windows backends would add a
    /// sibling `from_shared_texture` for their GPU-shared handles
    #[cfg(target_os = "linux")]
    pub(crate) fn from_dmabuf(info: &OutputInfo, handle: DmabufHandle, y_invert: bool) -> Self {
        Self {
            physical_size: (handle.width, handle.height),
            logical_origin: (info.logical_x, info.logical_y),
            logical_size: (info.logical_width as u32, info.logical_height as u32),
            name: info.name.clone(),
            source: OutputSource::Dmabuf(handle),
            y_invert,
        }
    }

    /// `Some(picture)` for shm-backed captures, `None` for dmabuf
    /// (no cheap GPU->CPU readback -- callers re-capture as shm).
    pub fn into_shm_picture(self) -> Option<Picture> {
        match self.source {
            OutputSource::Shm(rgba) => Some(Picture {
                rgba,
                width: self.physical_size.0,
                height: self.physical_size.1,
            }),
            #[cfg(target_os = "linux")]
            OutputSource::Dmabuf(_) => None,
        }
    }

    /// (x, y, width, height) in compositor logical coords.
    pub(crate) fn logical_rect(&self) -> (f64, f64, f64, f64) {
        (
            self.logical_origin.0 as f64,
            self.logical_origin.1 as f64,
            self.logical_size.0 as f64,
            self.logical_size.1 as f64,
        )
    }

    /// per-axis physical/logical ratio. x and y match for normal fractional
    /// scaling. both computed to stay correct under odd configs
    pub fn physical_per_logical(&self) -> (f64, f64) {
        (
            self.physical_size.0 as f64 / self.logical_size.0 as f64,
            self.physical_size.1 as f64 / self.logical_size.1 as f64,
        )
    }

    pub fn logical_intersects(&self, min_x: f64, min_y: f64, max_x: f64, max_y: f64) -> bool {
        let (cx, cy, cw, ch) = self.logical_rect();
        cx < max_x && cx + cw > min_x && cy < max_y && cy + ch > min_y
    }

    /// max physical/logical scale across placements -- the conversion
    /// factor between the physical max-scale space (what `-R` accepts,
    /// the saved PNG's units) and the compositor's logical space (what
    /// `-r` accepts, slurp's units). 1.0 for an empty slice
    pub fn global_scale(placements: &[Self]) -> f64 {
        placements
            .iter()
            .map(|p| p.physical_per_logical().0)
            .fold(1.0_f64, f64::max)
    }

    /// same shape as [`Self::global_scale`] but derived from `OutputInfo`
    /// (wl_output.Mode dimensions) so callers can compute the right
    /// scale *before* capture happens. returns `None` if any output is
    /// missing mode info -- callers fall back to capture-first behavior
    pub fn info_global_scale(infos: &[OutputInfo]) -> Option<f64> {
        let mut max = 1.0_f64;
        for i in infos {
            if i.physical_width == 0
                || i.physical_height == 0
                || i.logical_width <= 0
                || i.logical_height <= 0
            {
                return None;
            }
            let s = i.physical_width as f64 / i.logical_width as f64;
            if s > max {
                max = s;
            }
        }
        Some(max)
    }

    /// bounding box `(min_x, min_y, max_x, max_y)` over a slice of placements
    /// in compositor logical coords. `None` only if the slice is empty
    pub fn bounding_rect(placements: &[Self]) -> Option<(f64, f64, f64, f64)> {
        let mut iter = placements.iter();
        let first = iter.next()?;
        let (x, y, w, h) = first.logical_rect();
        let (mut min_x, mut min_y, mut max_x, mut max_y) = (x, y, x + w, y + h);
        for p in iter {
            let (x, y, w, h) = p.logical_rect();
            min_x = min_x.min(x);
            min_y = min_y.min(y);
            max_x = max_x.max(x + w);
            max_y = max_y.max(y + h);
        }
        Some((min_x, min_y, max_x, max_y))
    }

    /// shared test placement constructor. used by tests in this module and by
    /// `picker::geom` tests that need an OutputCapture without spinning up a
    /// real backend
    #[cfg(test)]
    pub(crate) fn for_test(origin_x: i32, origin_y: i32, w: u32, h: u32, scale: f64) -> Self {
        Self {
            physical_size: ((w as f64 * scale) as u32, (h as f64 * scale) as u32),
            logical_origin: (origin_x, origin_y),
            logical_size: (w, h),
            name: None,
            source: OutputSource::Shm(Vec::new()),
            y_invert: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounding_rect_empty_is_none() {
        let placements: Vec<OutputCapture> = vec![];
        assert_eq!(OutputCapture::bounding_rect(&placements), None);
    }

    #[test]
    fn bounding_rect_single_returns_that_rect() {
        let p = vec![OutputCapture::for_test(100, 200, 1920, 1080, 1.0)];
        assert_eq!(
            OutputCapture::bounding_rect(&p),
            Some((100.0, 200.0, 2020.0, 1280.0)),
        );
    }

    #[test]
    fn bounding_rect_side_by_side_monitors() {
        let p = vec![
            OutputCapture::for_test(0, 0, 1920, 1080, 1.0),
            OutputCapture::for_test(1920, 0, 1920, 1080, 1.0),
        ];
        assert_eq!(
            OutputCapture::bounding_rect(&p),
            Some((0.0, 0.0, 3840.0, 1080.0)),
        );
    }

    #[test]
    fn bounding_rect_overlapping_returns_union() {
        let p = vec![
            OutputCapture::for_test(0, 0, 1000, 1000, 1.0),
            OutputCapture::for_test(500, 500, 1000, 1000, 1.0),
        ];
        assert_eq!(
            OutputCapture::bounding_rect(&p),
            Some((0.0, 0.0, 1500.0, 1500.0)),
        );
    }

    #[test]
    fn global_scale_empty_is_one() {
        assert_eq!(OutputCapture::global_scale(&[]), 1.0);
    }

    #[test]
    fn global_scale_returns_max_x_axis_ratio() {
        let p = vec![
            OutputCapture::for_test(0, 0, 1920, 1080, 1.0),
            OutputCapture::for_test(1920, 0, 1920, 1080, 2.0),
        ];
        assert_eq!(OutputCapture::global_scale(&p), 2.0);
    }

    fn info_for_test(lx: i32, ly: i32, lw: i32, lh: i32, scale: f64) -> OutputInfo {
        OutputInfo {
            id: 0,
            name: None,
            logical_x: lx,
            logical_y: ly,
            logical_width: lw,
            logical_height: lh,
            physical_width: (lw as f64 * scale) as u32,
            physical_height: (lh as f64 * scale) as u32,
        }
    }

    #[test]
    fn info_global_scale_returns_max_when_present() {
        let infos = vec![
            info_for_test(0, 0, 1920, 1080, 1.0),
            info_for_test(1920, 0, 1920, 1080, 2.0),
        ];
        assert_eq!(OutputCapture::info_global_scale(&infos), Some(2.0));
    }

    #[test]
    fn info_global_scale_is_none_when_mode_missing() {
        // ensures the helper signals "fall back to capture-everything" when
        // the compositor hasn't told us the panel mode yet
        let mut infos = vec![info_for_test(0, 0, 1920, 1080, 1.0)];
        infos[0].physical_width = 0;
        assert_eq!(OutputCapture::info_global_scale(&infos), None);
    }

    #[test]
    fn logical_intersects_overlap_true() {
        let p = OutputCapture::for_test(0, 0, 1000, 1000, 1.0);
        assert!(p.logical_intersects(500.0, 500.0, 1500.0, 1500.0));
    }

    #[test]
    fn logical_intersects_disjoint_false() {
        let p = OutputCapture::for_test(0, 0, 1000, 1000, 1.0);
        assert!(!p.logical_intersects(2000.0, 2000.0, 3000.0, 3000.0));
    }

    #[test]
    fn logical_intersects_touching_edge_false() {
        // share a single edge at x=1000; zero-area intersection -> false
        let p = OutputCapture::for_test(0, 0, 1000, 1000, 1.0);
        assert!(!p.logical_intersects(1000.0, 0.0, 2000.0, 1000.0));
    }
}
