// Reads `count` pixels of a rectangle, from index `first`, one value per
// pixel into `out` (local→host transfers and copies).

@group(0) @binding(0) var<storage, read_write> memory: array<atomic<u32>>;
@group(0) @binding(1) var<storage, read_write> out: array<u32>;
@group(0) @binding(2) var<storage, read> tables: array<u32>;

@compute @workgroup_size(64)
fn main(@builtin(global_invocation_id) id: vec3<u32>) {
    let n = id.x;
    if (n >= pixels.count) {
        return;
    }
    let at = locate(position(pixels.first + n));
    out[n] = (atomicLoad(&memory[at.x]) >> at.y) & pixels.mask;
}
