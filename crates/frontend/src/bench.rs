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

/// Builds a system with the benchmark loaded and ready to run.
pub(crate) fn system() -> System {
    let bios = Bios::new(vec![0; BIOS_SIZE]).expect("blank image has the right size");
    let mut system = System::new(bios);
    for (n, word) in PROGRAM.into_iter().enumerate() {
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
