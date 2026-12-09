//! H.265 encoder and MP4 muxer
//!
//! one probe table holds the per-vendor differences (nvenc, software x265).
//! each row names the codec and the pixel format its frames arrive in, so a
//! vendor whose encoder takes cpu frames is one new row
//!
//! every encoder is fed cpu frames: RGBA in, sws-converted to the codec's
//! format, and nvenc uploads them itself. vaapi has no row because
//! hevc_vaapi takes only hardware frames, which needs an hw device and
//! frames context per encoder

use std::path::Path;
use std::sync::Once;

use anyhow::{Context, Result, anyhow, bail};
use ffmpeg_the_third as ff;

use super::EncoderChoice;

/// one row of the probe table
///
/// order in [`CANDIDATES`] is the auto-probe preference: nvenc first, then
/// x265 as the software fallback
struct Candidate {
  choice: EncoderChoice,
  codec: &'static str,
  /// the format frames must arrive in for this codec's cpu-frame input
  pix_fmt: ff::format::Pixel,
}

const CANDIDATES: &[Candidate] = &[
  Candidate {
    choice: EncoderChoice::Nvenc,
    // nvenc accepts packed RGBA and converts on the gpu, which
    // removes the single-threaded 4k swscale (~19 ms/frame) from the
    // path entirely
    codec: "hevc_nvenc",
    pix_fmt: ff::format::Pixel::RGBA,
  },
  Candidate {
    choice: EncoderChoice::Software,
    codec: "libx265",
    pix_fmt: ff::format::Pixel::YUV420P,
  },
];

/// open options per codec
///
/// x265 gets the fast preset (screen content, latency over size, same
/// reasoning as PNG's fast level) and logs only errors. nvenc keeps its
/// defaults
fn codec_options(codec: &'static str) -> ff::Dictionary {
  let mut opts = ff::Dictionary::new();
  if codec == "libx265" {
    opts.set("preset", "fast");
    opts.set("x265-params", "log-level=error");
  }
  opts
}

fn init_ffmpeg() {
  static INIT: Once = Once::new();
  INIT.call_once(|| {
    ff::init().expect("ffmpeg initializes");
    // ffmpeg prints only errors. codec failures reach callers as Result values
    ff::log::set_level(ff::log::Level::Error);
  });
}

/// opens a codec on its own and sends it one zeroed frame
///
/// a listed codec can still fail to open (nvenc lists without an nvidia
/// gpu), and the probe frame catches codecs that open but reject the first
/// encode
fn probe(c: &Candidate, width: u32, height: u32, fps: u32) -> Result<()> {
  let codec =
    ff::encoder::find_by_name(c.codec).ok_or_else(|| anyhow!("not in this ffmpeg build"))?;
  let mut enc = ff::codec::Context::new_with_codec(codec)
    .encoder()
    .video()?;
  enc.set_width(width);
  enc.set_height(height);
  enc.set_format(c.pix_fmt);
  enc.set_time_base(ff::Rational(1, fps as i32));
  enc.set_frame_rate(Some(ff::Rational(fps as i32, 1)));
  let mut opened = enc
    .open_with(codec_options(c.codec))
    .context("opening the codec")?;
  let mut frame = ff::frame::Video::new(c.pix_fmt, width, height);
  // av_frame_get_buffer leaves the planes uninitialized
  for plane in 0..frame.planes() {
    frame.data_mut(plane).fill(0);
  }
  frame.set_pts(Some(0));
  opened
    .send_frame(&frame)
    .context("encoding a probe frame")?;
  // no drain: the probe context drops here and the real encoder opens
  // fresh, so the probe frame never reaches the output
  Ok(())
}

/// returns the first candidate whose probe passes
///
/// auto probes every [`CANDIDATES`] row in order, an explicit choice probes
/// only its own row
fn select(choice: EncoderChoice, width: u32, height: u32, fps: u32) -> Result<&'static Candidate> {
  init_ffmpeg();
  // a failed probe (nvenc without nvidia) would print its error to stderr
  ff::log::set_level(ff::log::Level::Quiet);
  let result = select_inner(choice, width, height, fps);
  ff::log::set_level(ff::log::Level::Error);
  result
}

