// Draws triangles and sprites into GS local memory with the
// arithmetic of the CPU rasterizer (`ps2_gs::draw`): coverage from integer
// edge values, attributes from 16-bit fixed-point planes in wrapping i64,
// then the pixel pipeline in hardware order (`write_general`).
//
// One invocation owns one pixel and walks the batch's primitives in order,
// so blending and depth see the same sequence as on the CPU. A workgroup is
// an 8×8 tile. The pixels of a tile are visited by many invocations, but
// each writes only its own field of a word, with atomic AND/OR, because
// 16-bit pixels share words.
//
// A primitive is STRIDE words (see `encode` in draw.rs):
//   0..4   bounds: left, top, right, bottom (inclusive, i32)
//   4      1 for a triangle, 0 for a sprite
//   5..15  frame buffer, 15..25 depth buffer: base, width, table,
//          page_width_shift, page_height_shift, width_shift, unit_shift,
//          xor, shift, mask
//   25     frame format: 0 CT32, 1 CT24, 2 16-bit
//   26     frame mask
//   27     flags (see below)
//   28     alpha test: method | reference << 8 | fail << 16
//   29     depth test method (ZTST), 30 largest depth
//   31,32  ALPHA low and high words, 33 FOGCOL
//   34..55 three edges: start, step_x, step_y (i64 as low/high words),
//          top_left
//   55..109 nine planes: R, G, B, A, Z, fog, S, T, Q: origin, dx, dy (i64
//          each)
//   109..119 texture buffer (as the frame buffer), 119 source | tfx << 8,
//   120,121 TEXA low and high, 122 width, 123 height, 124..130 wrap mode,
//   min and max for U then V, 130,131 the LOD threshold (i64), 132 the
//   palette's number in `palettes`

struct Params {
    // The first pixel of the first tile, the tiles in a row and a column
    // of the batch, and the first row of tiles this dispatch covers.
    x: u32,
    y: u32,
    tiles_x: u32,
    tiles_y: u32,
    row: u32,
}

var<immediate> params: Params;

@group(0) @binding(0) var<storage, read_write> memory: array<atomic<u32>>;
@group(0) @binding(1) var<storage, read> tables: array<u32>;
@group(0) @binding(2) var<storage, read> prims: array<u32>;
@group(0) @binding(3) var<storage, read> palettes: array<u32>;
// For each tile of the batch (row-major) where its primitives start in
// the lists that follow the offsets, then the lists: primitive numbers in
// drawing order.
@group(0) @binding(4) var<storage, read> bins: array<u32>;
// The same local memory as `memory`, read plainly for texels (atomic
// loads are slower: on the UHD 630 about a tenth of the shader's time).
// That is safe because a batch never writes pages it samples
// (`GpuRenderer::queue` draws the batch first), and writes of earlier
// batches and uploads are behind barriers. Frame and depth reads stay
// atomic: an invocation reads words it and its neighbours write in the
// same dispatch.
@group(0) @binding(5) var<storage, read> texels: array<u32>;

const STRIDE: u32 = 136u;
const WORDS_IN_MEMORY: u32 = 1048576u;

const FLAG_ALPHA_TEST: u32 = 1u;
const FLAG_DATE: u32 = 2u;
const FLAG_DATM: u32 = 4u;
const FLAG_DEPTH_TEST: u32 = 8u;
const FLAG_DEPTH_WRITE: u32 = 16u;
const FLAG_FBA: u32 = 32u;
const FLAG_FOG: u32 = 64u;
const FLAG_BLEND: u32 = 128u;
const FLAG_PABE: u32 = 256u;
const FLAG_COLCLAMP: u32 = 512u;
const FLAG_TEXTURE: u32 = 1024u;
const FLAG_FST: u32 = 2048u;
const FLAG_TCC: u32 = 4096u;
const FLAG_BY_Q: u32 = 8192u;
const FLAG_MAGNIFY: u32 = 16384u;
const FLAG_MINIFY: u32 = 32768u;
// Colour, depth and fog that are the same over the primitive, precomputed
// at words 133, 134 and 135.
const FLAG_STILL_COLOUR: u32 = 65536u;
const FLAG_STILL_Z: u32 = 131072u;
const FLAG_STILL_FOG: u32 = 262144u;
// The edge values fit in 32 bits over the bounds; bits 20..28 say that
// plane 0..8 is in split form (see `split_value`).
const FLAG_NARROW_EDGES: u32 = 524288u;

