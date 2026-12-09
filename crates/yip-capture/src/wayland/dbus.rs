//! connecting to the session bus when a compositor's service is on it

use anyhow::{Context, Result, bail};
use zbus::Connection;
use zbus::connection::Builder;
use zbus::fdo::DBusProxy;
use zbus::names::BusName;

use super::wait::COMPOSITOR_TIMEOUT;

/// connects to the session bus if something owns `service` on it
///
/// a compositor's services are only there under that compositor, so this
/// doubles as a check that it runs. every call on the connection fails after
/// [`COMPOSITOR_TIMEOUT`] without an answer
pub fn session_bus_with(service: &str) -> Result<Connection> {
  zbus::block_on(async {
    let conn = Builder::session()
      .method_timeout(COMPOSITOR_TIMEOUT)
      .build()
      .await
      .context("connecting to the D-Bus session bus")?;
    let name =
      BusName::try_from(service).with_context(|| format!("parsing bus name {service:?}"))?;
    let owned = async { DBusProxy::new(&conn).await?.name_has_owner(name).await }
      .await
      .with_context(|| format!("asking the session bus who owns {service}"))?;
    if !owned {
      bail!("nothing owns {service} on the session bus");
    }
    tracing::debug!(service, "session bus service found");
    Ok(conn)
  })
}
