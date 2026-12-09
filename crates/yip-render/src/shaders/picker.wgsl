struct Uniforms {
    selection_min: vec2<f32>,
    selection_max: vec2<f32>,
    has_selection: u32,
    edges: u32,
    // 1.0 / window physical size, so a 1px border is a half-pixel UV
    // half-thickness per side regardless of aspect ratio
    pixel_size: vec2<f32>,
    // top-left of the tooltip box, in UV (0..1). the CPU snaps it to a
    // whole pixel, so tooltip texels land 1:1 on the screen
    tooltip_origin: vec2<f32>,
    // tooltip box size in UV, the drawn part of the tooltip texture
    tooltip_size: vec2<f32>,
    // 0 or 1. cheap early-out for the common no-tooltip case
    tooltip_visible: u32,
    // magnifier: nearest-neighbor zoom of a small source-pixel square
    // around the cursor. visible only on the window containing the cursor
    magnifier_visible: u32,
    // side of the source square in source pixels (9 -> 9x9)
    magnifier_viewport_pixels: u32,
    _pad: u32,
    // box position on screen in window UV (top-left, then size)
    magnifier_origin: vec2<f32>,
    magnifier_size: vec2<f32>,
    // cursor in screenshot-texture pixel coords. floor() of this is the
    // center texel. we offset out from there per magnifier cell
    magnifier_cursor_px: vec2<f32>,
    // 1 = the base scene is the frozen capture (screenshots). 0 = the
    // base is the live desktop showing through (recording), where the
    // dim becomes a translucent black overlay and the magnifier zooms
    // live screencopy pixels written into the texture by the backend
    freeze: u32,
    // whole-overlay fade-in, 0..1. cross-fades the picker output over the
    // plain frozen sample so the dim + chrome ease in like a window opening.
    // 1.0 where a compositor already animates the window (wayland)
    fade: f32,
    // the selection border and magnifier frame. linear rgb, straight alpha
    border_color: vec4<f32>,
    // the shade outside the selection. linear rgb, straight alpha
    dim_color: vec4<f32>,
};

@group(0) @binding(0) var t: texture_2d<f32>;
@group(0) @binding(1) var s: sampler;
@group(0) @binding(2) var<uniform> u: Uniforms;
// the tooltip as drawn on the CPU: sRGB, straight alpha
@group(1) @binding(0) var tooltip: texture_2d<f32>;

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

// returns alpha=0 where the fragment is outside the tooltip, else the
// tooltip texel
fn tooltip_color(frag_uv: vec2<f32>) -> vec4<f32> {
    if u.tooltip_visible == 0u {
        return vec4<f32>(0.0);
    }
    let local_uv = frag_uv - u.tooltip_origin;
    if local_uv.x < 0.0 || local_uv.y < 0.0 ||
        local_uv.x >= u.tooltip_size.x || local_uv.y >= u.tooltip_size.y {
        return vec4<f32>(0.0);
    }
    // window-local physical pixels (pixel_size = 1/window_size)
    let local_px = local_uv / u.pixel_size;
    return textureLoad(tooltip, vec2<i32>(floor(local_px)), 0);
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
        return vec4<f32>(u.border_color.rgb, 1.0);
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
        // dim overlay, a known blend. undo it to recover the true pixel,
        // except inside the selection where the overlay is clear. the
        // division scales the capture's rounding error by 1/(1 - dim alpha).
        // a texel on the 1px selection border shows the blown-out line
        // color, the chrome really on screen there
        if u.freeze == 0u {
            let tex_uv = (sample_texel + vec2<f32>(0.5, 0.5)) / tex_dims;
            let inside = u.has_selection == 1u &&
                all(tex_uv >= u.selection_min) && all(tex_uv <= u.selection_max);
            if !inside {
                let d = u.dim_color;
                let undimmed = (color.rgb - d.rgb * d.a) / (1.0 - d.a);
                color = vec4<f32>(clamp(undimmed, vec3<f32>(0.0), vec3<f32>(1.0)), 1.0);
            }
        }
    }

    // position inside this cell, reused for the center outline, grid
    // lines, and accent emphasis
    let in_cell = local_px - pixel_in_view * cell_size;
    let is_center = pixel_in_view.x == half && pixel_in_view.y == half;
    // center outline takes priority. return early so grid lines don't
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

    // 1-physical-pixel grid lines on the top and left of each cell, so
    // neighbors share one line. brighter and yellow along the accent row and
    // column to sight against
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
    // the sample always runs so control flow stays uniform. the live
    // picker binds a 1x1 dummy texture, or the magnifier's write target
    // when it has a live magnifier
    let frozen = u.freeze == 1u;
    let color = select(vec4<f32>(0.0), sampled, frozen);
    let d = u.dim_color;
    let dim = select(
        // premultiplied: rgb rides the alpha
        vec4<f32>(d.rgb * d.a, d.a),
        vec4<f32>(mix(sampled.rgb, d.rgb, d.a), 1.0),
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
            base = vec4<f32>(u.border_color.rgb, 1.0);
        } else if inside {
            base = color;
        } else {
            base = dim;
        }
    }

    // tooltip first, then magnifier on top (live source pixels beat the
    // duplicate cursor-coord readout where they overlap)
    let tt = tooltip_color(in.uv);
    // premultiplied over. base is premultiplied, translucent on the live
    // desktop, and the tooltip's rounded corners let it show through
    let over = vec4<f32>(tt.rgb * tt.a, tt.a) + base * (1.0 - tt.a);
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
