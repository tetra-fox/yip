//! output stills and recording over mutter's `org.gnome.Mutter.ScreenCast`
//!
//! GNOME has no ext-image-copy-capture and keeps its screenshot interface to
//! its own portal, while ScreenCast casts an output into a PipeWire node for
//! any client, with no prompt. stills read one frame from a cast. each request
//! opens its own session: GNOME shows its sharing indicator while one is open
//!
//! mutter lets only its own portal list windows, so windows have no route
//! here

use std::collections::HashMap;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::Poll;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use zbus::export::futures_core::Stream;
use zbus::{OwnedObjectPath, Variant};

use super::dbus::session_bus_with;
use super::pipewire::{Frame, Offer, PipewireNode, PipewireStream, StreamEvent};
use super::shm;
use super::wait::COMPOSITOR_TIMEOUT;
use crate::{OutputInfo, Picture};

const SERVICE: &str = "org.gnome.Mutter.ScreenCast";

/// how long a cast waits for mutter to name its PipeWire node
const NODE_TIMEOUT: Duration = COMPOSITOR_TIMEOUT;

/// how long a still waits for the cast's first frame
const FIRST_FRAME_TIMEOUT: Duration = COMPOSITOR_TIMEOUT;

#[zbus::proxy(
  interface = "org.gnome.Mutter.ScreenCast",
  default_service = "org.gnome.Mutter.ScreenCast",
  default_path = "/org/gnome/Mutter/ScreenCast"
)]
trait ScreenCast {
  fn create_session(&self, properties: HashMap<&str, Variant<'_>>)
  -> zbus::Result<OwnedObjectPath>;
}

#[zbus::proxy(
  interface = "org.gnome.Mutter.ScreenCast.Session",
  default_service = "org.gnome.Mutter.ScreenCast"
)]
trait Session {
  fn start(&self) -> zbus::Result<()>;
  fn stop(&self) -> zbus::Result<()>;
  #[zbus(signal)]
  fn closed(&self) -> zbus::Result<()>;
  /// casts the monitor on `connector`, which is its wl_output name
  fn record_monitor(
    &self,
    connector: &str,
    properties: HashMap<&str, Variant<'_>>,
  ) -> zbus::Result<OwnedObjectPath>;
}

#[zbus::proxy(
  interface = "org.gnome.Mutter.ScreenCast.Stream",
  default_service = "org.gnome.Mutter.ScreenCast"
)]
trait Stream {
  #[zbus(signal)]
  fn pipe_wire_stream_added(&self, node_id: u32) -> zbus::Result<()>;
}

pub(crate) struct Mutter {
  conn: zbus::Connection,
  proxy: ScreenCastProxy<'static>,
}

/// a live mutter cast of one output
///
/// dropping it stops the session, which ends the PipeWire stream and
/// GNOME's sharing indicator
pub struct MutterCast {
  session: SessionProxy<'static>,
  /// the PipeWire node mutter streams into
  pub node: u32,
}

impl Mutter {
  /// connects to mutter's ScreenCast service on the session bus
  pub(super) fn connect() -> Result<Self> {
    let conn = session_bus_with(SERVICE)?;
    let proxy =
      zbus::block_on(ScreenCastProxy::new(&conn)).context("creating the ScreenCast proxy")?;
    tracing::debug!("mutter ScreenCast proxy created");
    Ok(Self { conn, proxy })
  }

  /// casts the output into a PipeWire node in a session of its own
  ///
  /// `recording` lets GNOME show its recording indicator instead of its
  /// sharing one
  pub(super) fn cast(
    &self,
    output: &OutputInfo,
    include_cursor: bool,
    recording: bool,
  ) -> Result<MutterCast> {
    let connector = output.name.as_deref().with_context(|| {
      format!(
        "output id {} has no wl_output name to pass to mutter",
        output.id
      )
    })?;
    tracing::debug!(
      connector,
      cursor = include_cursor,
      recording,
      "requesting mutter screencast"
    );
    zbus::block_on(async {
      let path = self
        .proxy
        .create_session(HashMap::new())
        .await
        .context("creating a ScreenCast session")?;
      let session = SessionProxy::builder(&self.conn)
        .path(path)
        .build()
        .await
        .context("creating the session proxy")?;
      // 1 is embedded, 0 hidden
      let properties = HashMap::from([
        ("cursor-mode", Variant::from(u32::from(include_cursor))),
        ("is-recording", Variant::from(recording)),
      ]);
      match start(&self.conn, &session, connector, properties).await {
        Ok(node) => {
          tracing::debug!(connector, node, "mutter screencast started");
          Ok(MutterCast { session, node })
        }
        Err(e) => {
          // mutter frees a session only when its client leaves the bus, which
          // the daemon never does. stopped with an await, since the drop's
          // block_on panics inside this one
          if let Err(stop) = session.stop().await {
            tracing::debug!("stopping the failed ScreenCast session: {stop}");
          }
          Err(e)
        }
      }
    })
  }

