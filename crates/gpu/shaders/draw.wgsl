// Draws untextured triangles and sprites into GS local memory with the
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
//   55..91 six planes: R, G, B, A, Z, fog: origin, dx, dy (i64 each)

struct Params {
    // The first pixel of the first tile, tiles per row, primitives.
    x: u32,
    y: u32,
    tiles_x: u32,
    count: u32,
}

var<immediate> params: Params;

@group(0) @binding(0) var<storage, read_write> memory: array<atomic<u32>>;
@group(0) @binding(1) var<storage, read> tables: array<u32>;
@group(0) @binding(2) var<storage, read> prims: array<u32>;

const STRIDE: u32 = 96u;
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

// origin + dx·x + dy·y of the plane at `at`, wrapping.
fn plane(at: u32, x: i32, y: i32) -> i64 {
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
    let place = locate_in(b, at);
    return (atomicLoad(&memory[place.x]) >> place.y) & prims[b + 9u];
}

// Writes `value` to the bits of the pixel not set in `keep`.
fn write_pixel(b: u32, at: vec2<u32>, value: u32, keep: u32) {
    let place = locate_in(b, at);
    let field = prims[b + 9u] & ~keep;
    if (field == 0u) {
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
    if (prims[p + 4u] != 0u) {
        for (var e = 0u; e < 3u; e++) {
            let q = p + 34u + e * 7u;
            let w = read_i64(q) + read_i64(q + 2u) * i64(dx) + read_i64(q + 4u) * i64(dy);
            if (!covered(w, prims[q + 6u])) {
                return;
            }
        }
    }

    let flags = prims[p + 27u];
    let a = p + 55u;
    var colour = whole(plane(a, dx, dy), 255u)
        | (whole(plane(a + 6u, dx, dy), 255u) << 8u)
        | (whole(plane(a + 12u, dx, dy), 255u) << 16u)
        | (whole(plane(a + 18u, dx, dy), 255u) << 24u);
    var z = 0u;
    if ((flags & FLAG_DEPTH_TEST) != 0u) {
        z = whole(plane(a + 24u, dx, dy), prims[p + 30u]);
    }
    if ((flags & FLAG_FOG) != 0u) {
        colour = fogged(colour, whole(plane(a + 30u, dx, dy), 255u), prims[p + 33u]);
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
    var stored = 0u;
    if ((flags & FLAG_DATE) != 0u || (write_frame && blending)) {
        stored = read_pixel(frame, pixel);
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
        if (method != 1u && !depth_test(method, z, read_pixel(depth, pixel))) {
            return;
        }
        if (write_depth && (flags & FLAG_DEPTH_WRITE) != 0u) {
            write_pixel(depth, pixel, z, 0u);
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
    write_pixel(frame, pixel, colour, keep);
}

@compute @workgroup_size(8, 8)
fn main(@builtin(workgroup_id) group: vec3<u32>, @builtin(local_invocation_id) local: vec3<u32>) {
    let tile = group.x;
    let at = vec2<i32>(
        i32(params.x + (tile % params.tiles_x) * 8u + local.x),
        i32(params.y + (tile / params.tiles_x) * 8u + local.y),
    );
    for (var n = 0u; n < params.count; n++) {
        shade(n * STRIDE, at);
    }
}
