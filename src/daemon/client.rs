use std::io::Write;

use anyhow::Result;

use crate::cli::Cli;

use super::transport;
use super::{Request, read_response, write_msg};

/// try to dispatch through a running daemon. returns `Ok(Some(exit_code))` if
/// the daemon handled the request, `Ok(None)` if no daemon is reachable (caller
/// should fall back to in-process), or `Err` on protocol/transport failure
/// after a connection was established
pub fn try_dispatch(cli: &Cli) -> Result<Option<i32>> {
    let Ok(mut stream) = transport::connect() else {
        return Ok(None);
    };

    let req = Request {
        cli: cli.clone(),
        debug: std::env::var_os("AWRF_DEBUG").is_some(),
    };
    write_msg(&mut stream, &req)?;

    // stream the response straight to stdout. for `-o -` the daemon's
    // payload is a large PNG; piping it directly avoids materializing
    // ~20+ MB in client memory
    let stdout = std::io::stdout();
    let mut stdout = stdout.lock();
    let resp = read_response(&mut stream, &mut stdout)?;
    if !resp.stderr.is_empty() {
        let _ = std::io::stderr().write_all(resp.stderr.as_bytes());
    }
    Ok(Some(resp.exit_code))
}