#[tracing::instrument(
  level = "debug",
  name = "encoder_probe",
  skip_all,
  fields(?choice, width = width, height = height, fps = fps)
)]
fn select_inner(
  choice: EncoderChoice,
  width: u32,
  height: u32,
  fps: u32,
) -> Result<&'static Candidate> {
  let candidates: Vec<&'static Candidate> = match choice {
    EncoderChoice::Auto => CANDIDATES.iter().collect(),
    _ => CANDIDATES.iter().filter(|c| c.choice == choice).collect(),
  };
  let mut failures: Vec<String> = Vec::new();
  for c in candidates {
    match probe(c, width, height, fps) {
      Ok(()) => {
        tracing::debug!(codec = c.codec, pix_fmt = ?c.pix_fmt, "encoder selected");
        if choice == EncoderChoice::Auto && c.choice == EncoderChoice::Software {
          // x265 burns cpu, so a missing hardware encoder is made visible
          eprintln!("yip: hardware encoders unavailable, using software x265");
        }
        return Ok(c);
      }
      Err(e) => {
        tracing::debug!(
          codec = c.codec,
          error = format!("{e:#}"),
          "encoder probe failed"
        );
        failures.push(format!("{}: {e:#}", c.codec));
      }
    }
  }
  bail!("no encoder available: {}", failures.join("; "));
}

/// returns the codec `choice` resolves to, probed at 1920x1080
///
/// [`open`] probes again at the real size
pub(crate) fn pick(choice: EncoderChoice, fps: u32) -> Result<&'static str> {
  select(choice, 1920, 1080, fps).map(|c| c.codec)
}

/// the AAC side of the muxer when `--audio` is on
///
/// samples accumulate interleaved until a full aac frame (1024 samples) is
/// ready, then encode with a sample-counted PTS: audio time is sample count
/// over rate, independent of the video frame counter. the session places
/// the first sample against the instant video frame 0 stands for
struct AudioTrack {
  enc: ff::encoder::Audio,
  stream_index: usize,
  time_base: ff::Rational,
  frame_size: usize,
  /// interleaved stereo staging until a full frame is available
  buf: Vec<f32>,
  /// samples sent so far = the next frame's pts
  pts: i64,
}

/// an open H.265 encoder and MP4 muxer
///
/// one CFR video stream with PTS from the frame counter, plus an optional
/// AAC track
pub(crate) struct Encoder {
  octx: ff::format::context::Output,
  enc: ff::encoder::Video,
  /// reused conversion target in the codec's pixel format
  ///
  /// when the codec takes RGBA directly this is also the frame rgba lands in
  dst_frame: ff::frame::Video,
  /// reused RGBA frame the converter reads from
  ///
  /// unused when the codec takes RGBA directly
  src_frame: ff::frame::Video,
  /// the RGBA converter
  ///
  /// `None` when the codec takes RGBA and needs no conversion
  sws: Option<ff::software::scaling::Context>,
  /// encoder time base, 1/fps
  ///
  /// packets rescale from this to the stream's own base
  in_time_base: ff::Rational,
  frame_index: i64,
  audio: Option<AudioTrack>,
  /// resolved codec name, for the caller's messaging
  pub codec: &'static str,
}

