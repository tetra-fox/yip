//! stills over KWin's `org.kde.KWin.ScreenShot2` D-Bus interface
//!
//! output and window stills, the path on KWin without
//! ext-image-copy-capture-v1. KWin renders the output or window inside the
//! `CaptureScreen` or `CaptureWindow` call, replies with the frame layout,
//! then writes the raw pixels into a pipe passed with the call. Plasma 6.8
//! and later let any unsandboxed process call it

use std::collections::HashMap;
use std::io::{PipeReader, Read};
use std::os::fd::AsFd;

use anyhow::{Context, Result, anyhow, bail};
use wayland_client::protocol::wl_shm;
use zbus::{Connection, Fd, OwnedVariant, Variant};

use crate::Picture;
use crate::{BufferTransform, OutputInfo};

use super::shm;

const SERVICE: &str = "org.kde.KWin.ScreenShot2";
const PATH: &str = "/org/kde/KWin/ScreenShot2";
const NOT_AUTHORIZED: &str = "org.kde.KWin.ScreenShot2.Error.NoAuthorized";

pub(crate) struct KwinScreenshot {
  conn: Connection,
}

impl KwinScreenshot {
  /// connects to KWin's screenshot service on the session bus
  ///
  /// checks that the service is there
  pub(super) fn connect() -> Result<Self> {
    Ok(Self {
      conn: session_bus_with(SERVICE)?,
    })
  }

  /// captures outputs with one `CaptureScreen` each
  ///
  /// one call per output, in request order. the calls go out one after
  /// another on this thread. each pipe is drained and decoded on its own
  /// thread while the next call runs
  pub(super) fn capture_outputs(
    &self,
    outputs: &[OutputInfo],
    include_cursor: bool,
  ) -> Result<Vec<Picture>> {
    std::thread::scope(|scope| {
      let mut readers = Vec::with_capacity(outputs.len());
      for info in outputs {
        let name = info.name.as_deref().with_context(|| {
          format!(
            "output id {} has no wl_output name to pass to KWin",
            info.id
          )
        })?;
        let (frame, pipe) = self.capture_screen(name, include_cursor)?;
        readers.push(scope.spawn(move || {
          frame
            .read(pipe)
            .with_context(|| format!("reading KWin's frame for {name}"))
        }));
      }
      readers
        .into_iter()
        .map(|reader| {
          reader
            .join()
            .map_err(|_| anyhow!("KWin frame reader thread panicked"))?
        })
        .collect()
    })
  }

  /// asks KWin for a capture of output `name`
  ///
  /// returns the validated frame layout and the read end of the pipe KWin is
  /// writing the pixels into
  fn capture_screen(&self, name: &str, include_cursor: bool) -> Result<(RawFrame, PipeReader)> {
    let options = HashMap::from([
      ("native-resolution", Variant::from(true)),
      ("include-cursor", Variant::from(include_cursor)),
    ]);
    self
      .call("CaptureScreen", name, options)
      .with_context(|| format!("KWin CaptureScreen for {name}"))
  }

  /// captures the window KWin knows by `uuid`, frame included
  ///
  /// title bar and borders are included. the shadow stays out, it's mostly
  /// transparent margin around the frame
  pub(super) fn capture_window(&self, uuid: &str, include_cursor: bool) -> Result<Picture> {
    let options = HashMap::from([
      ("native-resolution", Variant::from(true)),
      ("include-cursor", Variant::from(include_cursor)),
      ("include-decoration", Variant::from(true)),
      ("include-shadow", Variant::from(false)),
    ]);
    let (frame, pipe) = self
      .call("CaptureWindow", uuid, options)
      .with_context(|| format!("KWin CaptureWindow for {uuid}"))?;
    frame
      .read(pipe)
      .with_context(|| format!("reading KWin's frame for window {uuid}"))
  }

  /// makes one ScreenShot2 call with a pipe for the pixels
  ///
  /// the call is `method(target, options, pipe)`. returns the validated frame
  /// layout and the read end of the pipe KWin is writing the pixels into
  fn call(
    &self,
    method: &str,
    target: &str,
    options: HashMap<&str, Variant<'_>>,
  ) -> Result<(RawFrame, PipeReader)> {
    let (read, write) = std::io::pipe().context("creating the frame pipe")?;
    let reply = zbus::block_on(self.conn.call_method(
      Some(SERVICE),
      PATH,
      Some(SERVICE),
      method,
      &(target, options, Fd::from(write.as_fd())),
    ));
    // KWin holds its own copy now. ours has to close so a KWin that gives up
    // mid-write ends our read with EOF instead of leaving it blocked
    drop(write);
    let results: HashMap<String, OwnedVariant> = reply
      .map_err(call_error)?
      .body()
      .deserialize()
      .context("decoding KWin's reply")?;
    let frame = RawFrame::from_results(&results)?;
    Ok((frame, read))
  }
}

