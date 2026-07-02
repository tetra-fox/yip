//! captured-frame output type, shared between backends and the picker.
//! lives here so the `Capturer` trait can name its own return type
//! without depending on the picker

use super::OutputInfo;
#[cfg(target_os = "linux")]
use super::dmabuf::DmabufHandle;
use crate::image::Picture;

/// per-monitor source pixels: CPU-side RGBA (shm) or a GPU-shared handle
/// imported into wgpu zero-copy. GPU variants are OS-specific (Linux
/// dmabuf today)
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
    /// decode, so this is only set on the dmabuf path. `upload_screenshots`
    /// blits a flipped copy so downstream code sees a naturally-oriented
    /// texture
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

    /// linux-only because dmabufs are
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

    /// toplevel frames carry no compositor logical geometry; place them
    /// at the origin with logical == physical so a stitch over
    /// (0,0)..(w,h) reads the buffer back pixel for pixel
    pub(crate) fn from_toplevel_frame(frame: Picture) -> Self {
        Self {
            physical_size: (frame.width, frame.height),
            logical_origin: (0, 0),
            logical_size: (frame.width, frame.height),
            name: None,
            source: OutputSource::Shm(frame.rgba),
            y_invert: false,
        }
    }

    /// like [`Self::from_toplevel_frame`] for the dmabuf path. `y_invert`
    /// comes from the frame's flags/transform and is undone by the gpu
    /// blit at upload
    #[cfg(target_os = "linux")]
    pub(crate) const fn from_toplevel_dmabuf(handle: DmabufHandle, y_invert: bool) -> Self {
        Self {
            physical_size: (handle.width, handle.height),
            logical_origin: (0, 0),
            logical_size: (handle.width, handle.height),
            name: None,
            source: OutputSource::Dmabuf(handle),
            y_invert,
        }
    }

    /// take the CPU-side rgba out of an shm capture as a [`Picture`]. only
    /// valid on the shm path: the single-output fast path requests
    /// [`super::OutputDelivery::Cpu`], so its captures are always `Shm`.
    /// the dmabuf variant has no CPU pixels to hand back (they live on the
    /// gpu until a stitch reads them), so it's a bug to call this there
    pub(crate) fn into_shm_picture(self) -> Picture {
        match self.source {
            OutputSource::Shm(rgba) => Picture {
                rgba,
                width: self.physical_size.0,
                height: self.physical_size.1,
            },
            #[cfg(target_os = "linux")]
            OutputSource::Dmabuf(_) => {
                unreachable!("into_shm_picture called on a dmabuf capture")
            }
        }
    }

    /// (x, y, width, height) in compositor logical coords
    pub(crate) const fn logical_rect(&self) -> (f64, f64, f64, f64) {
        (
            self.logical_origin.0 as f64,
            self.logical_origin.1 as f64,
            self.logical_size.0 as f64,
            self.logical_size.1 as f64,
        )
    }

    /// per-axis physical/logical ratio. x and y match under uniform
    /// scaling; both are computed to stay correct if they ever diverge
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

    /// max physical/logical scale across placements: the conversion factor
    /// between the physical max-scale space (`-R`, the PNG's units) and the
    /// logical space (`-r`, slurp's units). 1.0 for an empty slice
    pub fn global_scale(placements: &[Self]) -> f64 {
        placements
            .iter()
            .map(|p| p.physical_per_logical().0)
            .fold(1.0_f64, f64::max)
    }

    /// like [`Self::global_scale`] but derived from `OutputInfo`
    /// (wl_output.Mode dimensions), so callers can compute the scale
    /// before capture. `None` if any output is missing mode info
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

    /// test placement constructor, for this module's tests and
    /// `picker::geom`'s, which need an OutputCapture without a real backend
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
    fn bounding_rect_single_returns_that_rect() {
        // pins that the fold seeds from the first element's rect, not
        // (0, 0); seeding from origin would include it on offset displays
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
    fn global_scale_returns_max_x_axis_ratio() {
        let p = vec![
            OutputCapture::for_test(0, 0, 1920, 1080, 1.0),
            OutputCapture::for_test(1920, 0, 1920, 1080, 2.0),
        ];
        assert_eq!(OutputCapture::global_scale(&p), 2.0);
    }

    #[test]
    fn logical_intersects_touching_edge_false() {
        // share a single edge at x=1000; zero-area intersection -> false.
        // off-by-one here would include the neighbouring monitor in
        // single-output fast-path detection
        let p = OutputCapture::for_test(0, 0, 1000, 1000, 1.0);
        assert!(!p.logical_intersects(1000.0, 0.0, 2000.0, 1000.0));
    }
}
