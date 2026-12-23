//! Interpreter throughput benchmark.
//!
//! Runs a fixed loop mixing ALU, load/store, 128-bit and branch instructions
//! on the full system bus, so the numbers reflect real dispatch costs. The
//! IOP runs an idle loop from IOP RAM alongside, as it does when the IOP
//! kernel has nothing to do. Reported MIPS count EE instructions only.

use ps2_ee::Bus;
use ps2_system::{BIOS_SIZE, Bios, System};

/// Physical/virtual load address of the benchmark loop.
const CODE: u32 = 0x1000;
/// IOP RAM address of the IOP idle loop.
const IOP_CODE: usize = 0x1000;

const fn r(rs: u32, rt: u32, rd: u32, sa: u32, funct: u32) -> u32 {
    (rs << 21) | (rt << 16) | (rd << 11) | (sa << 6) | funct
}

const fn i(op: u32, rs: u32, rt: u32, imm: u16) -> u32 {
    (op << 26) | (rs << 21) | (rt << 16) | imm as u32
}

const fn mmi(rs: u32, rt: u32, rd: u32, sa: u32, funct: u32) -> u32 {
    (0x1c << 26) | r(rs, rt, rd, sa, funct)
}

// Registers.
const ZERO: u32 = 0;
const V0: u32 = 2;
const A0: u32 = 4;
const A1: u32 = 5;
const A2: u32 = 6;
const T0: u32 = 8;
const T1: u32 = 9;
const T2: u32 = 10;
const T3: u32 = 11;

/// The loop body; the final branch jumps back to the first instruction.
const PROGRAM: [u32; 12] = [
    i(0x0f, ZERO, A0, 0x0010),          //       lui    a0, 0x0010
    i(0x23, A0, T1, 0),                 // loop: lw     t1, 0(a0)
    r(T1, T0, T1, 0, 0x21),             //       addu   t1, t1, t0
    i(0x2b, A0, T1, 0),                 //       sw     t1, 0(a0)
    mmi(V0, A1, V0, 0x00, 0x08),        //       paddw  v0, v0, a1
    i(0x1e, A0, A2, 16),                //       lq     a2, 16(a0)
    r(ZERO, T0, T2, 2, 0x00),           //       sll    t2, t0, 2
    r(T2, T1, T3, 0, 0x26),             //       xor    t3, t2, t1
    i(0x0d, T3, T3, 0x00ff),            //       ori    t3, t3, 0xff
    r(T3, T0, ZERO, 0, 0x2a),           //       slt    zero, t3, t0
    i(0x04, ZERO, ZERO, -10i16 as u16), //  beq    zero, zero, loop
    i(0x09, T0, T0, 1),                 //       addiu  t0, t0, 1 (delay slot)
];

/// COP1 single-precision operation.
const fn cop1(ft: u32, fs: u32, fd: u32, funct: u32) -> u32 {
    (0x11 << 26) | r(0x10, ft, fs, fd, funct)
}

/// COP2 macro operation (all four fields) as the VU encodes it.
const fn macro_op(ft: u32, fs: u32, low11: u32) -> u32 {
    (0x12 << 26) | (1 << 25) | (0xf << 21) | (ft << 16) | (fs << 11) | low11
}

/// The loop of `bench-math`, shaped like a game's EE geometry code: a
/// vertex transformed by VU0 in macro mode, a float divide and square root,
/// packed (MMI) arithmetic and an integer divide.
const MATH_PROGRAM: [u32; 29] = [
    i(0x0f, ZERO, A0, 0x0010),           //       lui     a0, 0x0010
    i(0x09, ZERO, T0, 7),                //       addiu   t0, zero, 7
    i(0x36, A0, 1, 0),                   // loop: lqc2    vf1, 0(a0)
    macro_op(1, 10, (0x06 << 6) | 0x3c), //      vmulax  acc, vf10, vf1x
    macro_op(1, 11, (0x02 << 6) | 0x3d), //      vmadday acc, vf11, vf1y
    macro_op(1, 12, (0x02 << 6) | 0x3e), //      vmaddaz acc, vf12, vf1z
    macro_op(1, 13, (2 << 6) | 0x0b),    //       vmaddw  vf2, vf13, vf1w
    i(0x3e, A0, 2, 16),                  //       sqc2    vf2, 16(a0)
    i(0x31, A0, 1, 32),                  //       lwc1    f1, 32(a0)
    i(0x31, A0, 2, 36),                  //       lwc1    f2, 36(a0)
    cop1(2, 1, 3, 0x03),                 //       div.s   f3, f1, f2
    cop1(3, 0, 4, 0x04),                 //       sqrt.s  f4, f3
    i(0x39, A0, 4, 40),                  //       swc1    f4, 40(a0)
    i(0x1e, A0, T1, 48),                 //       lq      t1, 48(a0)
    i(0x1e, A0, T2, 64),                 //       lq      t2, 64(a0)
    mmi(T1, T2, T3, 0x16, 0x08),         //       pextlh  t3, t1, t2
    mmi(ZERO, T3, T3, 2, 0x37),          //       psrah   t3, t3, 2
    mmi(T3, T1, T3, 0x04, 0x08),         //       paddh   t3, t3, t1
    mmi(T3, T2, T3, 0x17, 0x08),         //       ppach   t3, t3, t2
    mmi(T3, T1, T3, 0x12, 0x29),         //       por     t3, t3, t1
    i(0x1f, A0, T3, 80),                 //       sq      t3, 80(a0)
    r(T3, T0, ZERO, 0, 0x1a),            //       div     t3, t0
    r(ZERO, ZERO, V0, 0, 0x12),          //       mflo    v0
    r(ZERO, ZERO, A1, 0, 0x10),          //       mfhi    a1
    r(V0, A1, V0, 0, 0x21),              //       addu    v0, v0, a1
    i(0x2b, A0, V0, 96),                 //       sw      v0, 96(a0)
    i(0x09, A2, A2, 1),                  //       addiu   a2, a2, 1
    i(0x04, ZERO, ZERO, -26i16 as u16),  //       beq     zero, zero, loop
    0,                                   //       nop (delay slot)
];

