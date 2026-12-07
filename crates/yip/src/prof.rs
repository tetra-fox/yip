//! per-request timing prints, gated by the `yip_prof` cfg
//!
//! see [build.rs](../build.rs) for the cfg. they print where the
//! measurements are taken (the daemon's `handle_request`, the one-shot's
//! `screenshot`). the only piece the two share is the duration-to-ms
//! helper

#[cfg(yip_prof)]
pub(crate) fn ms(a: std::time::Instant, b: std::time::Instant) -> f64 {
  (b - a).as_secs_f64() * 1000.0
}
