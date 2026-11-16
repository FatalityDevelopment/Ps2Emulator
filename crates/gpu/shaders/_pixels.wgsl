// Shared by the pixel shaders (build.rs prepends `_*.wgsl` to each one):
// a rectangle of a buffer in GS local memory and how its storage format
// lays pixels out, as `ps2_gs::memory::Layout` describes.

struct Pixels {
    // Buffer base in 256-byte blocks and width in 64-pixel units.
    base: u32,
    width: u32,
    // Top-left pixel of the rectangle and its width.
    x: u32,
    y: u32,
    columns: u32,
    // The pixels handled, by index in the rectangle (row-major).
    first: u32,
    count: u32,
    // Bits per pixel of the packed data (write_pixels).
    bits: u32,
    // The layout: where its page table starts in `tables`, then the
    // fields of `Layout`.
    table: u32,
    page_width_shift: u32,
    page_height_shift: u32,
    width_shift: u32,
    unit_shift: u32,
    xor_: u32,
    shift: u32,
    mask: u32,
    // Where the packed data starts in `data`, in words (write_pixels).
    data: u32,
}

var<immediate> pixels: Pixels;

// GS local memory: 4 MiB as 2^20 words.
const WORDS: u32 = 1048576u;

// The rectangle's pixel `index` (row-major), as (x, y).
fn position(index: u32) -> vec2<u32> {
    return vec2<u32>(pixels.x + index % pixels.columns, pixels.y + index / pixels.columns);
}

// The word holding pixel (x, y) and the bit position of its field. Each
// shader binds the page tables as `tables`.
fn locate(at: vec2<u32>) -> vec2<u32> {
    let page_width = 1u << pixels.page_width_shift;
    let row = at.y & ((1u << pixels.page_height_shift) - 1u);
    let pages = (at.y >> pixels.page_height_shift) * (pixels.width >> pixels.width_shift);
    let base = (pixels.base + pages * 32u) << (6u + pixels.unit_shift);
    let page = at.x >> pixels.page_width_shift;
    let column = at.x & (page_width - 1u);
    let offset = tables[pixels.table + row * page_width + column];
    var unit = base + (page << (11u + pixels.unit_shift)) + offset;
    unit = (unit & ((WORDS << pixels.unit_shift) - 1u)) ^ pixels.xor_;
    let sub = unit & ((1u << pixels.unit_shift) - 1u);
    return vec2<u32>(unit >> pixels.unit_shift, (sub << (5u - pixels.unit_shift)) + pixels.shift);
}
