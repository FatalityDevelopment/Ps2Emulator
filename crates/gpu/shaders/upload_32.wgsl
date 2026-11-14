// Host→local upload of 32-bit pixels (PSMCT32 layout) into GS local
// memory: one invocation per pixel of the rectangle, written to the
// swizzled address `ps2_gs::memory::address_32` gives.

struct Upload {
    // Buffer base in 256-byte blocks and width in 64-pixel units.
    base: u32,
    width: u32,
    // Top-left pixel of the rectangle and its size.
    x: u32,
    y: u32,
    columns: u32,
    rows: u32,
}

var<immediate> upload: Upload;

// GS local memory: 4 MiB as 2^20 words.
@group(0) @binding(0) var<storage, read_write> memory: array<u32>;
// The rectangle's pixels, row-major.
@group(0) @binding(1) var<storage, read> pixels: array<u32>;
// Word offset of pixel (x, y) inside a page, at [y * 64 + x] for the
// 64 × 32 pixels of a PSMCT32 page.
@group(0) @binding(2) var<storage, read> page_32: array<u32>;

const WORDS: u32 = 1048576u;

@compute @workgroup_size(64)
fn main(@builtin(global_invocation_id) id: vec3<u32>) {
    let n = id.x;
    if (n >= upload.columns * upload.rows) {
        return;
    }
    let x = upload.x + n % upload.columns;
    let y = upload.y + n / upload.columns;
    let page = (y >> 5u) * upload.width + (x >> 6u);
    let offset = page_32[(y & 31u) * 64u + (x & 63u)];
    let address = ((upload.base + page * 32u) * 64u + offset) & (WORDS - 1u);
    memory[address] = pixels[n];
}
