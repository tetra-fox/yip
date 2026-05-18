struct Uniforms {
    selection_min: vec2<f32>,
    selection_max: vec2<f32>,
    has_selection: u32,
    edges: u32,
    // 1.0 / window physical size, so we can express a 1-pixel border as
    // a half-pixel UV half-thickness on each side. lets the border be exactly
    // 1px on any window aspect ratio.
    pixel_size: vec2<f32>,
    // top-left of the tooltip box, in UV (0..1).
    tooltip_origin: vec2<f32>,
    // tooltip box size in UV.
    tooltip_size: vec2<f32>,
    // number of glyphs the CPU encoded in tooltip_glyphs_*. 0..16.
    tooltip_count: u32,
    // 0 or 1. cheap early-out for the common no-tooltip case.
    tooltip_visible: u32,
    // 4 glyph indices per u32, 8 bits each, little-endian. Glyph id is an
    // index into the FONT table below (0..12), or 0xFF for "skip" (not used
    // since tooltip_count truncates the range; kept for sentinel safety).
    tooltip_glyphs_0: u32,
    tooltip_glyphs_1: u32,
    tooltip_glyphs_2: u32,
    tooltip_glyphs_3: u32,
    // physical pixels per font-bitmap pixel. CPU scales by the per-output
    // physical/logical ratio so apparent size is the same across displays.
    tooltip_font_scale: f32,
    tooltip_count2: u32,
    // Second-line glyphs (4 packed per u32). Active only when
    // tooltip_count2 > 0. Used for the "W x H" line in drag mode.
    tooltip_glyphs2_0: u32,
    tooltip_glyphs2_1: u32,
    tooltip_glyphs2_2: u32,
    tooltip_glyphs2_3: u32,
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
    var positions = array<vec2<f32>, 4>(
        vec2<f32>(-1.0, -1.0),
        vec2<f32>( 1.0, -1.0),
        vec2<f32>(-1.0,  1.0),
        vec2<f32>( 1.0,  1.0),
    );
    var uvs = array<vec2<f32>, 4>(
        vec2<f32>(0.0, 1.0),
        vec2<f32>(1.0, 1.0),
        vec2<f32>(0.0, 0.0),
        vec2<f32>(1.0, 0.0),
    );
    var out: VertexOut;
    out.pos = vec4<f32>(positions[idx], 0.0, 1.0);
    out.uv = uvs[idx];
    return out;
}

const DIM_FACTOR: f32 = 0.35;

// 5x7 bitmap font. Glyph id -> 7 row values, each row is 5 LSBs of a u32.
// Leftmost pixel is bit 4. Order: 0..9, 'x', ',', ' ', '-'.
const FONT: array<u32, 98> = array<u32, 98>(
    // '0'
    0x0eu, 0x11u, 0x13u, 0x15u, 0x19u, 0x11u, 0x0eu,
    // '1'
    0x04u, 0x0cu, 0x04u, 0x04u, 0x04u, 0x04u, 0x0eu,
    // '2'
    0x0eu, 0x11u, 0x01u, 0x02u, 0x04u, 0x08u, 0x1fu,
    // '3'
    0x1fu, 0x01u, 0x02u, 0x06u, 0x01u, 0x11u, 0x0eu,
    // '4'
    0x02u, 0x06u, 0x0au, 0x12u, 0x1fu, 0x02u, 0x02u,
    // '5'
    0x1fu, 0x10u, 0x1eu, 0x01u, 0x01u, 0x11u, 0x0eu,
    // '6'
    0x06u, 0x08u, 0x10u, 0x1eu, 0x11u, 0x11u, 0x0eu,
    // '7'
    0x1fu, 0x01u, 0x02u, 0x04u, 0x08u, 0x08u, 0x08u,
    // '8'
    0x0eu, 0x11u, 0x11u, 0x0eu, 0x11u, 0x11u, 0x0eu,
    // '9'
    0x0eu, 0x11u, 0x11u, 0x0fu, 0x01u, 0x02u, 0x0cu,
    // 'x'
    0x00u, 0x00u, 0x11u, 0x0au, 0x04u, 0x0au, 0x11u,
    // ','
    0x00u, 0x00u, 0x00u, 0x00u, 0x00u, 0x04u, 0x08u,
    // ' '
    0x00u, 0x00u, 0x00u, 0x00u, 0x00u, 0x00u, 0x00u,
    // '-'
    0x00u, 0x00u, 0x00u, 0x0eu, 0x00u, 0x00u, 0x00u,
);
const GLYPH_COUNT: u32 = 14u;

const TEXT_COLOR: vec4<f32> = vec4<f32>(1.0, 1.0, 1.0, 1.0);
const TOOLTIP_BG: vec4<f32> = vec4<f32>(0.0, 0.0, 0.0, 0.85);

fn unpack_glyph(line: u32, idx: u32) -> u32 {
    let packed_idx = idx / 4u;
    let byte_pos = (idx % 4u) * 8u;
    var packed: u32 = 0u;
    if (line == 0u) {
        if (packed_idx == 0u) { packed = u.tooltip_glyphs_0; }
        else if (packed_idx == 1u) { packed = u.tooltip_glyphs_1; }
        else if (packed_idx == 2u) { packed = u.tooltip_glyphs_2; }
        else { packed = u.tooltip_glyphs_3; }
    } else {
        if (packed_idx == 0u) { packed = u.tooltip_glyphs2_0; }
        else if (packed_idx == 1u) { packed = u.tooltip_glyphs2_1; }
        else if (packed_idx == 2u) { packed = u.tooltip_glyphs2_2; }
        else { packed = u.tooltip_glyphs2_3; }
    }
    return (packed >> byte_pos) & 0xffu;
}

