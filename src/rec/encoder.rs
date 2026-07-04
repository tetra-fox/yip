//! H.265 encoder + MP4 muxer behind a three-call surface: [`open`],
//! [`Encoder::push_rgba`], [`Encoder::finish`]. the vendor variance
//! (vaapi / nvenc / software x265) lives inside one probe table; each
//! row names the codec and the pixel format its frames arrive in.
//! adding a vendor (amf, qsv) is a new row + open arm, callers never
//! change. a non-ffmpeg pipeline is the point where this would become a
//! trait, per TODO.md's recording design
//!
//! v1 feeds every encoder cpu frames (RGBA in, sws-converted to the
//! codec's format); nvenc and vaapi upload internally or via hw frames
//! later. zero-copy dmabuf handoff is a later milestone on this table

use std::path::Path;
use std::sync::Once;

use anyhow::{Context, Result, anyhow, bail};
use ffmpeg_the_third as ff;

use super::EncoderChoice;

/// one probe row. order in [`CANDIDATES`] is the auto-probe preference:
/// vaapi is the cross-vendor linux standard, nvenc the nvidia-only
/// path, x265 the always-available software fallback
struct Candidate {
    choice: EncoderChoice,
    codec: &'static str,
    /// the format frames must arrive in for this codec's cpu-frame input
    pix_fmt: ff::format::Pixel,
}

const CANDIDATES: &[Candidate] = &[
    Candidate {
        choice: EncoderChoice::Vaapi,
        codec: "hevc_vaapi",
        pix_fmt: ff::format::Pixel::NV12,
    },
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

/// codec-specific open options. x265 gets the fast preset (screen
/// content, latency over size, same reasoning as PNG's fast level) and
/// its logger silenced; the hardware encoders keep their defaults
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
        ff::init().expect("ffmpeg init");
        // route ffmpeg's own logging below the noise floor; codec errors
        // still surface through Result values
        ff::log::set_level(ff::log::Level::Error);
    });
}

/// open a codec standalone and encode one black frame, without touching
/// the real muxer. "codec is listed" alone is insufficient (vaapi on an
/// nvidia-only box lists but fails), and a probe frame catches codecs
/// that open but reject the first encode
fn probe(c: &Candidate, width: u32, height: u32, fps: u32) -> Result<()> {
    let codec = ff::encoder::find_by_name(c.codec)
        .ok_or_else(|| anyhow!("codec {} not present in this ffmpeg build", c.codec))?;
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
        .with_context(|| format!("{} failed to open", c.codec))?;
    let mut frame = ff::frame::Video::new(c.pix_fmt, width, height);
    frame.set_pts(Some(0));
    opened
        .send_frame(&frame)
        .with_context(|| format!("{} rejected a probe frame", c.codec))?;
    // don't drain: the throwaway context drops here; the real encoder is
    // opened fresh so the probe frame never reaches the output
    Ok(())
}

/// run the probe over the candidate rows and return the first that
/// works. auto walks the whole table; an explicit choice probes only
/// its own row, so its real failure reason surfaces instead of a
/// silent substitute
fn select(choice: EncoderChoice, width: u32, height: u32, fps: u32) -> Result<&'static Candidate> {
    init_ffmpeg();
    // probe failures are flow control, not news; without this, a probed
    // codec that can't open (vaapi on nvidia) spams its error to stderr
    ff::log::set_level(ff::log::Level::Quiet);
    let result = select_inner(choice, width, height, fps);
    ff::log::set_level(ff::log::Level::Error);
    result
}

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
                if !failures.is_empty() {
                    tracing::debug!(skipped = failures.join("; "), "encoder probe");
                }
                if choice == EncoderChoice::Auto && c.choice == EncoderChoice::Software {
                    // a machine with a working hardware encoder shouldn't
                    // silently burn cpu; make misconfiguration visible
                    eprintln!("yip: hardware encoders unavailable, using software x265");
                }
                return Ok(c);
            }
            Err(e) => failures.push(format!("{}: {e:#}", c.codec)),
        }
    }
    bail!("no encoder available: {}", failures.join("; "));
}

/// probe-only entry for callers that want to know what would be used
/// before any capture exists (dimensions are a nominal 1080p; the real
/// open re-probes at the true size)
pub fn pick(choice: EncoderChoice, fps: u32) -> Result<&'static str> {
    select(choice, 1920, 1080, fps).map(|c| c.codec)
}