fn signed(word: u32) -> i32 {
    return bitcast<i32>(word);
}

// Converting a u32 with its top bit set to i64 sign-extends it (on the
// devices tried), so the low word is assembled from 16-bit halves.
fn read_i64(at: u32) -> i64 {
    let low = prims[at];
    let high = (i64(signed(prims[at + 1u])) << 16u) | i64(low >> 16u);
    return (high << 16u) | i64(low & 65535u);
}

// While a line is being drawn, the step being plotted and the number of
// steps: its attributes are `origin + floor(change·step / steps)`.
var<private> line_step: i64;
var<private> line_steps: i64;
var<private> on_line: bool;

// Bit n set: plane n of the primitive being shaded is in split form
// (`split` in draw.rs): origin, dx and dy as high and low 16-bit parts.
var<private> narrow_planes: u32;

fn split_plane(n: u32) -> bool {
    return ((narrow_planes >> n) & 1u) != 0u;
}

// `value >> shift` (16 or 12) of the split plane at `at`, at pixel (x, y):
// the high parts' sum, which the encoder keeps in i32, plus the carry out
// of the low parts' sum, a u32 below 2^29. Exact, and no i64 (emulated on
// the GPUs this runs on).
fn split_value(at: u32, x: i32, y: i32, shift: u32) -> i32 {
    let high = signed(prims[at]) + signed(prims[at + 2u]) * x + signed(prims[at + 4u]) * y;
    let low = prims[at + 1u] + prims[at + 3u] * u32(x) + prims[at + 5u] * u32(y);
    return (high << (16u - shift)) + i32(low >> shift);
}

// Attribute n (planes start at `a`) at pixel (x, y), its integer part
// clamped to 0..=limit.
fn attribute_at(a: u32, n: u32, x: i32, y: i32, limit: u32) -> u32 {
    if (split_plane(n)) {
        let value = split_value(a + n * 6u, x, y, 16u);
        if (value < 0) {
            return 0u;
        }
        return min(u32(value), limit);
    }
    return whole(plane(a, n, x, y), limit);
}

// Attribute n (planes start at `a`) of a plane not in split form at pixel
// (x, y) of the primitive (origin + dx·x + dy·y, wrapping) or at the step
// of the line.
fn plane(a: u32, n: u32, x: i32, y: i32) -> i64 {
    let at = a + n * 6u;
    if (on_line) {
        if (line_steps == i64(0)) {
            return read_i64(at);
        }
        return read_i64(at) + floor_div(read_i64(at + 2u) * line_step, line_steps);
    }
    return read_i64(at) + read_i64(at + 2u) * i64(x) + read_i64(at + 4u) * i64(y);
}

// The integer part of a 16-bit fixed-point value, clamped to 0..=limit.
fn whole(fixed: i64, limit: u32) -> u32 {
    let value = fixed >> 16u;
    if (value < i64(0)) {
        return 0u;
    }
    // Compared as u32 halves: i64(u32) would sign-extend large limits.
    if ((value >> 32u) != i64(0)) {
        return limit;
    }
    let low = u32(value & i64(65535)) | (u32((value >> 16u) & i64(65535)) << 16u);
    return min(low, limit);
}