// Returns alpha=0 if the fragment is NOT covered by the tooltip (caller
// uses base color); otherwise the color to draw.
fn tooltip_color(frag_uv: vec2<f32>) -> vec4<f32> {
    if (u.tooltip_visible == 0u) {
        return vec4<f32>(0.0);
    }
    let local_uv = frag_uv - u.tooltip_origin;
    if (local_uv.x < 0.0 || local_uv.y < 0.0 ||
        local_uv.x >= u.tooltip_size.x || local_uv.y >= u.tooltip_size.y)
    {
        return vec4<f32>(0.0);
    }
    // convert UV to window-local physical pixels (pixel_size = 1/window_size).
    let local_px = local_uv / u.pixel_size;
    let size_px = u.tooltip_size / u.pixel_size;

    let font_scale = u.tooltip_font_scale;
    let glyph_w = 5.0 * font_scale;
    let glyph_h = 7.0 * font_scale;
    let glyph_spacing = 1.0 * font_scale;
    let pad = 4.0 * font_scale;
    let border = font_scale;

    // 1-font-pixel white border
    if (local_px.x < border || local_px.y < border ||
        local_px.x >= size_px.x - border ||
        local_px.y >= size_px.y - border)
    {
        return TEXT_COLOR;
    }

    let text_px = local_px - vec2<f32>(pad, pad);
    let cell_w = glyph_w + glyph_spacing;
    // Vertical line resolution: line 0 is rows [0, glyph_h); the optional
    // line 1 sits below a 1-font-pixel gap at [glyph_h + font_scale, 2*glyph_h + font_scale).
    let line_gap = font_scale;
    var line: u32 = 0u;
    var row_y: f32 = 0.0;
    var line_count: u32 = 0u;
    if (text_px.y >= 0.0 && text_px.y < glyph_h) {
        line = 0u;
        row_y = text_px.y;
        line_count = u.tooltip_count;
    } else if (u.tooltip_count2 > 0u
        && text_px.y >= glyph_h + line_gap
        && text_px.y < 2.0 * glyph_h + line_gap)
    {
        line = 1u;
        row_y = text_px.y - glyph_h - line_gap;
        line_count = u.tooltip_count2;
    } else {
        return TOOLTIP_BG;
    }

    if (text_px.x < 0.0) {
        return TOOLTIP_BG;
    }
    let glyph_idx = u32(floor(text_px.x / cell_w));
    if (glyph_idx >= line_count) {
        return TOOLTIP_BG;
    }
    let in_cell = text_px.x - f32(glyph_idx) * cell_w;
    if (in_cell >= glyph_w) {
        return TOOLTIP_BG;
    }

    let glyph_id = unpack_glyph(line, glyph_idx);
    if (glyph_id >= GLYPH_COUNT) {
        return TOOLTIP_BG;
    }
    // Nearest-neighbor sample. CPU snaps font_scale to an integer and the
    // tooltip origin to integer physical pixels, so each font pixel always
    // covers exactly N screen pixels — edges land cleanly, no AA needed,
    // text stays crisp.
    let col = u32(floor(in_cell / font_scale));
    let row = u32(floor(row_y / font_scale));
    if (col >= 5u || row >= 7u) {
        return TOOLTIP_BG;
    }
    let row_bits = FONT[glyph_id * 7u + row];
    let on = ((row_bits >> (4u - col)) & 1u) != 0u;
    return select(TOOLTIP_BG, TEXT_COLOR, on);
}

@fragment
fn fs_main(in: VertexOut) -> @location(0) vec4<f32> {
    let color = textureSample(t, s, in.uv);
    let dim = vec4<f32>(color.rgb * DIM_FACTOR, 1.0);
    var base: vec4<f32>;
    if (u.has_selection == 0u) {
        base = dim;
    } else {
        let inside = all(in.uv >= u.selection_min) && all(in.uv <= u.selection_max);
        let hpx = u.pixel_size * 0.5;
        let lo = u.selection_min - hpx;
        let hi = u.selection_max + hpx;
        let in_y_strip = in.uv.y >= lo.y && in.uv.y <= hi.y;
        let in_x_strip = in.uv.x >= lo.x && in.uv.x <= hi.x;
        let near_left   = in.uv.x >= u.selection_min.x - hpx.x && in.uv.x <= u.selection_min.x + hpx.x;
        let near_right  = in.uv.x >= u.selection_max.x - hpx.x && in.uv.x <= u.selection_max.x + hpx.x;
        let near_top    = in.uv.y >= u.selection_min.y - hpx.y && in.uv.y <= u.selection_min.y + hpx.y;
        let near_bottom = in.uv.y >= u.selection_max.y - hpx.y && in.uv.y <= u.selection_max.y + hpx.y;
        let on_edge =
            (((u.edges & 1u) != 0u) && near_left   && in_y_strip) ||
            (((u.edges & 2u) != 0u) && near_right  && in_y_strip) ||
            (((u.edges & 4u) != 0u) && near_top    && in_x_strip) ||
            (((u.edges & 8u) != 0u) && near_bottom && in_x_strip);
        if (on_edge) {
            base = TEXT_COLOR;
        } else if (inside) {
            base = color;
        } else {
            base = dim;
        }
    }

    // overlay tooltip on top
    let tt = tooltip_color(in.uv);
    if (tt.a == 0.0) {
        return base;
    }
    // straight over composite (TEXT_COLOR is opaque, TOOLTIP_BG is 0.85)
    return vec4<f32>(mix(base.rgb, tt.rgb, tt.a), 1.0);
}
