//! test support: the `Uniforms` layout a WGSL shader declares
//!
//! a uniform struct is filled from rust and read by the shader, so the two
//! layouts must match byte for byte. a drift reads garbage with no error

use wgpu::naga;

/// returns each `Uniforms` member's name and byte offset, and the struct size
///
/// panics when the shader doesn't parse, validate or declare `Uniforms`
pub(crate) fn uniforms(shader: &str) -> (Vec<(String, usize)>, usize) {
  let module = naga::front::wgsl::parse_str(shader).expect("the shader parses");
  naga::valid::Validator::new(
    naga::valid::ValidationFlags::all(),
    naga::valid::Capabilities::all(),
  )
  .validate(&module)
  .expect("the shader validates");
  module
    .types
    .iter()
    .find_map(|(_, ty)| match &ty.inner {
      naga::TypeInner::Struct { members, span } if ty.name.as_deref() == Some("Uniforms") => {
        let fields = members
          .iter()
          // an unnamed member compares as "" and fails against the rust names
          .map(|m| (m.name.clone().unwrap_or_default(), m.offset as usize))
          .collect();
        Some((fields, *span as usize))
      }
      _ => None,
    })
    .expect("the shader declares Uniforms")
}
