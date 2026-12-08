//! a [`FrameSource`] over a PipeWire node's dmabuf frames
//!
//! the route KWin's screencast and mutter's ScreenCast take. the stream
//! itself, its thread and negotiation, is [`PipewireStream`]. its sink
//! converts the newest frame while it's still dequeued and puts the result
//! in a one-frame slot that [`FrameSource::next_frame`] reads, replacing any
//! unread frame, so a reader running behind costs no memory
//!
//! dmabuf only, like the ext path: every format offered is one
//! [`import_to_wgpu`](yip_capture::import_to_wgpu) samples
//!
//! a producer may renegotiate the size mid-recording (a cast window
//! resizing). the encoder keeps the size it started at, so
//! [`FrameSource::next_frame`] rebuilds the converter to letterbox the new
//! size into it, the same as the wayland source

use std::sync::mpsc::RecvTimeoutError;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use anyhow::{Result, bail};

use super::FrameSource;
use yip_capture::BufferTransform;
use yip_capture::pipewire::{
  Frame, FrameSink, Negotiated, Offer, PipewireNode, PipewireStream, StreamEvent,
};
use yip_render::frames::FrameConverter;
use yip_render::gpu::Prewarmed;

/// the newest converted frame and the buffer for the next one
///
/// every buffer is at the encoder's size. three exist at most: the
/// converter's, the reader's and one here
#[derive(Default)]
struct Handoff {
  /// the newest converted frame nobody has read yet
  newest: Option<Vec<u8>>,
  /// the buffer the reader handed back
  spare: Option<Vec<u8>>,
}

impl Handoff {
  /// moves the frame in `converted` here and refills it with a free buffer
  ///
  /// an unread frame is overwritten. returns true when the slot was empty,
  /// which is when the reader needs a frame event
  fn publish(&mut self, converted: &mut Vec<u8>) -> bool {
    let notify = self.newest.is_none();
    let free = self
      .newest
      .take()
      .or_else(|| self.spare.take())
      .unwrap_or_else(|| vec![0u8; converted.len()]);
    self.newest = Some(std::mem::replace(converted, free));
    notify
  }

  /// swaps the newest frame into `rgba` and keeps the old buffer as spare
  fn take(&mut self, rgba: &mut Vec<u8>) {
    let frame = self
      .newest
      .take()
      .expect("each frame event follows a publish into an empty slot");
    self.spare = Some(std::mem::replace(rgba, frame));
  }
}

/// the sink that converts each frame and publishes it to `handoff`
fn converting_sink(mut conv: FrameConverter, handoff: Arc<Mutex<Handoff>>) -> FrameSink {
  Box::new(move |frame| {
    let Frame::Dmabuf(frame) = frame else {
      bail!("the producer sent a memory frame on a dmabuf stream");
    };
    conv.convert(frame)?;
    // every converter renders at the encoder's size, so any spare fits
    Ok(
      handoff
        .lock()
        .expect("handoff mutex")
        .publish(&mut conv.rgba),
    )
  })
}

pub(crate) struct PipewireFrameSource<'w> {
  stream: PipewireStream,
  handoff: Arc<Mutex<Handoff>>,
  /// rebuilds the converter when the size changes
  warmed: &'w Prewarmed,
  /// the source size the stream thread's converter was built for
  src: (u32, u32),
  /// the encoder's frame size, which every rebuilt converter letterboxes into
  ///
  /// set by [`PipewireFrameSource::start`]
  canvas: Option<(u32, u32)>,
  /// the newest frame
  ///
  /// it stays the last frame across a converter rebuild, so a resize shows
  /// no black frames
  rgba: Vec<u8>,
  /// the size at connect, which the first converter is built for
  pub width: u32,
  pub height: u32,
}

