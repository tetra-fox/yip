//! tracing-subscriber init
//!
//! one entry point so the env-var vs -v precedence and formatter config
//! live in one place

use tracing_subscriber::EnvFilter;
use tracing_subscriber::fmt::format::FmtSpan;

/// installs the global tracing subscriber
///
/// `RUST_LOG` wins if set (allows per-crate filtering like
/// `RUST_LOG=yip_capture=trace`). otherwise the `-v` count picks the
/// level:
///
/// - 0 (default): warn
/// - 1 (-v):      info
/// - 2 (-vv):     debug
/// - 3+ (-vvv+):  trace
///
/// a span prints one `close` line with its `time.busy` and `time.idle`
/// when it ends, so the debug-level phase spans time each capture at -vv.
///
/// the `yip` directive keeps dependencies' logs out of stderr. it also
/// covers yip_capture, yip_render and yip_rec, since EnvFilter matches
/// targets by prefix
pub(crate) fn init(verbosity: u8) {
  let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| {
    let level = match verbosity {
      0 => "warn",
      1 => "info",
      2 => "debug",
      _ => "trace",
    };
    EnvFilter::new(format!("{}={level}", env!("CARGO_CRATE_NAME")))
  });
  tracing_subscriber::fmt()
    .with_env_filter(filter)
    .with_writer(std::io::stderr)
    .with_span_events(FmtSpan::CLOSE)
    // colors only on a tty, so redirected logs stay grep-able
    .with_ansi(std::io::IsTerminal::is_terminal(&std::io::stderr()))
    // no timestamps. without_time() would also drop the span timings
    .with_timer(())
    .compact()
    .init();
}