// The word holding pixel `at` of the buffer described at prims[b..], and
// the bit position of its field (as `locate` in _pixels.wgsl).
fn locate_in(b: u32, at: vec2<u32>) -> vec2<u32> {
    let width = prims[b + 1u];
    let table = prims[b + 2u];
    let page_width_shift = prims[b + 3u];
    let page_height_shift = prims[b + 4u];
    let width_shift = prims[b + 5u];
    let unit_shift = prims[b + 6u];
    let page_width = 1u << page_width_shift;
    let row = at.y & ((1u << page_height_shift) - 1u);
    let pages = (at.y >> page_height_shift) * (width >> width_shift);
    let base = (prims[b] + pages * 32u) << (6u + unit_shift);
    let page = at.x >> page_width_shift;
    let column = at.x & (page_width - 1u);
    let offset = tables[table + row * page_width + column];
    var unit = base + (page << (11u + unit_shift)) + offset;
    unit = (unit & ((WORDS_IN_MEMORY << unit_shift) - 1u)) ^ prims[b + 7u];
    let sub = unit & ((1u << unit_shift) - 1u);
    return vec2<u32>(unit >> unit_shift, (sub << (5u - unit_shift)) + prims[b + 8u]);
}

fn read_pixel(b: u32, at: vec2<u32>) -> u32 {
    return read_at(b, locate_in(b, at));
}

// The pixel of the buffer at prims[b..] at `place` (from `locate_in`).
fn read_at(b: u32, place: vec2<u32>) -> u32 {
    return (atomicLoad(&memory[place.x]) >> place.y) & prims[b + 9u];
}

// Writes `value` to the bits not set in `keep` of the pixel at `place`.
fn write_at(b: u32, place: vec2<u32>, value: u32, keep: u32) {
    let field = prims[b + 9u] & ~keep;
    if (field == 0u) {
        return;
    }
    if (field == 0xffffffffu) {
        // The pixel is the whole word: one store instead of two updates.
        atomicStore(&memory[place.x], value);
        return;
    }
    atomicAnd(&memory[place.x], ~(field << place.y));
    atomicOr(&memory[place.x], (value & field) << place.y);
}

fn alpha_test(method: u32, alpha: u32, reference: u32) -> bool {
    switch (method & 7u) {
        case 0u: { return false; }
        case 1u: { return true; }
        case 2u: { return alpha < reference; }
        case 3u: { return alpha <= reference; }
        case 4u: { return alpha == reference; }
        case 5u: { return alpha >= reference; }
        case 6u: { return alpha > reference; }
        default: { return alpha != reference; }
    }
}

fn depth_test(method: u32, z: u32, stored: u32) -> bool {
    switch (method & 3u) {
        case 0u: { return false; }
        case 1u: { return true; }
        case 2u: { return z >= stored; }
        default: { return z > stored; }
    }
}

fn fog_channel(rgba: u32, f: u32, fogcol: u32, shift: u32) -> u32 {
    let fog = i32((fogcol >> shift) & 255u);
    let colour = i32((rgba >> shift) & 255u);
    return u32((fog + (((colour - fog) * i32(f)) >> 8u)) & 255) << shift;
}

fn fogged(rgba: u32, f: u32, fogcol: u32) -> u32 {
    return fog_channel(rgba, f, fogcol, 0u) | fog_channel(rgba, f, fogcol, 8u)
        | fog_channel(rgba, f, fogcol, 16u) | (rgba & 0xff000000u);
}

fn blend_select(select: u32, source: u32, destination: u32, shift: u32) -> i32 {
    switch (select & 3u) {
        case 0u: { return i32((source >> shift) & 255u); }
        case 1u: { return i32((destination >> shift) & 255u); }
        default: { return 0; }
    }
}

fn blend_channel(source: u32, destination: u32, alpha: u32, c: i32, clamp_: bool, shift: u32) -> u32 {
    let a = blend_select(alpha, source, destination, shift);
    let b = blend_select(alpha >> 2u, source, destination, shift);
    let d = blend_select(alpha >> 6u, source, destination, shift);
    var value = (((a - b) * c) >> 7u) + d;
    if (clamp_) {
        value = clamp(value, 0, 255);
    } else {
        value = value & 255;
    }
    return u32(value) << shift;
}

