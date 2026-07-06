//! the frame seam between a platform's capture machinery and the
//! platform-neutral recording loop. the loop only ever needs one
//! thing: "pump capture until this deadline and let me read the
//! newest frame as tightly packed rgba". everything behind that --
//! dmabuf streams, gpu conversion, y-flips, crops -- is the
//! platform's business.
//!
//! one impl per platform: wayland (ext-image-copy-capture stream +
//! wgpu convert) today; a windows impl (Windows.Graphics.Capture +
//! d3d readback) slots in beside it

use std::time::Instant;

use anyhow::Result;

pub trait FrameSource {
    /// wait up to `deadline` for the next frame. on one arriving, convert it
    /// (readable via [`Self::rgba`]) and return Ok(true); on the deadline with
    /// none, return Ok(false). the capture producer calls this in a tight
    /// loop, so it returns as soon as one frame is ready rather than draining
    /// to the deadline
    fn next_frame(&mut self, deadline: Instant) -> Result<bool>;

    /// the newest converted frame, tightly packed rgba at the dimensions the
    /// encoder was opened with. all zeros until the first `next_frame` returns
    /// true
    fn rgba(&self) -> &[u8];
}

#[cfg(target_os = "linux")]
pub use wayland::WaylandFrameSource;

#[cfg(target_os = "linux")]
mod wayland {
    use super::{FrameSource, Instant, Result};
    use crate::capture::wayland::stream::{OutputStream, WaitOutcome};
    use crate::gpu::Prewarmed;
    use crate::rec::frames::FrameConverter;

    /// the wayland pair: a continuous dmabuf stream and the gpu
    /// converter reading it. arming the other buffer before converting
    /// lets the compositor's next copy overlap the conversion.
    ///
    /// a source resize (recorded window toggled floating, user resized
    /// it) renegotiates the stream's buffers and rebuilds the converter
    /// to letterbox the new size into the fixed encoder dimensions; the
    /// loop above never notices
    pub struct WaylandFrameSource<'cap> {
        pub stream: OutputStream<'cap>,
        pub conv: FrameConverter,
        pub warmed: &'cap Prewarmed,
        /// the encoder's fixed dimensions, the letterbox target after
        /// any resize
        pub target: (u32, u32),
    }

    impl FrameSource for WaylandFrameSource<'_> {
        fn next_frame(&mut self, deadline: Instant) -> Result<bool> {
            match self.stream.wait_ready(deadline)? {
                WaitOutcome::Ready(i) => {
                    self.stream.arm(1 - i)?;
                    self.conv.convert(i, self.stream.y_invert())?;
                    Ok(true)
                }
                WaitOutcome::Deadline => Ok(false),
                WaitOutcome::Resized => {
                    let handles = self.stream.renegotiate()?;
                    tracing::info!(
                        width = self.stream.width,
                        height = self.stream.height,
                        "source resized; letterboxing into the original canvas",
                    );
                    let mut conv = FrameConverter::new_fit(
                        self.warmed,
                        handles,
                        (self.stream.width, self.stream.height),
                        self.target,
                    );
                    // carry the last real frame across the rebuild (the target
                    // never changes size): resize animations renegotiate every
                    // animation frame, and without this each rebuild would
                    // flash black until its first convert lands
                    std::mem::swap(&mut conv.rgba, &mut self.conv.rgba);
                    self.conv = conv;
                    self.stream.arm(0)?;
                    // no frame this call; the next one captures at the new size
                    Ok(false)
                }
            }
        }

        fn rgba(&self) -> &[u8] {
            &self.conv.rgba
        }
    }
}

// the windows source is the DDA duplication stream itself: it already keeps
// the duplication alive and reuses its rgba buffer, so it satisfies the seam
// with no wrapper. the impl lives here (not in the capture layer) so the
// dependency direction stays rec -> capture
#[cfg(windows)]
impl FrameSource for crate::capture::windows::DuplicationStream {
    fn next_frame(&mut self, deadline: Instant) -> Result<bool> {
        crate::capture::windows::DuplicationStream::next_frame(self, deadline)
    }

    fn rgba(&self) -> &[u8] {
        crate::capture::windows::DuplicationStream::rgba(self)
    }
}