/// Builds a system with the benchmark loaded and ready to run.
pub(crate) fn system() -> System {
    load(&PROGRAM)
}

/// As [`system`], for the maths benchmark ([`MATH_PROGRAM`]).
pub(crate) fn math_system() -> System {
    let mut system = load(&MATH_PROGRAM);
    let data = [
        [1.0f32, 2.0, 3.0, 1.0], // the vertex
        [0.0; 4],
        [9.0, 4.0, 0.0, 0.0], // the divide's operands
        [1.5, -2.5, 3.25, 8.0],
        [-1.0, 0.5, 100.0, 7.0],
    ];
    for (n, value) in (0u32..).zip(data.as_flattened()) {
        system.bus.write32(0x0010_0000 + 4 * n, value.to_bits());
    }
    // The matrix: rows in vf10 to vf13.
    if let Some((vu, _)) = system.bus.vu0() {
        for (k, row) in vu.vf[10..14].iter_mut().enumerate() {
            row[k] = 2f32.to_bits();
        }
    }
    system
}

fn load(program: &[u32]) -> System {
    let bios = Bios::new(vec![0; BIOS_SIZE]).expect("blank image has the right size");
    let mut system = System::new(bios);
    for (n, &word) in program.iter().enumerate() {
        system.bus.write32(CODE + 4 * n as u32, word);
    }
    system.ee.cop0_mut().write(ps2_ee::cop0_reg::STATUS, 0x7000_0000);
    system.ee.set_pc(0x8000_0000 | CODE);

    // IOP: `loop: addiu t0, t0, 1; beq zero, zero, loop; nop`
    let idle = [i(0x09, T0, T0, 1), i(0x04, ZERO, ZERO, -2i16 as u16), 0];
    for (n, word) in idle.into_iter().enumerate() {
        let at = IOP_CODE + 4 * n;
        system.bus.iop_ram.as_mut_slice()[at..at + 4].copy_from_slice(&word.to_le_bytes());
    }
    system.iop.set_pc(0x8000_0000 | IOP_CODE as u32);
    system
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn math_loop_computes_and_stays_in_place() {
        let mut system = math_system();
        system.run(10_000).unwrap();
        let pc = system.ee.pc();
        assert!((0x8000_1008..0x8000_1074).contains(&pc), "pc {pc:#x} left the loop");
        assert!(system.bus.unhandled().is_empty());
        let vertex = [0, 4, 8, 12].map(|at| f32::from_bits(system.bus.read32(0x0010_0010 + at)));
        assert_eq!(vertex, [2.0, 4.0, 6.0, 2.0], "scaled by the matrix");
        assert_eq!(f32::from_bits(system.bus.read32(0x0010_0028)), 1.5, "sqrt(9 / 4)");
    }

    #[test]
    fn loop_runs_without_errors_and_stays_in_place() {
        let mut system = system();
        system.run(10_000).unwrap();
        let pc = system.ee.pc();
        assert!((0x8000_1004..0x8000_1030).contains(&pc), "pc {pc:#x} left the loop");
        assert!(system.bus.unhandled().is_empty());
        assert!(system.bus.iop_unhandled().is_empty());
        assert!((0x8000_1000..0x8000_100c).contains(&system.iop.pc()), "IOP left its loop");
    }
}