fn blend(source: u32, destination: u32, alpha_low: u32, alpha_high: u32, clamp_: bool) -> u32 {
    var c = i32(source >> 24u);
    switch ((alpha_low >> 4u) & 3u) {
        case 0u: { c = i32(source >> 24u); }
        case 1u: { c = i32(destination >> 24u); }
        default: { c = i32(alpha_high & 255u); }
    }
    return blend_channel(source, destination, alpha_low, c, clamp_, 0u)
        | blend_channel(source, destination, alpha_low, c, clamp_, 8u)
        | blend_channel(source, destination, alpha_low, c, clamp_, 16u)
        | (source & 0xff000000u);
}

// A stored frame pixel as packed RGBA for blending.
fn expand_frame(stored: u32, kind: u32) -> u32 {
    if (kind == 0u) {
        return stored;
    }
    if (kind == 1u) {
        return (stored & 0x00ffffffu) | 0x80000000u;
    }
    return ((stored & 0x1fu) << 3u) | ((stored & 0x3e0u) << 6u)
        | ((stored & 0x7c00u) << 9u) | ((stored & 0x8000u) << 16u);
}

fn to_16(colour: u32) -> u32 {
    return ((colour >> 3u) & 0x1fu) | ((colour >> 6u) & 0x3e0u)
        | ((colour >> 9u) & 0x7c00u) | ((colour >> 16u) & 0x8000u);
}


// ---- Texturing (ps2_gs::texture) ----

// floor(a / b) exactly; a zero b gives a huge value of a's sign.
//
// 64-bit division is very slow on the GPUs this runs on (it dominated
// textured drawing), so: an f32 estimate, refined by f32 divisions of the
// remainder (each makes the error about 2^23 times smaller, so three reach
// zero from any 64-bit start), then a fix-up to 0 <= remainder < divisor.
fn floor_div(a: i64, b: i64) -> i64 {
    if (b == i64(0)) {
        if (a > i64(0)) {
            return i64(1) << 40u;
        }
        if (a < i64(0)) {
            return -(i64(1) << 40u);
        }
        return i64(0);
    }
    var n = a;
    var d = b;
    if (d < i64(0)) {
        n = -n;
        d = -d;
    }
    let divisor = f32(d);
    let estimate = f32(n) / divisor;
    // Usual case (texture coordinates): a quotient below 2^20. Rounding n,
    // d and the division each to f32 is off by under 3·2^-24 relative,
    // under 0.2 here, so the floor is the answer or one off: one
    // remainder settles it.
    if (abs(estimate) < 1048576.0) {
        var q = i64(floor(estimate));
        let r = n - q * d;
        if (r < i64(0)) {
            q -= i64(1);
        } else if (r >= d) {
            q += i64(1);
        }
        return q;
    }
    var q = i64(estimate);
    for (var i = 0; i < 3; i++) {
        q += i64(f32(n - q * d) / divisor);
    }
    var r = n - q * d;
    for (var i = 0; i < 4; i++) {
        if (r < i64(0)) {
            q -= i64(1);
            r += d;
        } else if (r >= d) {
            q += i64(1);
            r -= d;
        }
    }
    return q;
}

// floor(s·size·256 / q) for a texture `size` (a power of two), as
// `floor_div` gives it, without i64 in the usual case: the scale is a power
// of two, so f32(s)·scale rounds only as f32(s·scale) would, and the
// estimate is within one (see `floor_div`). The remainder s·scale − e·q of
// an estimate e within one lies in [−q, 2q), inside the i32 range for
// q < 2^30, so it is exact in wrapping 32-bit arithmetic.
fn texel_quotient(s: i32, size: u32, q: i32) -> i64 {
    let scale = size * 256u;
    var n = s;
    var d = q;
    if (d < 0) {
        n = -n;
        d = -d;
    }
    let estimate = f32(n) * f32(scale) / f32(d);
    if (d > 0 && d < 1073741824 && abs(estimate) < 1048576.0) {
        var e = i32(floor(estimate));
        let shift = countTrailingZeros(scale);
        let r = bitcast<i32>((bitcast<u32>(n) << shift) - bitcast<u32>(e) * bitcast<u32>(d));
        if (r < 0) {
            e -= 1;
        } else if (r >= d) {
            e += 1;
        }
        return i64(e);
    }
    return floor_div(i64(s) * i64(scale), i64(q));
}

