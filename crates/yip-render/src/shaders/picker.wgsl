struct Uniforms {
    selection_min: vec2<f32>,
    selection_max: vec2<f32>,
    has_selection: u32,
    edges: u32,
    // 1.0 / window physical size, so a 1px border is a half-pixel UV
    // half-thickness per side regardless of aspect ratio
    pixel_size: vec2<f32>,
    // top-left of the tooltip box, in UV (0..1)
    tooltip_origin: vec2<f32>,
    // tooltip box size in UV
    tooltip_size: vec2<f32>,
    // number of glyphs the CPU encoded in tooltip_glyphs_*. 0..16
    tooltip_count: u32,
    // 0 or 1. cheap early-out for the common no-tooltip case
    tooltip_visible: u32,
    // 4 glyph indices per u32, 8 bits each, little-endian. glyph id is an
    // index into the FONT table below (0..13)
    tooltip_glyphs_0: u32,
    tooltip_glyphs_1: u32,
    tooltip_glyphs_2: u32,
    tooltip_glyphs_3: u32,
    // physical pixels per font-bitmap pixel. CPU scales by the per-output
    // physical/logical ratio so apparent size is the same across displays
    tooltip_font_scale: f32,
    tooltip_count2: u32,
    // second-line glyphs (4 packed per u32), the "W x H" selection size
    // whenever a rect is shown. active only when tooltip_count2 > 0
    tooltip_glyphs2_0: u32,
    tooltip_glyphs2_1: u32,
    tooltip_glyphs2_2: u32,
    tooltip_glyphs2_3: u32,
    // magnifier: pixel-perfect (nearest-neighbor) zoom of a small
    // source-pixel square around the cursor. Visible only on the
    // window containing the cursor
    magnifier_visible: u32,
    // side of the source square in source pixels (9 -> 9x9)
    magnifier_viewport_pixels: u32,
    // Box position on screen, in window UV (top-left + size)
    magnifier_origin: vec2<f32>,
    magnifier_size: vec2<f32>,
    // cursor in screenshot-texture pixel coords. floor() of this is the
    // center texel. we offset out from there per magnifier cell
    magnifier_cursor_px: vec2<f32>,
    // 1 = the base scene is the frozen capture (screenshots); 0 = the
    // base is the live desktop showing through (recording), where the
    // dim becomes a translucent black overlay and the magnifier zooms
    // live screencopy pixels written into the texture by the backend
    freeze: u32,
    // whole-overlay fade-in, 0..1. cross-fades the picker output over the
    // plain frozen sample so the dim + chrome ease in like a window opening.
    // 1.0 where a compositor already animates the window (wayland)
    fade: f32,
    _pad1: u32,
    _pad2: u32,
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
        vec2<f32>(1.0, -1.0),
        vec2<f32>(-1.0, 1.0),
        vec2<f32>(1.0, 1.0),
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
// Leftmost pixel is bit 4. Order: 0..9, 'x', ',', ' ', '-'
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
    if line == 0u {
        if packed_idx == 0u { packed = u.tooltip_glyphs_0; }
        else if packed_idx == 1u { packed = u.tooltip_glyphs_1; }
        else if packed_idx == 2u { packed = u.tooltip_glyphs_2; }
        else { packed = u.tooltip_glyphs_3; }
    } else {
        if packed_idx == 0u { packed = u.tooltip_glyphs2_0; }
        else if packed_idx == 1u { packed = u.tooltip_glyphs2_1; }
        else if packed_idx == 2u { packed = u.tooltip_glyphs2_2; }
        else { packed = u.tooltip_glyphs2_3; }
    }
    return (packed >> byte_pos) & 0xffu;
}

