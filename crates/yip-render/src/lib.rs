//! everything yip draws or encodes: the warmed wgpu device, the interactive
//! picker, the stitch that composites captures into one image, and PNG output

#[cfg(target_os = "linux")]
pub mod frames;
pub mod gpu;
pub mod output;
#[cfg(target_os = "linux")]
pub mod overlay;
pub mod picker;
pub mod png;
pub mod stitch;