/// the AAC side of the muxer when `--audio` is on. samples accumulate
/// interleaved until a full aac frame (1024 samples) is ready, then
/// encode with a sample-counted PTS: audio time is sample count over
/// rate, independent of video's frame counter, and both count from the
/// recording start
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

/// the opened encoder + muxer. one video stream, CFR, synthetic PTS
/// from the frame counter, plus an optional AAC track
pub struct Encoder {
    octx: ff::format::context::Output,
    enc: ff::encoder::Video,
    /// reused conversion target in the codec's pixel format. when the
    /// codec takes RGBA directly this is also the frame rgba lands in
    dst_frame: ff::frame::Video,
    /// reused RGBA source frame the converter reads from; unused when
    /// the codec takes RGBA directly
    src_frame: ff::frame::Video,
    /// `None` when the codec's input format is RGBA and no conversion
    /// is needed
    sws: Option<ff::software::scaling::Context>,
    /// encoder time base (1/fps); packets rescale from this to the
    /// stream's own base
    in_time_base: ff::Rational,
    frame_index: i64,
    finished: bool,
    audio: Option<AudioTrack>,
    /// resolved codec name, for the caller's messaging
    pub codec: &'static str,
}

/// pick and open an encoder for `choice`, wire the MP4 muxer at `path`
/// (`-` streams a fragmented MP4 to stdout), and write the header.
/// auto probes the table in order and reports every failure if nothing
/// opens; an explicit choice that fails is a hard error, never a
/// silent substitute
pub fn open(
    choice: EncoderChoice,
    path: &Path,
    width: u32,
    height: u32,
    fps: u32,
    audio: bool,
) -> Result<Encoder> {
    if !width.is_multiple_of(2) || !height.is_multiple_of(2) {
        // 4:2:0 chroma halves both axes; odd dims are the caller's bug
        // (the picker and region validation force even sizes)
        bail!("encoder dimensions must be even, got {width}x{height}");
    }

    let c = select(choice, width, height, fps)?;

    let stdout_sentinel = path.as_os_str() == crate::cli::STDOUT_SENTINEL;
    let mut octx = if stdout_sentinel {
        ff::format::output_as("pipe:1", "mp4").context("opening stdout as mp4")?
    } else {
        // force the mp4 muxer instead of letting ffmpeg guess from the
        // extension: extensionless paths would fail the guess entirely
        ff::format::output_as(path, "mp4")
            .with_context(|| format!("creating {}", path.display()))?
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
    enc.set_gop(fps * 2);
    if octx
        .format()
        .flags()
        .contains(ff::format::Flags::GLOBAL_HEADER)
    {
        enc.set_flags(ff::codec::Flags::GLOBAL_HEADER);
    }
    let opened = enc
        .open_with(codec_options(c.codec))
        .with_context(|| format!("{} failed to open", c.codec))?;

    let mut stream = octx.add_stream(codec)?;
    stream.set_parameters(ff::codec::Parameters::from(&opened));
    stream.set_time_base(in_time_base);

    let audio = if audio {
        Some(open_audio_track(&mut octx)?)
    } else {
        None
    };

    if stdout_sentinel {
        // stdout isn't seekable, so mp4's normal end-written moov can't
        // work; fragmented mp4 keeps the pipe playable
        let mut mux_opts = ff::Dictionary::new();
        mux_opts.set("movflags", "+frag_keyframe+empty_moov");
        octx.write_header_with(mux_opts)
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

    Ok(Encoder {
        octx,
        enc: opened,
        dst_frame: ff::frame::Video::new(c.pix_fmt, width, height),
        src_frame: ff::frame::Video::new(ff::format::Pixel::RGBA, width, height),
        sws,
        in_time_base,
        frame_index: 0,
        finished: false,
        audio,
        codec: c.codec,
    })
}

/// wire the AAC encoder and its stream into the muxer. ffmpeg's
/// built-in aac encoder is present in every build, wants planar f32,
/// and fixes the frame size (1024 samples)
fn open_audio_track(octx: &mut ff::format::context::Output) -> Result<AudioTrack> {
    let codec = ff::encoder::find(ff::codec::Id::AAC).context("ffmpeg has no aac encoder")?;
    let mut enc = ff::codec::Context::new_with_codec(codec)
        .encoder()
        .audio()?;
    let time_base = ff::Rational(1, crate::rec::audio::RATE as i32);
    enc.set_rate(crate::rec::audio::RATE as i32);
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
    let opened = enc.open().context("aac failed to open")?;
    let mut stream = octx.add_stream(codec)?;
    stream.set_parameters(ff::codec::Parameters::from(&opened));
    stream.set_time_base(time_base);
    let stream_index = stream.index();
    let frame_size = opened.frame_size() as usize;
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
    pub const fn frames_pushed(&self) -> i64 {
        self.frame_index
    }

    /// encode one RGBA frame (tightly packed, width*height*4). PTS is
    /// synthetic from the frame counter, so pacing decisions (repeat a
    /// frame, skip nothing) belong to the caller
    pub fn push_rgba(&mut self, rgba: &[u8]) -> Result<()> {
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
        // rgba lands directly in dst_frame when the codec eats RGBA;
        // otherwise in src_frame for the swscale conversion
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
        rgba.par_chunks_exact(row)
            .zip(data.par_chunks_exact_mut(stride))
            .for_each(|(src_row, dst_row)| {
                dst_row[..row].copy_from_slice(src_row);
            });
        if let Some(sws) = self.sws.as_mut() {
            sws.run(&self.src_frame, &mut self.dst_frame)
                .context("rgba conversion")?;
        }
        self.dst_frame.set_pts(Some(self.frame_index));
        self.frame_index += 1;
        self.enc.send_frame(&self.dst_frame).context("send_frame")?;
        self.drain()
    }

    /// feed captured desktop audio (interleaved f32 stereo at the
    /// capture rate). encodes every full aac frame that accumulates;
    /// leftovers wait for the next call. no-op without --audio
    pub fn push_audio(&mut self, samples: &[f32]) -> Result<()> {
        let Some(track) = self.audio.as_mut() else {
            return Ok(());
        };
        track.buf.extend_from_slice(samples);
        let channels = crate::rec::audio::CHANNELS as usize;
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
            track.enc.send_frame(&frame).context("audio send_frame")?;
            drain_stream(
                &mut self.octx,
                &mut track.enc,
                track.stream_index,
                track.time_base,
            )?;
        }
        Ok(())
    }

    fn drain(&mut self) -> Result<()> {
        drain_stream(&mut self.octx, &mut self.enc, 0, self.in_time_base)
    }

    /// flush the encoders and write the trailer. call exactly once; the
    /// mid-stream failure policy (finalize what's muxed, exit non-zero)
    /// runs through here too so partial files stay playable. a partial
    /// trailing aac frame (under 21 ms) is dropped rather than padded
    pub fn finish(mut self) -> Result<()> {
        self.finished = true;
        self.enc.send_eof().context("send_eof")?;
        self.drain()?;
        if let Some(track) = self.audio.as_mut() {
            track.enc.send_eof().context("audio send_eof")?;
            drain_stream(
                &mut self.octx,
                &mut track.enc,
                track.stream_index,
                track.time_base,
            )?;
        }
        self.octx.write_trailer().context("write_trailer")?;
        Ok(())
    }
}

/// pull every packet `enc` has ready and mux it to `stream_index`.
/// EAGAIN means the encoder wants more input; EOF only appears after
/// send_eof. shared by the video and audio sides
fn drain_stream(
    octx: &mut ff::format::context::Output,
    enc: &mut ff::codec::encoder::encoder::Encoder,
    stream_index: usize,
    in_time_base: ff::Rational,
) -> Result<()> {
    let out_time_base = octx
        .stream(stream_index)
        .expect("stream registered at open")
        .time_base();
    let mut packet = ff::Packet::empty();
    loop {
        match enc.receive_packet(&mut packet) {
            Ok(()) => {
                packet.set_stream(stream_index);
                packet.rescale_ts(in_time_base, out_time_base);
                packet.write_interleaved(octx).context("writing packet")?;
            }
            Err(ff::Error::Eof) => return Ok(()),
            Err(ff::Error::Other {
                errno: libc::EAGAIN,
            }) => return Ok(()),
            Err(e) => return Err(anyhow!("receive_packet: {e}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// software-encode a short synthetic clip and check the container
    /// took shape. pins the whole open -> convert -> encode -> mux ->
    /// trailer chain against the system ffmpeg, which is exactly the
    /// integration that silently breaks across ffmpeg majors
    #[test]
    fn synthetic_clip_encodes_to_mp4() {
        let dir = std::env::temp_dir();
        let path = dir.join("yip-rec-encoder-test.mp4");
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
        assert_eq!(&bytes[4..8], b"ftyp", "not an mp4");
        assert!(bytes.len() > 4096, "suspiciously small: {}", bytes.len());
        let _ = std::fs::remove_file(&path);
    }
}
