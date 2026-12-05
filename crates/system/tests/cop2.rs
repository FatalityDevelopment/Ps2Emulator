//! VU0 macro mode from EE code: COP2 transfers, macro arithmetic and
//! starting VU1 through CMSAR1.

use ps2_ee::{Bus, cop0_reg};
use ps2_system::{BIOS_SIZE, Bios, System};

const T0: usize = 8;
const T1: usize = 9;
const T2: usize = 10;
const CU0_1_2: u32 = 0x7000_0000;

const fn lqc2(ft: u32, base: u32, offset: u32) -> u32 {
    (0x36 << 26) | (base << 21) | (ft << 16) | offset
}
const fn sqc2(ft: u32, base: u32, offset: u32) -> u32 {
    (0x3e << 26) | (base << 21) | (ft << 16) | offset
}
const fn cop2_move(rs: u32, rt: u32, id: u32) -> u32 {
    (0x12 << 26) | (rs << 21) | (rt << 16) | (id << 11)
}
/// VADD.xyzw fd, fs, ft (macro mode).
const fn vadd(fd: u32, fs: u32, ft: u32) -> u32 {
    (0x12 << 26) | (1 << 25) | (0xf << 21) | (ft << 16) | (fs << 11) | (fd << 6) | 0x28
}

#[test]
fn ee_code_drives_vu0_and_starts_vu1() {
    let mut system = System::new(Bios::new(vec![0; BIOS_SIZE]).unwrap());
    let program = [
        lqc2(1, T0 as u32, 0),
        vadd(2, 1, 1),
        cop2_move(0x01, T1 as u32, 2), // QMFC2 t1, vf2
        sqc2(2, T0 as u32, 16),
        cop2_move(0x06, T2 as u32, 31), // CTC2 t2, CMSAR1: start VU1 at 2
        0x1000_ffff,                    // b . (spin)
        0,
    ];
    for (n, word) in program.into_iter().enumerate() {
        system.bus.write32(0x1000 + 4 * n as u32, word);
    }
    let vector = [1.0f32, 2.0, 3.0, 4.0].map(f32::to_bits);
    let qword = vector.iter().rev().fold(0u128, |q, &w| (q << 32) | u128::from(w));
    system.bus.write128(0x2_0000, qword);
    // VU1 program at pair 2: IADDIU vi3 = vi0 + 42 with the E bit.
    let vu1 = &mut system.bus.vu_memory(1);
    vu1.write_micro_word(16, (0x08 << 25) | (3 << 16) | 42);
    vu1.write_micro_word(20, 0x0000_02ff | (1 << 30));
    vu1.write_micro_word(24, 0x8000_033c);
    vu1.write_micro_word(28, 0x0000_02ff);

    system.ee.cop0_mut().write(cop0_reg::STATUS, CU0_1_2);
    system.ee.set_gpr(T0, 0x8002_0000);
    system.ee.set_gpr(T2, 2);
    system.ee.set_pc(0x8000_1000);
    system.run(8).unwrap();

    let doubled = [2.0f32, 4.0, 6.0, 8.0].map(f32::to_bits);
    let expected = doubled.iter().rev().fold(0u128, |q, &w| (q << 32) | u128::from(w));
    assert_eq!(system.ee.gpr(T1), expected, "QMFC2");
    assert_eq!(system.bus.read128(0x2_0010), expected, "SQC2");
    assert_eq!(system.bus.vu(1).vi[3], 42, "CMSAR1 ran VU1");
}