// `value` clamped to the i32 range.
fn saturate(value: i64) -> i32 {
    if (value > i64(2147483647)) {
        return 2147483647;
    }
    if (value < -i64(2147483647) - i64(1)) {
        return -2147483647 - 1;
    }
    let low = u32(value & i64(65535)) | (u32((value >> 16u) & i64(65535)) << 16u);
    return bitcast<i32>(low);
}

fn wrap_texel(coord: i32, size: i32, mode: u32, low: i32, high: i32) -> u32 {
    var texel: i32;
    switch (mode) {
        case 0u: { texel = coord & (size - 1); }
        case 1u: { texel = clamp(coord, 0, size - 1); }
        case 2u: { texel = clamp(coord, low, max(high, low)); }
        default: { texel = (coord & low) | high; }
    }
    return bitcast<u32>(texel);
}

struct Tap {
    first: u32,
    second: u32,
    weight: u32,
}

// Resolves `coord` (texels with 8 fraction bits) on `axis` (0 = U, 1 = V).
fn tap(p: u32, axis: u32, coord: i64, linear: bool) -> Tap {
    let w = p + 124u + axis * 3u;
    let size = i32(prims[p + 122u + axis]);
    let mode = prims[w];
    let low = signed(prims[w + 1u]);
    let high = signed(prims[w + 2u]);
    if (linear) {
        // Texel centres sit at half coordinates.
        let fixed = saturate(coord - i64(128));
        let texel = fixed >> 8u;
        return Tap(
            wrap_texel(texel, size, mode, low, high),
            wrap_texel(texel + 1, size, mode, low, high),
            u32(fixed & 255),
        );
    }
    let texel = wrap_texel(saturate(coord >> 8u), size, mode, low, high);
    return Tap(texel, texel, 0u);
}

fn expand_texel(raw: u32, source: u32, texa_low: u32, texa_high: u32) -> u32 {
    let ta0 = texa_low & 255u;
    let ta1 = texa_high & 255u;
    let aem = (texa_low & 32768u) != 0u;
    if (source == 2u) {
        var alpha = ta0;
        if ((raw & 0x8000u) != 0u) {
            alpha = ta1;
        } else if (aem && (raw & 0x7fffu) == 0u) {
            alpha = 0u;
        }
        return ((raw & 0x1fu) << 3u) | ((raw & 0x3e0u) << 6u) | ((raw & 0x7c00u) << 9u)
            | (alpha << 24u);
    }
    var alpha = ta0;
    if (aem && (raw & 0x00ffffffu) == 0u) {
        alpha = 0u;
    }
    return (raw & 0x00ffffffu) | (alpha << 24u);
}

fn fetch_texel(p: u32, u: u32, v: u32) -> u32 {
    let texture = p + 109u;
    let place = locate_in(texture, vec2<u32>(u, v));
    let raw = (texels[place.x] >> place.y) & prims[texture + 9u];
    let source = prims[p + 119u] & 255u;
    switch (source) {
        case 0u: { return raw; }
        case 1u: { return palettes[prims[p + 132u] * 256u + (raw & 255u)]; }
        default: { return expand_texel(raw, source, prims[p + 120u], prims[p + 121u]); }
    }
}

fn mix_colours(a: u32, b: u32, weight: u32) -> u32 {
    let pair = 0x00ff00ffu;
    let keep = 256u - weight;
    let red_blue = (((a & pair) * keep + (b & pair) * weight) >> 8u) & pair;
    let green_alpha = ((((a >> 8u) & pair) * keep + ((b >> 8u) & pair) * weight)) & ~pair;
    return red_blue | green_alpha;
}

