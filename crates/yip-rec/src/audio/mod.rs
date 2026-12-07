//! desktop-audio capture for `--audio`, behind a per-platform backend.
//! the portable contract: interleaved f32 stereo at [`RATE`], delivered
//! in capture-order [`AudioChunk`]s over an mpsc channel by whatever thread
//! the backend runs, until [`AudioCapture`] stops it. each chunk is stamped
//! the moment the backend receives it, so the recording can place it on the
//! video's clock however late it gets forwarded. a backend whose stream
//! fails mid-recording drops its sender, so the receiver disconnects before
//! [`AudioCapture::stop`]. backends that get a
//! different device format (WASAPI loopback hands over the device mix
//! format) convert before sending; the encoder side never resamples

use std::sync::mpsc::Receiver;
use std::time::Instant;

use anyhow::Result;

#[cfg(target_os = "linux")]
mod pipewire;

pub(crate) const RATE: u32 = 48_000;
pub(crate) const CHANNELS: u32 = 2;

/// one delivery from the backend
pub(crate) struct AudioChunk {
  /// when the backend received the chunk. its last frame was captured just
  /// before, so the chunk covers its own length back from here
  pub received: Instant,
  /// interleaved f32 stereo at [`RATE`]
  pub samples: Vec<f32>,
}

/// backend lifecycle handle. the sample path doesn't go through the
/// trait: every backend pushes into the channel it was given at start
pub(crate) trait AudioBackend {
  /// end the capture stream and release the backend's thread. chunks
  /// already sent stay readable on the receiver
  fn stop(&mut self);
}

/// a running desktop-audio capture: the receiving end of the sample
/// channel plus the backend keeping it fed. dropping stops the backend
pub(crate) struct AudioCapture {
  /// capture-order chunks
  pub rx: Receiver<AudioChunk>,
  backend: Box<dyn AudioBackend>,
}

impl AudioCapture {
  /// capture what the user hears (the default output's monitor).
  /// blocks until the backend is streaming so a broken audio stack
  /// fails the recording up front instead of producing a silent track
  pub(crate) fn desktop() -> Result<Self> {
    let (tx, rx) = std::sync::mpsc::channel::<AudioChunk>();
    #[cfg(target_os = "linux")]
    {
      let backend = pipewire::start(tx)?;
      Ok(Self { rx, backend })
    }
    #[cfg(not(target_os = "linux"))]
    {
      let _ = tx;
      let _ = &rx;
      anyhow::bail!("--audio is not implemented on this platform yet");
    }
  }

  /// a capture fed by the test holding the other end of `rx`
  #[cfg(test)]
  pub(crate) fn from_channel(rx: Receiver<AudioChunk>) -> Self {
    struct Detached;
    impl AudioBackend for Detached {
      fn stop(&mut self) {}
    }
    Self {
      rx,
      backend: Box::new(Detached),
    }
  }

  /// stop capturing and wait for the backend thread. the receiver
  /// keeps whatever chunks were already queued; the caller drains
  /// them before finishing the encoder
  pub(crate) fn stop(&mut self) {
    self.backend.stop();
  }
}

impl Drop for AudioCapture {
  fn drop(&mut self) {
    self.backend.stop();
  }
}
