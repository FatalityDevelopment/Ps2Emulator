// Writes `count` pixels of a rectangle from packed data: pixel `first + n`
// is bits [n·bits, n·bits + bits) of `data` (little-endian, as the GS
// receives host→local transfers). Only the pixel's field of its word
// changes, with atomic AND/OR, so pixels sharing a word (16-, 8- and
// 4-bit formats) do not race.

@group(0) @binding(0) var<storage, read_write> memory: array<atomic<u32>>;
@group(0) @binding(1) var<storage, read> data: array<u32>;
@group(0) @binding(2) var<storage, read> tables: array<u32>;

@compute @workgroup_size(64)
fn main(@builtin(global_invocation_id) id: vec3<u32>) {
    let n = id.x;
    if (n >= pixels.count) {
        return;
    }
    let bit = n * pixels.bits;
    let word = bit >> 5u;
    let offset = bit & 31u;
    var value = data[pixels.data + word] >> offset;
    if (offset + pixels.bits > 32u) {
        value |= data[pixels.data + word + 1u] << (32u - offset);
    }
    if (pixels.bits < 32u) {
        value &= (1u << pixels.bits) - 1u;
    }
    let at = locate(position(pixels.first + n));
    let field = pixels.mask << at.y;
    atomicAnd(&memory[at.x], ~field);
    atomicOr(&memory[at.x], (value << at.y) & field);
}
