//! yip's gpu and output side, shared by screenshots and recording
//!
//! - [`gpu`]: the warmed wgpu device
//! - [`picker`]: the interactive picker
//! - [`stitch`]: composites captures into one image
//! - [`frames`]: per-tick frame conversion for recording
//! - [`overlay`]: what the layer-shell overlays need from the compositor
//! - [`png`] and [`output`]: PNG encoding, and where an image or recording goes
//! - [`ui`]: the font, palette and shapes the on-screen chrome draws with

#[cfg(target_os = "linux")]
pub mod frames;
pub mod gpu;
pub mod output;
#[cfg(target_os = "linux")]
pub mod overlay;
pub mod picker;
pub mod png;
#[cfg(test)]
mod shader_layout;
pub mod stitch;
pub mod ui;