/// opens the encoder for `choice` and writes the MP4 header to `path`
///
/// `-` streams a fragmented MP4 to stdout. when nothing opens, the error
/// lists every probe failure
#[tracing::instrument(level = "debug", name = "encoder_open", skip_all, fields(audio = audio))]
pub(crate) fn open(
  choice: EncoderChoice,
  path: &Path,
  width: u32,
  height: u32,
  fps: u32,
  audio: bool,
) -> Result<Encoder> {
  if !width.is_multiple_of(2) || !height.is_multiple_of(2) {
    // 4:2:0 chroma halves both axes. odd dims are the caller's bug
    // (the picker and region validation force even sizes)
    bail!("encoder dimensions must be even, got {width}x{height}");
  }

  let c = select(choice, width, height, fps)?;

  let stdout_sentinel = path.as_os_str() == yip_render::output::STDOUT_SENTINEL;
  let mut octx = if stdout_sentinel {
    ff::format::output_as("pipe:1", "mp4").context("opening stdout as mp4")?
  } else {
    // force the mp4 muxer instead of letting ffmpeg guess from the
    // extension: extensionless paths would fail the guess entirely
    ff::format::output_as(path, "mp4").with_context(|| format!("creating {}", path.display()))?
  };

  let codec = ff::encoder::find_by_name(c.codec).expect("probe found this codec");
  let mut enc = ff::codec::Context::new_with_codec(codec)
    .encoder()
    .video()?;
  enc.set_width(width);
  enc.set_height(height);
  enc.set_format(c.pix_fmt);
  let in_time_base = ff::Rational(1, fps as i32);
  enc.set_time_base(in_time_base);
  enc.set_frame_rate(Some(ff::Rational(fps as i32, 1)));
  // a keyframe every 2 seconds keeps seeking usable without hurting
  // screen-content bitrate much
  let gop = fps * 2;
  enc.set_gop(gop);
  if octx
    .format()
    .flags()
    .contains(ff::format::Flags::GLOBAL_HEADER)
  {
    enc.set_flags(ff::codec::Flags::GLOBAL_HEADER);
  }
  let opened = enc
    .open_with(codec_options(c.codec))
    .with_context(|| format!("opening {}", c.codec))?;

  let mut stream = octx.add_stream(codec)?;
  stream.set_parameters(ff::codec::Parameters::from(&opened));
  stream.set_time_base(in_time_base);

  let audio = if audio {
    Some(open_audio_track(&mut octx)?)
  } else {
    None
  };

  if stdout_sentinel {
    // stdout isn't seekable, so mp4's end-written moov can't work.
    // fragmented mp4 keeps the pipe playable
    let mut mux_opts = ff::Dictionary::new();
    mux_opts.set("movflags", "+frag_keyframe+empty_moov");
    octx
      .write_header_with(mux_opts)
      .context("writing mp4 header to stdout")?;
  } else {
    octx.write_header().context("writing mp4 header")?;
  }

  let sws = if c.pix_fmt == ff::format::Pixel::RGBA {
    None
  } else {
    Some(
      ff::software::scaling::Context::get(
        ff::format::Pixel::RGBA,
        width,
        height,
        c.pix_fmt,
        width,
        height,
        // same-size conversion: the flag only picks the
        // colorspace path
        ff::software::scaling::Flags::BILINEAR,
      )
      .context("creating RGBA color converter")?,
    )
  };
  tracing::debug!(
    codec = c.codec,
    pix_fmt = ?c.pix_fmt,
    gop,
    convert = sws.is_some(),
    fragmented = stdout_sentinel,
    "encoder opened"
  );

  Ok(Encoder {
    octx,
    enc: opened,
    dst_frame: ff::frame::Video::new(c.pix_fmt, width, height),
    src_frame: ff::frame::Video::new(ff::format::Pixel::RGBA, width, height),
    sws,
    in_time_base,
    frame_index: 0,
    audio,
    codec: c.codec,
  })
}

/// adds the AAC encoder and its stream to the muxer
///
/// ffmpeg's built-in aac encoder is in every build, takes planar f32, and
/// fixes the frame size at 1024 samples
fn open_audio_track(octx: &mut ff::format::context::Output) -> Result<AudioTrack> {
  let codec = ff::encoder::find(ff::codec::Id::AAC).context("ffmpeg has no aac encoder")?;
  let mut enc = ff::codec::Context::new_with_codec(codec)
    .encoder()
    .audio()?;
  let time_base = ff::Rational(1, crate::audio::RATE as i32);
  enc.set_rate(crate::audio::RATE as i32);
  enc.set_format(ff::format::Sample::F32(ff::format::sample::Type::Planar));
  enc.set_ch_layout(ff::ChannelLayout::STEREO);
  enc.set_bit_rate(160_000);
  enc.set_time_base(time_base);
  if octx
    .format()
    .flags()
    .contains(ff::format::Flags::GLOBAL_HEADER)
  {
    enc.set_flags(ff::codec::Flags::GLOBAL_HEADER);
  }
  let opened = enc.open().context("opening the aac encoder")?;
  let mut stream = octx.add_stream(codec)?;
  stream.set_parameters(ff::codec::Parameters::from(&opened));
  stream.set_time_base(time_base);
  let stream_index = stream.index();
  let frame_size = opened.frame_size() as usize;
  tracing::debug!(
    rate = crate::audio::RATE,
    channels = crate::audio::CHANNELS,
    frame_size,
    "aac track opened"
  );
  Ok(AudioTrack {
    enc: opened,
    stream_index,
    time_base,
    frame_size,
    buf: Vec::new(),
    pts: 0,
  })
}

impl Encoder {
  pub(crate) const fn frames_pushed(&self) -> i64 {
    self.frame_index
  }

