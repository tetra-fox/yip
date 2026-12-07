// final-stitch shader: copy a sub-rect of a source monitor texture into
// the destination. one draw per intersecting placement; the per-quad
// uniform encodes the destination clip-space rect and the source UV rect

struct Uniforms {
    // (clip_x_left, clip_y_top, clip_x_right, clip_y_bottom)
    dst_clip: vec4<f32>,
    // (u_left, v_top, u_right, v_bottom) in 0..1
    src_uv: vec4<f32>,
    // nonzero samples with u and v swapped, for a rotated source
    swap_axes: u32,
};

@group(0) @binding(0) var t: texture_2d<f32>;
@group(0) @binding(1) var s: sampler;
@group(0) @binding(2) var<uniform> u: Uniforms;

struct VertexOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs_main(@builtin(vertex_index) idx: u32) -> VertexOut {
    // triangle-strip vertex order: TL, TR, BL, BR
    var corner_x = array<f32, 4>(0.0, 1.0, 0.0, 1.0);
    var corner_y = array<f32, 4>(0.0, 0.0, 1.0, 1.0);
    let cx = corner_x[idx];
    let cy = corner_y[idx];
    let clip_x = mix(u.dst_clip.x, u.dst_clip.z, cx);
    let clip_y = mix(u.dst_clip.y, u.dst_clip.w, cy);
    let c = select(vec2<f32>(cx, cy), vec2<f32>(cy, cx), u.swap_axes != 0u);
    let uv_x = mix(u.src_uv.x, u.src_uv.z, c.x);
    let uv_y = mix(u.src_uv.y, u.src_uv.w, c.y);
    var out: VertexOut;
    out.pos = vec4<f32>(clip_x, clip_y, 0.0, 1.0);
    out.uv = vec2<f32>(uv_x, uv_y);
    return out;
}

@fragment
fn fs_main(in: VertexOut) -> @location(0) vec4<f32> {
    // force opaque alpha: XRGB / XBGR sources have an undefined X byte the
    // dmabuf import samples as alpha (most compositors fill 0xff, but the
    // spec doesn't require it). ARGB / ABGR alpha is dropped too, matching
    // the shm path, which sets alpha to 0xff in decode_to_rgba
    return vec4<f32>(textureSample(t, s, in.uv).rgb, 1.0);
}