/// connects to the session bus if something owns `service` on it
///
/// KWin's services are only there under KWin, so this doubles as KWin
/// detection
pub fn session_bus_with(service: &str) -> Result<Connection> {
  zbus::block_on(async {
    let conn = Connection::session()
      .await
      .context("connecting to the D-Bus session bus")?;
    let reply = conn
      .call_method(
        Some("org.freedesktop.DBus"),
        "/org/freedesktop/DBus",
        Some("org.freedesktop.DBus"),
        "NameHasOwner",
        &service,
      )
      .await
      .with_context(|| format!("asking the session bus who owns {service}"))?;
    let owned: bool = reply.body().deserialize()?;
    if !owned {
      bail!("nothing owns {service} on the session bus");
    }
    Ok(conn)
  })
}

/// wraps a D-Bus error, hinting at older Plasma's allowlist
///
/// adds a hint to the error older Plasma releases send to every caller that
/// isn't allowlisted
fn call_error(e: zbus::Error) -> anyhow::Error {
  if let zbus::Error::MethodError(error_name, ..) = &e
    && error_name.as_str() == NOT_AUTHORIZED
  {
    return anyhow!(
      "{e}\nPlasma before 6.8 only lets apps allowlisted in a .desktop file use this interface"
    );
  }
  e.into()
}

/// layout of the raw frame KWin writes into the pipe
///
/// checked before any buffer is sized from it
#[derive(Debug, PartialEq, Eq)]
struct RawFrame {
  width: u32,
  height: u32,
  stride: u32,
  format: wl_shm::Format,
  /// bytes KWin writes, `stride * height`
  len: usize,
}

impl RawFrame {
  fn from_results(results: &HashMap<String, OwnedVariant>) -> Result<Self> {
    let kind: &str = field(results, "type")?;
    if kind != "raw" {
      bail!("KWin sent a {kind:?} image, expected \"raw\"");
    }
    let width: u32 = field(results, "width")?;
    let height: u32 = field(results, "height")?;
    let stride: u32 = field(results, "stride")?;
    let format = shm_format(field(results, "format")?)?;
    if width == 0 || height == 0 {
      bail!("KWin sent a {width}x{height} image");
    }
    if u64::from(stride) < u64::from(width) * 4 {
      bail!("KWin sent stride {stride}, too short for {width} pixels of 4 bytes");
    }
    let len = (stride as usize)
      .checked_mul(height as usize)
      .with_context(|| format!("KWin's {stride}x{height} frame overflows a buffer size"))?;
    Ok(Self {
      width,
      height,
      stride,
      format,
      len,
    })
  }

  /// reads the whole frame off `pipe` and converts it to RGBA
  fn read(&self, mut pipe: PipeReader) -> Result<Picture> {
    let mut data = vec![0u8; self.len];
    pipe.read_exact(&mut data).context("reading the pipe")?;
    self.to_picture(data)
  }

  fn to_picture(&self, mut data: Vec<u8>) -> Result<Picture> {
    // unpadded rows already in RGBA order are the picture as read, which
    // skips the decoder's copy of the whole frame
    if self.stride == self.width * 4 {
      match self.format {
        // alpha is dropped like decode_to_rgba does
        wl_shm::Format::Xbgr8888 | wl_shm::Format::Abgr8888 => {
          for px in data.as_chunks_mut::<4>().0 {
            px[3] = 0xff;
          }
          return Ok(self.picture(data));
        }
        _ => {}
      }
    }
    shm::decode_to_rgba(
      &data,
      self.width,
      self.height,
      self.stride,
      self.format,
      BufferTransform::Normal,
    )
  }

  const fn picture(&self, rgba: Vec<u8>) -> Picture {
    Picture {
      rgba,
      width: self.width,
      height: self.height,
    }
  }
}

/// reads one entry of a KWin `a{sv}` reply as `T`
pub fn field<'a, T>(results: &'a HashMap<String, OwnedVariant>, key: &str) -> Result<T>
where
  T: TryFrom<&'a OwnedVariant, Error = zbus::Error>,
{
  let value = results
    .get(key)
    .with_context(|| format!("KWin's reply has no {key:?}"))?;
  T::try_from(value).with_context(|| format!("KWin's reply has {key:?} of an unexpected type"))
}

/// maps a QImage::Format to the wl_shm format with the same byte order
///
/// QImage's 8888 names are byte order, wl_shm's are little-endian words.
/// KWin 6.8 sends 16 for screens and 18 for windows, 6.4 and older sent 5 or
/// 6. premultiplied maps to the X format. yip's output is opaque, and
/// premultiplied color with alpha dropped is the pixel over black, which is
/// what a window's transparent corners and outline should come out as
fn shm_format(qimage: u32) -> Result<wl_shm::Format> {
  Ok(match qimage {
    // RGB32 and ARGB32_Premultiplied: B, G, R, X
    4 | 6 => wl_shm::Format::Xrgb8888,
    // ARGB32: B, G, R, A
    5 => wl_shm::Format::Argb8888,
    // RGBX8888 and RGBA8888_Premultiplied: R, G, B, X
    16 | 18 => wl_shm::Format::Xbgr8888,
    // RGBA8888: R, G, B, A
    17 => wl_shm::Format::Abgr8888,
    other => bail!("KWin sent QImage format {other}, which yip can't decode"),
  })
}