  /// encodes one tightly packed RGBA frame, width*height*4 bytes
  ///
  /// PTS comes from the frame counter, so the caller paces the stream by
  /// repeating a frame when no new one arrived
  pub(crate) fn push_rgba(&mut self, rgba: &[u8]) -> Result<()> {
    let width = self.src_frame.width() as usize;
    let height = self.src_frame.height() as usize;
    let expected = width * height * 4;
    if rgba.len() != expected {
      bail!(
        "frame byte count {} doesn't match {}x{} rgba ({expected})",
        rgba.len(),
        width,
        height,
      );
    }
    let into = if self.sws.is_some() {
      &mut self.src_frame
    } else {
      &mut self.dst_frame
    };
    // avframe rows are padded to the frame's stride. parallel rows:
    // 33 MB per 4k frame lands here every tick, and a single core
    // doesn't keep up at 60fps
    let stride = into.stride(0);
    let row = width * 4;
    let data = into.data_mut(0);
    use rayon::prelude::*;
    rgba
      .par_chunks_exact(row)
      .zip(data.par_chunks_exact_mut(stride))
      .for_each(|(src_row, dst_row)| {
        dst_row[..row].copy_from_slice(src_row);
      });
    if let Some(sws) = self.sws.as_mut() {
      sws
        .run(&self.src_frame, &mut self.dst_frame)
        .context("converting the rgba frame")?;
    }
    self.send_converted()
  }

  /// encodes the frame the last [`Self::push_rgba`] converted once more
  ///
  /// a repeat skips the copy and the colour conversion, which are most of a
  /// software encode's cost per tick
  pub(crate) fn push_repeat(&mut self) -> Result<()> {
    debug_assert!(self.frame_index > 0, "a repeat follows a pushed frame");
    self.send_converted()
  }

  fn send_converted(&mut self) -> Result<()> {
    self.dst_frame.set_pts(Some(self.frame_index));
    self.frame_index += 1;
    self
      .enc
      .send_frame(&self.dst_frame)
      .context("sending a frame to the encoder")?;
    self.drain()
  }

  /// encodes captured desktop audio, interleaved f32 stereo at the capture rate
  ///
  /// encodes every full aac frame that accumulates. leftovers short of a
  /// full frame wait for the next call. no-op without `--audio`
  pub(crate) fn push_audio(&mut self, samples: &[f32]) -> Result<()> {
    let Some(track) = self.audio.as_mut() else {
      return Ok(());
    };
    track.buf.extend_from_slice(samples);
    let channels = crate::audio::CHANNELS as usize;
    let frame_samples = track.frame_size * channels;
    while track.buf.len() >= frame_samples {
      let mut frame = ff::frame::Audio::new(
        ff::format::Sample::F32(ff::format::sample::Type::Planar),
        track.frame_size,
        ff::ChannelLayoutMask::FRONT_LEFT | ff::ChannelLayoutMask::FRONT_RIGHT,
      );
      // interleaved staging -> planar planes
      for ch in 0..channels {
        let plane = frame.plane_mut::<f32>(ch);
        for (i, sample) in plane.iter_mut().enumerate().take(track.frame_size) {
          *sample = track.buf[i * channels + ch];
        }
      }
      track.buf.drain(..frame_samples);
      frame.set_pts(Some(track.pts));
      track.pts += track.frame_size as i64;
      track
        .enc
        .send_frame(&frame)
        .context("sending audio to the encoder")?;
      drain_stream(
        &mut self.octx,
        &mut track.enc,
        track.stream_index,
        track.time_base,
        // the aac encoder stamps its own
        None,
      )?;
    }
    Ok(())
  }

  fn drain(&mut self) -> Result<()> {
    // constant frame rate, so every frame lasts one tick of the time base
    drain_stream(&mut self.octx, &mut self.enc, 0, self.in_time_base, Some(1))
  }

  /// flushes both encoders and writes the MP4 trailer
  ///
  /// the mid-stream failure path (finalize what's muxed, exit non-zero) runs
  /// through here too, so a partial file stays playable. a trailing partial
  /// aac frame, shorter than one 1024-sample frame, is dropped
  ///
  /// the trailer is written whatever the flushes return, since an encoder
  /// that already failed mid-stream fails its flush too. the first error is
  /// the one returned
  pub(crate) fn finish(mut self) -> Result<()> {
    let video = self
      .enc
      .send_eof()
      .context("flushing the video encoder")
      .and_then(|()| self.drain());
    let audio = self.audio.as_mut().map_or(Ok(()), |track| {
      track.enc.send_eof().context("flushing the audio encoder")?;
      drain_stream(
        &mut self.octx,
        &mut track.enc,
        track.stream_index,
        track.time_base,
        // the aac encoder stamps its own
        None,
      )
    });
    let trailer = self.octx.write_trailer().context("writing the mp4 trailer");
    video.and(audio).and(trailer)
  }
}

