//! tracing-subscriber init. one entry point so the env-var vs -v
//! precedence and formatter config live in one place

use tracing_subscriber::EnvFilter;

/// install the global tracing subscriber. `RUST_LOG` wins if set (allows
/// per-module filtering like `RUST_LOG=yip::capture=trace`); otherwise
/// the `-v` count picks the level:
///
/// - 0 (default): warn
/// - 1 (-v):      info
/// - 2 (-vv):     debug
/// - 3+ (-vvv+):  trace
///
/// the filter is scoped to this crate so dependencies don't dump their
/// own logs into our stderr
pub fn init(verbosity: u8) {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| {
        let level = match verbosity {
            0 => "warn",
            1 => "info",
            2 => "debug",
            _ => "trace",
        };
        EnvFilter::new(format!("{}={level}", env!("CARGO_CRATE_NAME")))
    });
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        // colors only on a tty; redirected logs stay grep-able
        .with_ansi(std::io::IsTerminal::is_terminal(&std::io::stderr()))
        .without_time()
        .compact()
        .try_init();
}
