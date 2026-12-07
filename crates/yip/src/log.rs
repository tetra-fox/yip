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
/// an invalid `RUST_LOG` directive is reported on stderr and skipped. when
/// none is valid, the `-v` level applies
///
/// a span prints one `close` line with its `time.busy` and `time.idle`
/// when it ends, so the debug-level phase spans time each capture at -vv.
/// from -vv, or with `RUST_LOG`, each line also names its source file and
/// line
///
/// the `yip` directive keeps dependencies' logs out of stderr. it also
/// covers yip_capture, yip_render and yip_rec, since EnvFilter matches
/// targets by prefix
pub(crate) fn init(verbosity: u8) {
  let level = match verbosity {
    0 => "warn",
    1 => "info",
    2 => "debug",
    _ => "trace",
  };
  let filter = EnvFilter::builder()
    .with_default_directive(
      format!("{}={level}", env!("CARGO_CRATE_NAME"))
        .parse()
        .expect("crate-level directive parses"),
    )
    .from_env_lossy();
  // the source location is for whoever is debugging. a user's warn line
  // stays short
  let located =
    std::env::var_os(EnvFilter::DEFAULT_ENV).is_some_and(|v| !v.is_empty()) || verbosity >= 2;
  tracing_subscriber::fmt()
    .with_env_filter(filter)
    .with_writer(std::io::stderr)
    .with_span_events(FmtSpan::CLOSE)
    // colors only on a tty, so redirected logs stay grep-able
    .with_ansi(std::io::IsTerminal::is_terminal(&std::io::stderr()))
    // no timestamps. the format's own without_time() keeps the span timings
    // that the layer's without_time() would drop, and leaves no empty column
    .event_format(
      tracing_subscriber::fmt::format()
        .compact()
        .without_time()
        .with_file(located)
        .with_line_number(located),
    )
    .init();
}