/// muxes every packet `enc` has ready into `stream_index`
///
/// EAGAIN means the encoder wants more input. EOF appears only after
/// send_eof. the video and audio sides both drain through here
///
/// `packet_duration` stamps every packet, in `in_time_base` units, for an
/// encoder that leaves it 0. the muxer takes a track's last sample duration
/// from its packet, and a 0 there ends the track before its final frame
fn drain_stream(
  octx: &mut ff::format::context::Output,
  enc: &mut ff::codec::encoder::encoder::Encoder,
  stream_index: usize,
  in_time_base: ff::Rational,
  packet_duration: Option<i64>,
) -> Result<()> {
  let out_time_base = octx
    .stream(stream_index)
    .expect("stream registered at open")
    .time_base();
  let mut packet = ff::Packet::empty();
  loop {
    match enc.receive_packet(&mut packet) {
      Ok(()) => {
        if let Some(duration) = packet_duration {
          packet.set_duration(duration);
        }
        packet.set_stream(stream_index);
        packet.rescale_ts(in_time_base, out_time_base);
        packet.write_interleaved(octx).context("writing packet")?;
      }
      Err(ff::Error::Eof) => return Ok(()),
      Err(ff::Error::Other {
        errno: libc::EAGAIN,
      }) => return Ok(()),
      Err(e) => return Err(e).context("receiving a packet from the encoder"),
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  /// encodes a short synthetic clip in software and checks the container
  ///
  /// pins the whole open -> convert -> encode -> mux -> trailer chain
  /// against the system ffmpeg, the integration that silently breaks across
  /// ffmpeg majors
  #[test]
  fn synthetic_clip_encodes_to_mp4() {
    let path = temp_mp4("clip");
    let (w, h, fps) = (320u32, 240u32, 30u32);
    let mut enc = open(EncoderChoice::Software, &path, w, h, fps, false).expect("open");
    let mut rgba = vec![0u8; (w * h * 4) as usize];
    for i in 0..(fps as usize) {
      // moving gradient so the encoder sees real motion
      for y in 0..h as usize {
        for x in 0..w as usize {
          let px = (y * w as usize + x) * 4;
          rgba[px] = ((x + i * 4) % 256) as u8;
          rgba[px + 1] = ((y + i * 2) % 256) as u8;
          rgba[px + 2] = 64;
          rgba[px + 3] = 255;
        }
      }
      enc.push_rgba(&rgba).expect("push");
    }
    assert_eq!(enc.frames_pushed(), fps as i64);
    enc.finish().expect("finish");
    let bytes = std::fs::read(&path).expect("read output");
    // ISOBMFF: size box then "ftyp"
    assert_eq!(&bytes[4..8], b"ftyp", "output starts with an ftyp box");
    assert!(
      bytes.len() > 4096,
      "output is over 4096 bytes, got {}",
      bytes.len()
    );
    // one run of equal durations in the sample table. a last sample muxed
    // with duration 0 adds a second run and ends the track a frame early
    let stts = bytes
      .windows(4)
      .position(|w| w == b"stts")
      .expect("the mp4 has a sample duration table");
    let runs = u32::from_be_bytes(bytes[stts + 8..stts + 12].try_into().expect("4 bytes"));
    assert_eq!(runs, 1, "every frame has the same duration");
    std::fs::remove_file(&path).expect("remove output");
  }

  /// a temp path no other test run shares
  fn temp_mp4(name: &str) -> std::path::PathBuf {
    std::env::temp_dir().join(format!("yip-rec-encoder-{name}-{}.mp4", std::process::id()))
  }

  #[test]
  fn a_failed_flush_still_writes_the_trailer() {
    let path = temp_mp4("failed-flush");
    let (w, h) = (320u32, 240u32);
    let mut enc = open(EncoderChoice::Software, &path, w, h, 30, false).expect("open");
    enc
      .push_rgba(&vec![128u8; (w * h * 4) as usize])
      .expect("push");
    // an encoder already at eof fails the flush finish starts with
    enc.enc.send_eof().expect("first eof");
    enc.finish().expect_err("the second eof fails");
    let bytes = std::fs::read(&path).expect("read output");
    std::fs::remove_file(&path).expect("remove output");
    assert!(bytes.windows(4).any(|w| w == b"moov"), "no trailer written");
  }
}