impl<'w> PipewireFrameSource<'w> {
  /// connects to `node` and negotiates a dmabuf format the `warmed` device
  /// imports, at most `fps` frames a second
  pub(crate) fn connect(node: PipewireNode, warmed: &'w Prewarmed, fps: u32) -> Result<Self> {
    let query = yip_render::gpu::dmabuf_modifier_query(warmed);
    let stream = PipewireStream::connect(node, Offer::Dmabuf(&query), fps)?;
    let Negotiated { width, height, .. } = stream.format;
    Ok(Self {
      stream,
      handoff: Arc::default(),
      warmed,
      src: (width, height),
      canvas: None,
      rgba: Vec::new(),
      width,
      height,
    })
  }

  /// hands over the converter and lets frames flow
  ///
  /// the converter is built for the size at connect
  pub(crate) fn start(&mut self, conv: FrameConverter) -> Result<()> {
    self.rgba = vec![0u8; conv.rgba.len()];
    self.canvas = Some(conv.size());
    self
      .stream
      .start(converting_sink(conv, Arc::clone(&self.handoff)), self.src)
  }

  /// rebuilds the converter when the producer renegotiated a new size
  ///
  /// the new size letterboxes into the encoder's, and the stream thread
  /// converts the frame it held back for it as soon as it arrives
  fn refit(&mut self, format: Negotiated) -> Result<()> {
    let size = (format.width, format.height);
    if size == self.src {
      return Ok(());
    }
    let canvas = self.canvas.expect("frames flow only after start");
    // debug, since a resizing cast window renegotiates every animation frame
    tracing::debug!(
      width = size.0,
      height = size.1,
      "source resized, letterboxing into the original canvas",
    );
    let conv = FrameConverter::new_fit(self.warmed, size, BufferTransform::Normal, canvas);
    self
      .stream
      .replace_sink(converting_sink(conv, Arc::clone(&self.handoff)), size)?;
    self.src = size;
    Ok(())
  }
}

impl FrameSource for PipewireFrameSource<'_> {
  fn next_frame(&mut self, deadline: Instant) -> Result<bool> {
    let mut fresh = false;
    loop {
      let events = self.stream.events();
      // after one frame only what's already queued gets read, so a format
      // change queued behind it applies now. an expired deadline still gets
      // one non-blocking pass
      let event = if fresh {
        match events.try_recv() {
          Ok(event) => event,
          // a disconnect shows up on the next call, after this frame
          Err(_) => return Ok(true),
        }
      } else {
        match events.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
          Ok(event) => event,
          Err(RecvTimeoutError::Timeout) => return Ok(false),
          Err(RecvTimeoutError::Disconnected) => bail!("the PipeWire video thread stopped"),
        }
      };
      match event {
        StreamEvent::Frame => {
          self
            .handoff
            .lock()
            .expect("handoff mutex")
            .take(&mut self.rgba);
          fresh = true;
        }
        StreamEvent::Format(format) => self.refit(format)?,
        StreamEvent::Failed(e) => bail!("{e}"),
      }
    }
  }

  fn rgba(&self) -> &[u8] {
    &self.rgba
  }
}

#[cfg(test)]
mod tests {
  use super::Handoff;

  #[test]
  fn handoff_holds_three_buffers_whatever_the_reader_does() {
    let mut handoff = Handoff::default();
    let mut converted = vec![0u8; 4];
    let mut reader = vec![0u8; 4];
    let mut notices = 0;
    // a reader that stalls for a while, then reads every few frames
    for i in 0..1000u32 {
      converted.fill(u8::try_from(i % 256).expect("below 256"));
      if handoff.publish(&mut converted) {
        notices += 1;
      }
      let held = usize::from(handoff.newest.is_some()) + usize::from(handoff.spare.is_some());
      assert!(held <= 1, "slot and spare hold {held} buffers at frame {i}");
      if i > 500 && i % 7 == 0 {
        handoff.take(&mut reader);
        // the reader gets the newest frame, not the oldest unread one
        assert_eq!(reader[0], u8::try_from(i % 256).expect("below 256"));
      }
    }
    // one notice per read plus the first, never one per frame
    assert_eq!(notices, 1 + (501..1000).filter(|i| i % 7 == 0).count());
  }
}
