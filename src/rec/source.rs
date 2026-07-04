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
    /// pump the platform capture until `deadline`, converting every
    /// frame that completes. returns how many arrived; the newest one
    /// is readable via [`Self::rgba`]
    fn pump(&mut self, deadline: Instant) -> Result<u32>;

    /// the newest converted frame, tightly packed rgba at the
    /// dimensions the encoder was opened with. all zeros until the
    /// first pump that returns nonzero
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
        fn pump(&mut self, deadline: Instant) -> Result<u32> {
            let mut converted = 0;
            loop {
                match self.stream.wait_ready(deadline)? {
                    WaitOutcome::Ready(i) => {
                        self.stream.arm(1 - i)?;
                        self.conv.convert(i, self.stream.y_invert())?;
                        converted += 1;
                    }
                    WaitOutcome::Deadline => return Ok(converted),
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
                        // carry the last real frame across the rebuild (the
                        // target never changes size): resize animations
                        // renegotiate every animation frame, and without
                        // this each rebuild would flash black until its
                        // first convert lands
                        std::mem::swap(&mut conv.rgba, &mut self.conv.rgba);
                        self.conv = conv;
                        self.stream.arm(0)?;
                    }
                }
            }
        }

        fn rgba(&self) -> &[u8] {
            &self.conv.rgba
        }
    }
}