fn modulate(texel: u32, vertex: u32, shift: u32) -> u32 {
    return min((((texel >> shift) & 255u) * ((vertex >> shift) & 255u)) >> 7u, 255u);
}

fn highlight(texel: u32, vertex: u32) -> u32 {
    let vertex_alpha = vertex >> 24u;
    return (min(modulate(texel, vertex, 0u) + vertex_alpha, 255u))
        | (min(modulate(texel, vertex, 8u) + vertex_alpha, 255u) << 8u)
        | (min(modulate(texel, vertex, 16u) + vertex_alpha, 255u) << 16u);
}

// The texture function: texel and vertex colour combined (`TFX`, `TCC`).
fn apply_texture(texel: u32, vertex: u32, tfx: u32, tcc: bool) -> u32 {
    let vertex_alpha = vertex >> 24u;
    var rgb: u32;
    var alpha: u32;
    switch (tfx) {
        case 0u: {
            rgb = modulate(texel, vertex, 0u) | (modulate(texel, vertex, 8u) << 8u)
                | (modulate(texel, vertex, 16u) << 16u);
            alpha = modulate(texel, vertex, 24u);
        }
        case 1u: {
            rgb = texel & 0x00ffffffu;
            alpha = texel >> 24u;
        }
        case 2u: {
            rgb = highlight(texel, vertex);
            alpha = min((texel >> 24u) + vertex_alpha, 255u);
        }
        default: {
            rgb = highlight(texel, vertex);
            alpha = texel >> 24u;
        }
    }
    if (!tcc) {
        alpha = vertex_alpha;
    }
    return rgb | (alpha << 24u);
}

// The vertex colour combined with the texture at this pixel.
fn textured(p: u32, flags: u32, a: u32, dx: i32, dy: i32, vertex: u32) -> u32 {
    var u: i64;
    var v: i64;
    var q = i64(0);
    let fst = (flags & FLAG_FST) != 0u;
    if (fst && split_plane(6u) && split_plane(7u)) {
        // 12.4 texels to 8 fraction bits.
        u = i64(split_value(a + 36u, dx, dy, 12u));
        v = i64(split_value(a + 42u, dx, dy, 12u));
    } else if (fst) {
        u = plane(a, 6u, dx, dy) >> 12u;
        v = plane(a, 7u, dx, dy) >> 12u;
    } else if (split_plane(6u) && split_plane(7u) && split_plane(8u)) {
        let q32 = split_value(a + 48u, dx, dy, 16u);
        q = i64(q32);
        u = texel_quotient(split_value(a + 36u, dx, dy, 16u), prims[p + 122u], q32);
        v = texel_quotient(split_value(a + 42u, dx, dy, 16u), prims[p + 123u], q32);
    } else {
        q = plane(a, 8u, dx, dy) >> 16u;
        u = floor_div((plane(a, 6u, dx, dy) >> 16u) * i64(prims[p + 122u]) * i64(256), q);
        v = floor_div((plane(a, 7u, dx, dy) >> 16u) * i64(prims[p + 123u]) * i64(256), q);
    }
    var linear = (flags & FLAG_MAGNIFY) != 0u;
    if ((flags & FLAG_BY_Q) != 0u) {
        let threshold = read_i64(p + 130u);
        var magnitude = q;
        if (magnitude < i64(0)) {
            magnitude = -magnitude;
        }
        if (magnitude >= threshold) {
            linear = (flags & FLAG_MAGNIFY) != 0u;
        } else {
            linear = (flags & FLAG_MINIFY) != 0u;
        }
    }
    var texel: u32;
    if (linear) {
        let ut = tap(p, 0u, u, true);
        let vt = tap(p, 1u, v, true);
        let top = mix_colours(fetch_texel(p, ut.first, vt.first),
            fetch_texel(p, ut.second, vt.first), ut.weight);
        let bottom = mix_colours(fetch_texel(p, ut.first, vt.second),
            fetch_texel(p, ut.second, vt.second), ut.weight);
        texel = mix_colours(top, bottom, vt.weight);
    } else {
        texel = fetch_texel(p, tap(p, 0u, u, false).first, tap(p, 1u, v, false).first);
    }
    return apply_texture(texel, vertex, (prims[p + 119u] >> 8u) & 255u,
        (flags & FLAG_TCC) != 0u);
}