  /// captures outputs one cast after another, one frame each
  pub(super) fn capture_outputs(
    &self,
    outputs: &[OutputInfo],
    include_cursor: bool,
  ) -> Result<Vec<Picture>> {
    outputs
      .iter()
      .map(|output| {
        let cast = self.cast(output, include_cursor, false)?;
        first_frame(cast.into()).with_context(|| {
          format!(
            "reading mutter's frame for {}",
            output.name.as_deref().unwrap_or("the output")
          )
        })
      })
      .collect()
  }
}

/// casts `connector` in the session and starts it
///
/// returns the PipeWire node mutter names for the cast
async fn start(
  conn: &zbus::Connection,
  session: &SessionProxy<'_>,
  connector: &str,
  properties: HashMap<&str, Variant<'_>>,
) -> Result<u32> {
  let path = session
    .record_monitor(connector, properties)
    .await
    .with_context(|| format!("asking mutter to cast {connector}"))?;
  let stream = StreamProxy::builder(conn)
    .path(path)
    .build()
    .await
    .context("creating the stream proxy")?;
  // subscribed before start, which is when mutter sends either
  let mut added = stream
    .receive_pipe_wire_stream_added()
    .await
    .context("subscribing to the stream's PipeWire node")?;
  let mut closed = session
    .receive_closed()
    .await
    .context("subscribing to the session's end")?;
  session
    .start()
    .await
    .context("starting the ScreenCast session")?;
  // mutter names the node once its stream reaches PAUSED. a stream that fails
  // before that leaves the session open and sends neither signal
  let named = std::future::poll_fn(|cx| {
    match Pin::new(&mut added).poll_next(cx) {
      Poll::Ready(Some(signal)) => return Poll::Ready(Ok(signal)),
      Poll::Ready(None) => return Poll::Ready(Err(anyhow!("the session bus connection closed"))),
      Poll::Pending => {}
    }
    match Pin::new(&mut closed).poll_next(cx) {
      Poll::Ready(Some(_)) => Poll::Ready(Err(anyhow!(
        "mutter closed the session before naming its PipeWire node"
      ))),
      Poll::Ready(None) => Poll::Ready(Err(anyhow!("the session bus connection closed"))),
      Poll::Pending => Poll::Pending,
    }
  });
  let runtime = zruntime::SharedRuntime::current().context("getting zbus's runtime")?;
  let signal = runtime.timeout(NODE_TIMEOUT, named).await.map_err(|_| {
    anyhow!(
      "mutter named no PipeWire node within {}s",
      NODE_TIMEOUT.as_secs()
    )
  })??;
  Ok(
    signal
      .args()
      .context("reading the PipeWire node id")?
      .node_id,
  )
}

/// reads one frame from the node and decodes it
///
/// memory buffers, whatever the caller's delivery: the producer reuses a
/// PipeWire dmabuf once it's queued back, so a still can't keep one
fn first_frame(node: PipewireNode) -> Result<Picture> {
  // the cap only bounds how often mutter sends frames the still ignores
  let stream = PipewireStream::connect(node, Offer::Memory, 60)?;
  let size = (stream.format.width, stream.format.height);
  let slot: Arc<Mutex<Option<Picture>>> = Arc::default();
  let sink_slot = Arc::clone(&slot);
  stream.start(
    Box::new(move |frame| {
      let Frame::Memory {
        data,
        width,
        height,
        stride,
        format,
      } = frame
      else {
        bail!("mutter sent a dmabuf for a memory stream");
      };
      // the sink is the slot's only writer, so no frame lands between the
      // check and the store
      if sink_slot.lock().expect("frame slot mutex").is_some() {
        return Ok(false);
      }
      let rgba = shm::decode_rows(data, width, height, stride, format, false)?;
      *sink_slot.lock().expect("frame slot mutex") = Some(Picture {
        rgba,
        width,
        height,
      });
      Ok(true)
    }),
    size,
  )?;
  let deadline = Instant::now() + FIRST_FRAME_TIMEOUT;
  loop {
    match stream
      .events()
      .recv_timeout(deadline.saturating_duration_since(Instant::now()))
    {
      Ok(StreamEvent::Frame) => break,
      Ok(StreamEvent::Failed(e)) => bail!("{e}"),
      // a repeat of the format the sink was built for
      Ok(StreamEvent::Format(f)) if (f.width, f.height) == size => {}
      Ok(StreamEvent::Format(_)) => bail!("mutter resized the cast before its first frame"),
      Err(_) => bail!(
        "mutter sent no frame within {}s",
        FIRST_FRAME_TIMEOUT.as_secs()
      ),
    }
  }
  let picture = slot.lock().expect("frame slot mutex").take();
  picture.ok_or_else(|| anyhow!("the frame event came with no frame"))
}

impl Drop for MutterCast {
  fn drop(&mut self) {
    tracing::debug!(node = self.node, "stopping mutter screencast");
    // a failed stop means mutter already closed the session, which ends the
    // cast all the same
    if let Err(e) = zbus::block_on(self.session.stop()) {
      tracing::debug!("stopping the ScreenCast session: {e}");
    }
  }
}