// returns alpha=0 if the fragment is NOT covered by the tooltip (caller
// uses base color). otherwise the color to draw
fn tooltip_color(frag_uv: vec2<f32>) -> vec4<f32> {
    if u.tooltip_visible == 0u {
        return vec4<f32>(0.0);
    }
    let local_uv = frag_uv - u.tooltip_origin;
    if local_uv.x < 0.0 || local_uv.y < 0.0 ||
        local_uv.x >= u.tooltip_size.x || local_uv.y >= u.tooltip_size.y {
        return vec4<f32>(0.0);
    }
    // convert UV to window-local physical pixels (pixel_size = 1/window_size)
    let local_px = local_uv / u.pixel_size;
    let size_px = u.tooltip_size / u.pixel_size;

    let font_scale = u.tooltip_font_scale;
    let glyph_w = 5.0 * font_scale;
    let glyph_h = 7.0 * font_scale;
    let glyph_spacing = 1.0 * font_scale;
    let pad = 4.0 * font_scale;
    let border = font_scale;

    // 1-font-pixel white border
    if local_px.x < border || local_px.y < border ||
        local_px.x >= size_px.x - border ||
        local_px.y >= size_px.y - border {
        return TEXT_COLOR;
    }

    let text_px = local_px - vec2<f32>(pad, pad);
    let cell_w = glyph_w + glyph_spacing;
    // vertical line resolution: line 0 is rows [0, glyph_h). the optional
    // line 1 sits below a 1-font-pixel gap at [glyph_h + font_scale, 2*glyph_h + font_scale)
    let line_gap = font_scale;
    var line: u32 = 0u;
    var row_y: f32 = 0.0;
    var line_count: u32 = 0u;
    if text_px.y >= 0.0 && text_px.y < glyph_h {
        line = 0u;
        row_y = text_px.y;
        line_count = u.tooltip_count;
    } else if u.tooltip_count2 > 0u
        && text_px.y >= glyph_h + line_gap
        && text_px.y < 2.0 * glyph_h + line_gap {
        line = 1u;
        row_y = text_px.y - glyph_h - line_gap;
        line_count = u.tooltip_count2;
    } else {
        return TOOLTIP_BG;
    }

    if text_px.x < 0.0 {
        return TOOLTIP_BG;
    }
    let glyph_idx = u32(floor(text_px.x / cell_w));
    if glyph_idx >= line_count {
        return TOOLTIP_BG;
    }
    let in_cell = text_px.x - f32(glyph_idx) * cell_w;
    if in_cell >= glyph_w {
        return TOOLTIP_BG;
    }

    let glyph_id = unpack_glyph(line, glyph_idx);
    if glyph_id >= GLYPH_COUNT {
        return TOOLTIP_BG;
    }
    // nearest-neighbor sample. the CPU snaps font_scale and the tooltip
    // origin to integer physical pixels, so each font pixel covers exactly
    // N screen pixels and edges land cleanly without AA
    let col = u32(floor(in_cell / font_scale));
    let row = u32(floor(row_y / font_scale));
    if col >= 5u || row >= 7u {
        return TOOLTIP_BG;
    }
    let row_bits = FONT[glyph_id * 7u + row];
    let on = ((row_bits >> (4u - col)) & 1u) != 0u;
    return select(TOOLTIP_BG, TEXT_COLOR, on);
}

// alpha=0 if the fragment isn't covered by the magnifier, else the
// magnifier color. nearest-neighbor by construction (`textureLoad`
// ignores sampler filter). the center cell (the pixel under the cursor)
// gets a 1-physical-pixel red outline
fn magnifier_color(frag_uv: vec2<f32>) -> vec4<f32> {
    if u.magnifier_visible == 0u {
        return vec4<f32>(0.0);
    }
    let local_uv = frag_uv - u.magnifier_origin;
    if local_uv.x < 0.0 || local_uv.y < 0.0 ||
        local_uv.x >= u.magnifier_size.x || local_uv.y >= u.magnifier_size.y {
        return vec4<f32>(0.0);
    }
    let local_px = local_uv / u.pixel_size;
    let size_px = u.magnifier_size / u.pixel_size;

    // 1-physical-pixel white border around the magnifier box
    if local_px.x < 1.0 || local_px.y < 1.0 ||
        local_px.x >= size_px.x - 1.0 || local_px.y >= size_px.y - 1.0 {
        return TEXT_COLOR;
    }

    let n = f32(u.magnifier_viewport_pixels);
    // cell size in screen pixels (CPU snapped mag_size = cell * n, so
    // this divides cleanly and pixel boundaries land on integers)
    let cell_size = size_px / vec2<f32>(n, n);
    let pixel_in_view = floor(local_px / cell_size);   // 0..N-1
    let half = floor(n / 2.0);
    let offset_from_cursor = pixel_in_view - vec2<f32>(half, half);
    let center_texel = floor(u.magnifier_cursor_px);
    let sample_texel = center_texel + offset_from_cursor;

    let tex_dims = vec2<f32>(textureDimensions(t));
    var color: vec4<f32>;
    if sample_texel.x < 0.0 || sample_texel.y < 0.0 ||
        sample_texel.x >= tex_dims.x || sample_texel.y >= tex_dims.y {
        // outside the screenshot: black, not the clamped edge pixel
        color = vec4<f32>(0.0, 0.0, 0.0, 1.0);
    } else {
        color = textureLoad(t, vec2<i32>(sample_texel), 0);
        // live path: the screencopy region was captured through our own
        // dim overlay, a known multiply. divide it back out to recover the
        // true pixel, except inside the selection where the overlay is
        // clear. the division scales the capture's rounding error by
        // 1/DIM_FACTOR. a texel on the 1px selection border shows the
        // blown-out line color, the chrome really on screen there
        if u.freeze == 0u {
            let tex_uv = (sample_texel + vec2<f32>(0.5, 0.5)) / tex_dims;
            let inside = u.has_selection == 1u &&
                all(tex_uv >= u.selection_min) && all(tex_uv <= u.selection_max);
            if !inside {
                color = vec4<f32>(min(color.rgb / DIM_FACTOR, vec3<f32>(1.0)), 1.0);
            }
        }
    }

    // position inside this cell, reused for the center outline, grid
    // lines, and accent emphasis
    let in_cell = local_px - pixel_in_view * cell_size;
    let is_center = pixel_in_view.x == half && pixel_in_view.y == half;
    // center outline takes priority; return early so grid lines don't
    // overlay the red box
    if is_center {
        if in_cell.x < 1.0 || in_cell.y < 1.0 ||
            in_cell.x >= cell_size.x - 1.0 || in_cell.y >= cell_size.y - 1.0 {
            return vec4<f32>(1.0, 0.2, 0.2, 1.0);
        }
    }

    // subtle yellow wash on cells that share a row or column with the
    // center pixel -- the "+" crosshair through the magnifier
    let in_accent_row = pixel_in_view.y == half;
    let in_accent_col = pixel_in_view.x == half;
    let on_accent = in_accent_row || in_accent_col;
    if on_accent {
        color = vec4<f32>(mix(color.rgb, vec3<f32>(1.0, 0.9, 0.3), 0.18), 1.0);
    }

    // 1-physical-pixel grid lines on the top + left of each cell. Pair
    // boundaries collapse to a single line that way. Brighter / yellow
    // along the accent row+column so the user can sight against them
    if cell_size.x >= 3.0 && cell_size.y >= 3.0 {
        let on_grid = in_cell.x < 1.0 || in_cell.y < 1.0;
        if on_grid {
            let grid_alpha = select(0.22, 0.6, on_accent);
            let grid_rgb = select(
                vec3<f32>(1.0, 1.0, 1.0),
                vec3<f32>(1.0, 0.9, 0.3),
                on_accent,
            );
            color = vec4<f32>(mix(color.rgb, grid_rgb, grid_alpha), 1.0);
        }
    }
    return color;
}