fn covered(w: i64, top_left: u32) -> bool {
    return w > i64(0) || (w == i64(0) && top_left != 0u);
}

fn shade(p: u32, at: vec2<i32>) {
    let left = signed(prims[p]);
    let top = signed(prims[p + 1u]);
    if (at.x < left || at.x > signed(prims[p + 2u]) || at.y < top || at.y > signed(prims[p + 3u])) {
        return;
    }
    let dx = at.x - left;
    let dy = at.y - top;
    let kind = prims[p + 4u];
    let flags = prims[p + 27u];
    narrow_planes = flags >> 20u;
    if (kind == 1u) {
        let narrow = (flags & FLAG_NARROW_EDGES) != 0u;
        for (var e = 0u; e < 3u; e++) {
            let q = p + 34u + e * 7u;
            var inside: bool;
            if (narrow) {
                // As for narrow planes: the same value as in i64.
                let w = signed(prims[q]) + signed(prims[q + 2u]) * dx + signed(prims[q + 4u]) * dy;
                inside = w > 0 || (w == 0 && prims[q + 6u] != 0u);
            } else {
                let w = read_i64(q) + read_i64(q + 2u) * i64(dx) + read_i64(q + 4u) * i64(dy);
                inside = covered(w, prims[q + 6u]);
            }
            if (!inside) {
                return;
            }
        }
    }
    if (kind == 2u) {
        // Every step of the line that plots this pixel, in order.
        let start = vec2<i64>(i64(signed(prims[p + 34u])), i64(signed(prims[p + 35u])));
        let delta = vec2<i64>(i64(signed(prims[p + 36u])), i64(signed(prims[p + 37u])));
        let steps = i64(signed(prims[p + 38u]));
        on_line = true;
        line_steps = steps;
        let count = max(steps, i64(1));
        // Which steps can plot this pixel: all of a short line's, else
        // the few around where the major axis reaches the pixel.
        var first = i64(0);
        var last = count - i64(1);
        if (steps > i64(8)) {
            var estimate: i64;
            if (abs(delta.x) >= abs(delta.y)) {
                estimate = floor_div((i64(at.x) * i64(16) - start.x) * steps, delta.x);
            } else {
                estimate = floor_div((i64(at.y) * i64(16) - start.y) * steps, delta.y);
            }
            first = max(estimate - i64(3), i64(0));
            last = min(estimate + i64(3), count - i64(1));
        }
        for (var k = first; k <= last; k += i64(1)) {
            var position = start;
            if (steps != i64(0)) {
                position = start + vec2<i64>(floor_div(delta.x * k, steps), floor_div(delta.y * k, steps));
            }
            // Rounded to the nearest pixel.
            let pixel = vec2<i32>(i32((position.x + i64(8)) >> 4u), i32((position.y + i64(8)) >> 4u));
            if (pixel.x == at.x && pixel.y == at.y) {
                line_step = k;
                emit(p, at, dx, dy);
            }
        }
        on_line = false;
        return;
    }
    emit(p, at, dx, dy);
}

