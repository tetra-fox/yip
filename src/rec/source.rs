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
    use crate::capture::wayland::stream::OutputStream;
    use crate::rec::frames::FrameConverter;

    /// the wayland pair: a continuous dmabuf stream and the gpu
    /// converter reading it. arming the other buffer before converting
    /// lets the compositor's next copy overlap the conversion
    pub struct WaylandFrameSource<'cap> {
        pub stream: OutputStream<'cap>,
        pub conv: FrameConverter,
    }

    impl FrameSource for WaylandFrameSource<'_> {
        fn pump(&mut self, deadline: Instant) -> Result<u32> {
            let mut converted = 0;
            while let Some(i) = self.stream.wait_ready(deadline)? {
                self.stream.arm(1 - i)?;
                self.conv.convert(i, self.stream.y_invert())?;
                converted += 1;
            }
            Ok(converted)
        }

        fn rgba(&self) -> &[u8] {
            &self.conv.rgba
        }
    }
}
