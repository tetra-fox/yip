//! the frame seam between a platform's capture and the recording loop
//!
//! the loop waits up to a deadline for a frame and reads the newest as
//! tightly packed rgba. the platform handles everything behind that: dmabuf
//! streams, gpu conversion, undoing a rotated or mirrored source, crops
//!
//! on linux, two impls: the wayland one (ext-image-copy-capture stream and
//! wgpu convert) and a PipeWire node's dmabuf frames, which is how KWin and
//! GNOME record (`source/pipewire.rs`). the windows impl (desktop duplication and
//! d3d readback) sits at the bottom of this file

use std::time::Instant;

use anyhow::Result;

pub(crate) trait FrameSource {
  /// waits up to `deadline` for the next converted frame
  ///
  /// true once a frame is readable through [`Self::rgba`], false on the
  /// deadline with none. the capture producer calls this in a tight loop, so
  /// it returns as soon as one frame is ready
  fn next_frame(&mut self, deadline: Instant) -> Result<bool>;

  /// the newest converted frame, tightly packed rgba
  ///
  /// at the dimensions the encoder was opened with. all zeros until the
  /// first `next_frame` returns true
  fn rgba(&self) -> &[u8];
}

#[cfg(target_os = "linux")]
mod pipewire;
#[cfg(target_os = "linux")]
pub(crate) use pipewire::PipewireFrameSource;
#[cfg(target_os = "linux")]
pub(crate) use wayland::WaylandFrameSource;

#[cfg(target_os = "linux")]
mod wayland {
  use super::{FrameSource, Instant, Result};
  use yip_capture::stream::{OutputStream, STREAM_BUFFERS, WaitOutcome};
  use yip_capture::{BufferTransform, DmabufHandle};
  use yip_render::frames::FrameConverter;
  use yip_render::gpu::Prewarmed;

  /// a continuous dmabuf stream and the gpu converter reading it
  ///
  /// arming the other buffer before converting lets the compositor's next
  /// copy overlap the conversion
  ///
  /// a source resize (recorded window toggled floating, user resized
  /// it) renegotiates the stream's buffers, and a frame with a new
  /// transform (output rotated mid-recording) keeps them. both rebuild
  /// the converter to letterbox the new on-screen size into the fixed
  /// encoder dimensions. the loop above never notices
  pub(crate) struct WaylandFrameSource<'cap> {
    pub stream: OutputStream<'cap>,
    /// import descriptions for the stream's buffer pair, in arm-index order
    ///
    /// each convert imports a dup of the ready one
    pub handles: [DmabufHandle; STREAM_BUFFERS],
    pub conv: FrameConverter,
    pub warmed: &'cap Prewarmed,
    /// the buffer holding the frame captured at open
    ///
    /// cleared once the first `next_frame` hands it out
    pub first_frame: Option<usize>,
  }

  impl FrameSource for WaylandFrameSource<'_> {
    fn next_frame(&mut self, deadline: Instant) -> Result<bool> {
      // the protocol lets the compositor hold every capture after the
      // session's first until the source changes, so a static source would
      // record nothing without the frame taken at open
      let outcome = self.stream.wait_ready(deadline)?;
      // the protocol lets the compositor hold every capture after the
      // session's first until the source changes, so a static source would
      // record nothing without the frame taken at open. that frame predates
      // the countdown, so it only goes out when no newer one arrived
      if let Some(i) = self.first_frame.take()
        && matches!(outcome, WaitOutcome::Deadline)
      {
        self.conv.convert(self.handles[i].try_clone()?)?;
        return Ok(true);
      }
      match outcome {
        WaitOutcome::Ready(i) => {
          tracing::trace!(buffer = i, "stream frame ready");
          // the ready frame's transform, read before arming the next one
          let transform = self.stream.transform();
          self.stream.arm(1 - i)?;
          if transform != self.conv.transform() {
            tracing::info!(
              ?transform,
              "source transform changed, letterboxing into the original canvas"
            );
            self.refit(transform);
          }
          self.conv.convert(self.handles[i].try_clone()?)?;
          Ok(true)
        }
        WaitOutcome::Deadline => {
          tracing::trace!("no stream frame before the deadline");
          Ok(false)
        }
        WaitOutcome::Resized => {
          self.handles = self.stream.renegotiate()?;
          // debug, since a resize animation renegotiates every animation frame
          tracing::debug!(
            width = self.stream.width,
            height = self.stream.height,
            "source resized, letterboxing into the original canvas",
          );
          self.refit(self.stream.transform());
          self.stream.arm(0)?;
          // no frame this call. the next one captures at the new size
          Ok(false)
        }
      }
    }

    fn rgba(&self) -> &[u8] {
      &self.conv.rgba
    }
  }

  impl WaylandFrameSource<'_> {
    /// rebuilds the converter for the current buffer turned by `transform`
    ///
    /// letterboxes the whole source into the encoder's fixed size
    fn refit(&mut self, transform: BufferTransform) {
      let mut conv = FrameConverter::new_fit(
        self.warmed,
        (self.stream.width, self.stream.height),
        transform,
        self.conv.size(),
      );
      // carry the last real frame across the rebuild (the target never
      // changes size): resize animations renegotiate every animation frame,
      // and without this each rebuild would flash black until its first
      // convert lands
      std::mem::swap(&mut conv.rgba, &mut self.conv.rgba);
      self.conv = conv;
    }
  }
}

// the windows source is the DDA duplication stream itself: it already keeps
// the duplication alive and reuses its rgba buffer, so it satisfies the seam
// with no wrapper. the impl lives here (not in the capture layer) so the
// dependency direction stays rec -> capture
#[cfg(windows)]
impl FrameSource for yip_capture::stream::DuplicationStream {
  fn next_frame(&mut self, deadline: Instant) -> Result<bool> {
    Self::next_frame(self, deadline)
  }

  fn rgba(&self) -> &[u8] {
    Self::rgba(self)
  }
}