// Shades and writes one pixel of the primitive at `p`.
fn emit(p: u32, at: vec2<i32>, dx: i32, dy: i32) {
    let flags = prims[p + 27u];
    let a = p + 55u;
    var colour = prims[p + 133u];
    if ((flags & FLAG_STILL_COLOUR) == 0u) {
        colour = attribute_at(a, 0u, dx, dy, 255u)
            | (attribute_at(a, 1u, dx, dy, 255u) << 8u)
            | (attribute_at(a, 2u, dx, dy, 255u) << 16u)
            | (attribute_at(a, 3u, dx, dy, 255u) << 24u);
    }
    var z = 0u;
    if ((flags & FLAG_DEPTH_TEST) != 0u) {
        z = prims[p + 134u];
        if ((flags & FLAG_STILL_Z) == 0u) {
            z = attribute_at(a, 4u, dx, dy, prims[p + 30u]);
        }
    }
    if ((flags & FLAG_TEXTURE) != 0u) {
        colour = textured(p, flags, a, dx, dy, colour);
    }
    if ((flags & FLAG_FOG) != 0u) {
        var coefficient = prims[p + 135u];
        if ((flags & FLAG_STILL_FOG) == 0u) {
            coefficient = attribute_at(a, 5u, dx, dy, 255u);
        }
        colour = fogged(colour, coefficient, prims[p + 33u]);
    }

    let frame = p + 5u;
    let depth = p + 15u;
    let pixel = vec2<u32>(u32(at.x), u32(at.y));
    let kind = prims[p + 25u];
    let alpha = colour >> 24u;
    var write_frame = true;
    var write_depth = true;
    var keep = prims[p + 26u];
    if ((flags & FLAG_ALPHA_TEST) != 0u) {
        let test = prims[p + 28u];
        if (!alpha_test(test & 255u, alpha, (test >> 8u) & 255u)) {
            switch ((test >> 16u) & 3u) {
                case 0u: { return; }
                case 1u: { write_depth = false; }
                case 2u: { write_frame = false; }
                default: {
                    write_depth = false;
                    keep |= 0xff000000u;
                }
            }
        }
    }

    let blending = (flags & FLAG_BLEND) != 0u && !((flags & FLAG_PABE) != 0u && alpha < 128u);
    // Each buffer's address once, for its read and its write.
    let frame_place = locate_in(frame, pixel);
    var stored = 0u;
    if ((flags & FLAG_DATE) != 0u || (write_frame && blending)) {
        stored = read_at(frame, frame_place);
    }
    if ((flags & FLAG_DATE) != 0u) {
        var bit = (stored & 0x80000000u) != 0u;
        if (kind == 2u) {
            bit = (stored & 0x8000u) != 0u;
        }
        if (bit != ((flags & FLAG_DATM) != 0u)) {
            return;
        }
    }
    if ((flags & FLAG_DEPTH_TEST) != 0u) {
        let method = prims[p + 29u];
        let depth_place = locate_in(depth, pixel);
        if (method != 1u && !depth_test(method, z, read_at(depth, depth_place))) {
            return;
        }
        if (write_depth && (flags & FLAG_DEPTH_WRITE) != 0u) {
            write_at(depth, depth_place, z, 0u);
        }
    }
    if (!write_frame) {
        return;
    }
    if (blending) {
        colour = blend(colour, expand_frame(stored, kind), prims[p + 31u], prims[p + 32u],
            (flags & FLAG_COLCLAMP) != 0u);
    }
    if ((flags & FLAG_FBA) != 0u) {
        colour |= 0x80000000u;
    }
    if (kind == 2u) {
        colour = to_16(colour);
        keep = to_16(keep);
    }
    write_at(frame, frame_place, colour, keep);
}

@compute @workgroup_size(8, 8)
fn main(@builtin(workgroup_id) group: vec3<u32>, @builtin(local_invocation_id) local: vec3<u32>) {
    let column = group.x % params.tiles_x;
    let row = params.row + group.x / params.tiles_x;
    let tile = row * params.tiles_x + column;
    let at = vec2<i32>(
        i32(params.x + column * 8u + local.x),
        i32(params.y + row * 8u + local.y),
    );
    let lists = params.tiles_x * params.tiles_y + 1u;
    for (var n = bins[tile]; n < bins[tile + 1u]; n++) {
        shade(bins[lists + n] * STRIDE, at);
    }
}
