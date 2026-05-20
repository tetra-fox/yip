//! per-request timing prints, gated by the `awrf_prof` cfg (see
//! [build.rs](../build.rs)). emit sites live where the measurements
//! are taken (daemon's `handle_request`, one-shot's `main`); the only
//! piece shared between them is the duration-to-ms helper

#[cfg(awrf_prof)]
pub(crate) fn ms(a: std::time::Instant, b: std::time::Instant) -> f64 {
    (b - a).as_secs_f64() * 1000.0
}