@fragment
fn fs_main(in: VertexOut) -> @location(0) vec4<f32> {
    let sampled = textureSample(t, s, in.uv);
    // frozen: sample the capture, dim by darkening it. live: the
    // selection is fully transparent (desktop shows through) and the
    // dim is a translucent black overlay reaching the same brightness.
    // the sample always runs so control flow stays uniform; the live
    // picker binds a 1x1 dummy texture
    let frozen = u.freeze == 1u;
    let color = select(vec4<f32>(0.0), sampled, frozen);
    let dim = select(
        // premultiplied: rgb rides the alpha
        vec4<f32>(0.0, 0.0, 0.0, 1.0 - DIM_FACTOR),
        vec4<f32>(sampled.rgb * DIM_FACTOR, 1.0),
        frozen,
    );
    var base: vec4<f32>;
    if u.has_selection == 0u {
        base = dim;
    } else {
        let inside = all(in.uv >= u.selection_min) && all(in.uv <= u.selection_max);
        let hpx = u.pixel_size * 0.5;
        let lo = u.selection_min - hpx;
        let hi = u.selection_max + hpx;
        let in_y_strip = in.uv.y >= lo.y && in.uv.y <= hi.y;
        let in_x_strip = in.uv.x >= lo.x && in.uv.x <= hi.x;
        // edge tests in physical-pixel space, not UV: near 1.0 the UV
        // equality `uv == 1 - hpx` needs bit-exact GPU/CPU agreement that
        // f32 doesn't guarantee, dropping bottom/right edges of full-
        // display selections. pixel space has uniform precision and the
        // half-pixel bound catches the edge without an equality test
        let frag_px = in.uv / u.pixel_size;
        let sel_min_px = u.selection_min / u.pixel_size;
        let sel_max_px = u.selection_max / u.pixel_size;
        let near_left = abs(frag_px.x - sel_min_px.x) <= 0.501;
        let near_right = abs(frag_px.x - sel_max_px.x) <= 0.501;
        let near_top = abs(frag_px.y - sel_min_px.y) <= 0.501;
        let near_bottom = abs(frag_px.y - sel_max_px.y) <= 0.501;
        let on_edge = (((u.edges & 1u) != 0u) && near_left && in_y_strip) ||
            (((u.edges & 2u) != 0u) && near_right && in_y_strip) ||
            (((u.edges & 4u) != 0u) && near_top && in_x_strip) ||
            (((u.edges & 8u) != 0u) && near_bottom && in_x_strip);
        if on_edge {
            base = TEXT_COLOR;
        } else if inside {
            base = color;
        } else {
            base = dim;
        }
    }

    // tooltip first, then magnifier on top (live source pixels beat the
    // duplicate cursor-coord readout where they overlap)
    let tt = tooltip_color(in.uv);
    var over = base;
    if tt.a != 0.0 {
        // straight over composite (TEXT_COLOR is opaque, TOOLTIP_BG is 0.85)
        over = vec4<f32>(mix(base.rgb, tt.rgb, tt.a), 1.0);
    }
    let mag = magnifier_color(in.uv);
    var result: vec4<f32>;
    if mag.a == 0.0 {
        result = over;
    } else {
        result = vec4<f32>(mag.rgb, 1.0);
    }
    // fade the overlay in by cross-fading over the plain frozen sample. the
    // overlay is opaque (wgpu's transparent dx12 surface sets ALLOW_TEARING,
    // which composition swapchains reject), but the frozen capture is the
    // live desktop pixel-for-pixel at freeze time, so easing the dim + chrome
    // in over it reads as the window fading in. fade is 1.0 elsewhere, where
    // the compositor animates the window itself
    let plain = select(result, vec4<f32>(sampled.rgb, 1.0), u.freeze == 1u);
    return mix(plain, result, u.fade);
}