#[cfg(test)]
mod tests {
  use super::*;

  fn results(
    kind: &str,
    format: u32,
    width: u32,
    height: u32,
    stride: u32,
  ) -> HashMap<String, OwnedVariant> {
    let entries: [(&str, Variant<'_>); 5] = [
      ("type", Variant::from(kind)),
      ("format", Variant::from(format)),
      ("width", Variant::from(width)),
      ("height", Variant::from(height)),
      ("stride", Variant::from(stride)),
    ];
    entries
      .into_iter()
      .map(|(k, v)| (k.to_string(), OwnedVariant::try_from(v).unwrap()))
      .collect()
  }

  #[test]
  fn reply_sizes_buffer_from_stride() {
    let frame = RawFrame::from_results(&results("raw", 16, 3, 2, 16)).unwrap();
    assert_eq!(
      frame,
      RawFrame {
        width: 3,
        height: 2,
        stride: 16,
        format: wl_shm::Format::Xbgr8888,
        len: 32,
      }
    );
  }

  #[test]
  fn reply_rejects_bad_layouts() {
    let err = |r| format!("{:#}", RawFrame::from_results(&r).unwrap_err());
    assert!(err(results("png", 16, 3, 2, 12)).contains("\"png\""));
    assert!(err(results("raw", 16, 0, 2, 12)).contains("0x2"));
    assert!(err(results("raw", 16, 3, 0, 12)).contains("3x0"));
    assert!(err(results("raw", 16, 3, 2, 11)).contains("stride 11"));
    assert!(err(results("raw", 7, 3, 2, 12)).contains("format 7"));
    let mut missing = results("raw", 16, 3, 2, 12);
    missing.remove("stride");
    assert!(err(missing).contains("no \"stride\""));
  }

  #[test]
  fn rgbx_drops_stride_padding_and_forces_alpha() {
    // 2x2, stride 12: one padding pixel per row that must not leak through
    let data = vec![
      1, 2, 3, 0, 4, 5, 6, 0, 99, 99, 99, 99, //
      7, 8, 9, 0, 10, 11, 12, 0, 99, 99, 99, 99,
    ];
    let frame = RawFrame::from_results(&results("raw", 16, 2, 2, 12)).unwrap();
    assert_eq!(
      frame.to_picture(data).unwrap().rgba,
      [1, 2, 3, 255, 4, 5, 6, 255, 7, 8, 9, 255, 10, 11, 12, 255]
    );
  }

  #[test]
  fn unpadded_rgbx_forces_alpha() {
    let data = vec![1, 2, 3, 0, 4, 5, 6, 9];
    let frame = RawFrame::from_results(&results("raw", 16, 1, 2, 4)).unwrap();
    assert_eq!(
      frame.to_picture(data).unwrap().rgba,
      [1, 2, 3, 255, 4, 5, 6, 255]
    );
  }

  #[test]
  fn unpadded_rgba8888_forces_alpha() {
    let data = vec![1, 2, 3, 77];
    let frame = RawFrame::from_results(&results("raw", 17, 1, 1, 4)).unwrap();
    assert_eq!(frame.to_picture(data).unwrap().rgba, [1, 2, 3, 255]);
  }

  #[test]
  fn argb32_swaps_to_rgba_and_forces_alpha() {
    // B, G, R, A in memory
    let data = vec![3, 2, 1, 128, 6, 5, 4, 64];
    let frame = RawFrame::from_results(&results("raw", 5, 2, 1, 8)).unwrap();
    assert_eq!(
      frame.to_picture(data).unwrap().rgba,
      [1, 2, 3, 255, 4, 5, 6, 255]
    );
  }

  #[test]
  fn rgb32_swaps_to_rgba_and_forces_alpha() {
    let data = vec![3, 2, 1, 0];
    let frame = RawFrame::from_results(&results("raw", 4, 1, 1, 4)).unwrap();
    assert_eq!(frame.to_picture(data).unwrap().rgba, [1, 2, 3, 255]);
  }

  #[test]
  fn premultiplied_keeps_color_over_black_and_forces_alpha() {
    // a transparent corner pixel and a 3/4 alpha outline pixel. the color
    // bytes are already scaled by alpha and must come through unscaled
    let rgba = vec![0, 0, 0, 0, 30, 60, 90, 191];
    let frame = RawFrame::from_results(&results("raw", 18, 2, 1, 8)).unwrap();
    assert_eq!(
      frame.to_picture(rgba).unwrap().rgba,
      [0, 0, 0, 255, 30, 60, 90, 255]
    );
    let bgra = vec![0, 0, 0, 0, 90, 60, 30, 191];
    let frame = RawFrame::from_results(&results("raw", 6, 2, 1, 8)).unwrap();
    assert_eq!(
      frame.to_picture(bgra).unwrap().rgba,
      [0, 0, 0, 255, 30, 60, 90, 255]
    );
  }
}
