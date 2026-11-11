//! VU micro-mode interpreter throughput benchmark.
//!
//! Runs a vertex transform loop shaped like a game's VU1 renderer: load a
//! vertex, multiply it by a 4×4 matrix through the accumulator, test it
//! against the clip volume, divide by `w`, scale, convert to fixed point and
//! store it, with a counted branch closing the loop. It exercises the FMAC
//! and FDIV pipelines (with their stalls), the flag registers, integer
//! arithmetic and load/store with post-increment.

use ps2_vu::{Vu, VuMemory};

/// Vertices transformed per program run.
pub(crate) const VERTICES: u32 = 256;
/// Data memory quadword of the first output vertex.
const OUTPUT: u32 = 512;
/// The matrix rows live in VF10..VF13.
const MATRIX: u32 = 10;

const XYZW: u32 = 0xf;
const XYZ: u32 = 0xe;
const NOP_UPPER: u32 = 0x0000_02ff;
const NOP_LOWER: u32 = 0x8000_033c;
const E_BIT: u32 = 1 << 30;

/// Upper FMAC operation (`function` < 0x3c).
const fn up(function: u32, dest: u32, ft: u32, fs: u32, fd: u32) -> u32 {
    (dest << 21) | (ft << 16) | (fs << 11) | (fd << 6) | function
}

/// Upper special operation by table index.
const fn up2(index: u32, dest: u32, ft: u32, fs: u32) -> u32 {
    (dest << 21) | (ft << 16) | (fs << 11) | ((index >> 2) << 6) | 0x3c | (index & 3)
}

/// Lower operation with the usual fields.
const fn lo(opcode: u32, dest: u32, t: u32, s: u32, low11: u32) -> u32 {
    (opcode << 25) | (dest << 21) | (t << 16) | (s << 11) | (low11 & 0x7ff)
}

/// Lower special operation by table index.
const fn lo2(index: u32, dest: u32, t: u32, s: u32) -> u32 {
    lo(0x40, dest, t, s, ((index >> 2) << 6) | 0x3c | (index & 3))
}

/// The program as `(upper, lower)` pairs.
fn program() -> Vec<(u32, u32)> {
    let iaddiu = |t: u32, imm: u32| lo(0x08, 0, t, 0, imm);
    let mut pairs = vec![
        (NOP_UPPER, iaddiu(5, 0)),        // vi5: input pointer (FCAND writes vi1)
        (NOP_UPPER, iaddiu(2, VERTICES)), // vi2: vertices left
        (NOP_UPPER, iaddiu(3, OUTPUT)),   // vi3: output pointer
    ];
    let body = [
        (NOP_UPPER, lo2(0x34, XYZW, 1, 5)),            // LQI vf1, (vi5++)
        (up2(0x18, XYZW, 1, MATRIX), NOP_LOWER),       // MULAx ACC = row0 * vf1.x
        (up2(0x09, XYZW, 1, MATRIX + 1), NOP_LOWER),   // MADDAy
        (up2(0x0a, XYZW, 1, MATRIX + 2), NOP_LOWER),   // MADDAz
        (up(0x0b, XYZW, 1, MATRIX + 3, 2), NOP_LOWER), // MADDw vf2 = ACC + row3 * vf1.w
        (up2(0x1f, XYZ, 2, 2), lo2(0x38, 0b1111, 2, 0)), // CLIPw vf2 | DIV Q = vf0.w / vf2.w
        (NOP_UPPER, lo2(0x3b, 0, 0, 0)),               // WAITQ
        (up(0x1c, XYZW, 0, 2, 3), lo(0x12, 0, 0, 0, 0x3f)), // MULq vf3 = vf2 * Q | FCAND
        (up2(0x15, XYZW, 4, 3), lo(0x09, 0, 2, 2, 1)), // FTOI4 vf4 = vf3 | ISUBIU vi2 -= 1
        (NOP_UPPER, lo2(0x35, XYZW, 3, 4)),            // SQI vf4, (vi3++)
        (NOP_UPPER, lo(0x29, 0, 0, 2, (-11i32) as u32)), // IBNE vi2, vi0, back to the LQI
        (NOP_UPPER, NOP_LOWER),                        // delay slot
    ];
    pairs.extend(body);
    pairs.push((NOP_UPPER | E_BIT, NOP_LOWER));
    pairs.push((NOP_UPPER, NOP_LOWER));
    pairs
}

/// A VU1 with the program, the matrix and the input vertices loaded.
pub(crate) fn setup() -> (Vu, VuMemory) {
    let (mut vu, mut memory) = (Vu::default(), VuMemory::vu1());
    for (n, (upper, lower)) in program().into_iter().enumerate() {
        memory.write_micro_word(n * 8, lower);
        memory.write_micro_word(n * 8 + 4, upper);
    }
    // A scale/translate matrix that keeps w = 2.
    let rows =
        [[4.0, 0.0, 0.0, 0.0], [0.0, 4.0, 0.0, 0.0], [0.0, 0.0, 1.0, 0.0], [8.0, 8.0, 1.0, 2.0]];
    for (k, row) in rows.iter().enumerate() {
        vu.vf[MATRIX as usize + k] = row.map(f32::to_bits);
    }
    for n in 0..VERTICES {
        let x = (n % 16) as f32 - 8.0;
        let y = (n / 16) as f32 - 8.0;
        let vertex = [x, y, 0.5, 1.0].map(f32::to_bits);
        memory.write_qword(n as usize, vertex);
    }
    (vu, memory)
}

/// Runs the program once and returns the instruction pairs executed.
pub(crate) fn run(vu: &mut Vu, memory: &mut VuMemory) -> u64 {
    let mut out = Vec::new();
    vu.start(Some(0));
    let mut pairs = 0;
    while vu.running() {
        pairs += vu.run(memory, u64::MAX, &mut out);
        out.clear();
    }
    pairs
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transforms_every_vertex() {
        let (mut vu, mut memory) = setup();
        let pairs = run(&mut vu, &mut memory);
        assert_eq!(pairs, 3 + 12 * u64::from(VERTICES) + 2);
        // Vertex 0 is (-8, -8, 0.5, 1): (4x + 8, 4y + 8, z + 1, 2) / 2 in
        // 12.4 fixed point.
        let first = memory.read_qword(OUTPUT as usize);
        assert_eq!(first.map(|v| v as i32), [-12 * 16, -12 * 16, 12, 16]);
        // The last vertex is (7, 7, 0.5, 1).
        let last = memory.read_qword((OUTPUT + VERTICES - 1) as usize);
        assert_eq!(last.map(|v| v as i32), [18 * 16, 18 * 16, 12, 16]);
        assert_eq!(vu.vi[5], VERTICES as u16);
    }
}
