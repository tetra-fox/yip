use std::io::Write;

use anyhow::Result;

use crate::cli::Cli;

use super::transport;
use super::{Request, Response, read_msg, write_msg};

/// Try to dispatch through a running daemon. Returns `Ok(Some(exit_code))` if
/// the daemon handled the request, `Ok(None)` if no daemon is reachable (caller
/// should fall back to in-process), or `Err` on protocol/transport failure
/// after a connection was established.
pub fn try_dispatch(cli: &Cli) -> Result<Option<i32>> {
    let Ok(mut stream) = transport::connect() else {
        return Ok(None);
    };

    let req = Request {
        cli: cli.clone(),
        debug: std::env::var_os("TINYSNAP_DEBUG").is_some(),
    };
    write_msg(&mut stream, &req)?;
    let resp: Response = read_msg(&mut stream)?;

    if !resp.stdout.is_empty() {
        let _ = std::io::stdout().write_all(&resp.stdout);
    }
    if !resp.stderr.is_empty() {
        let _ = std::io::stderr().write_all(resp.stderr.as_bytes());
    }
    Ok(Some(resp.exit_code))
}
