//! tracing-subscriber init. one entry point so the env-var vs -v
//! precedence and the formatter config live in exactly one place;
//! callers (one-shot main, daemon main) just hand over the cli's
//! verbosity count

use tracing_subscriber::EnvFilter;

/// install the global tracing subscriber. precedence: if `RUST_LOG` is
/// set the user wins (lets power users do per-module filtering like
/// `RUST_LOG=awrf::capture=trace`); otherwise `verbosity` from the cli's
/// `-v` counted flag picks the level:
///
/// - 0 (default): warn  -- quiet, only warnings and errors
/// - 1 (-v):      info  -- adds "daemon listening", capture-side summaries
/// - 2 (-vv):     debug -- adds the per-frame diagnostics
/// - 3+ (-vvv+):  trace -- every wayland event we currently log
///
/// the filter is always scoped to this crate so dependencies (wgpu,
/// wayland-client, etc.) don't dump their own internal logs into our
/// stderr at debug level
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
        .without_time()
        .compact()
        .try_init();
}
