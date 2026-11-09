//! End-to-end device behaviour: vblank and timer interrupts reaching the EE.

use ps2_ee::{Bus, cop0_reg};
use ps2_gs::VideoTiming;
use ps2_system::{BIOS_SIZE, Bios, System, intc::Interrupt};

const fn i(op: u32, rs: u32, rt: u32, imm: u16) -> u32 {
    (op << 26) | (rs << 21) | (rt << 16) | imm as u32
}

const LUI: u32 = 0x0f;
const ORI: u32 = 0x0d;
const SB: u32 = 0x28;
const SW: u32 = 0x2b;
const LW: u32 = 0x23;
const BEQ: u32 = 0x04;
const T0: u32 = 8;
const T1: u32 = 9;
const SPIN: [u32; 2] = [i(BEQ, 0, 0, 0xffff), 0];

const CODE: u32 = 0x8000_1000;
const INTERRUPT_VECTOR: u32 = 0x8000_0200;
/// IE | EIE | IM2 (INT0), kernel mode, normal vectors.
const STATUS_INT0: u32 = 0x7000_0000 | 1 | (1 << 16) | (1 << 10);

fn system() -> System {
    System::new(Bios::new(vec![0; BIOS_SIZE]).unwrap())
}

fn load(system: &mut System, vaddr: u32, code: &[u32]) {
    for (n, &word) in code.iter().enumerate() {
        system.bus.write32((vaddr & 0x1fff_ffff) + 4 * n as u32, word);
    }
}

#[test]
fn vblank_interrupt_reaches_the_ee() {
    let mut system = system();
    // Unmask VBLANK_START in INTC (I_MASK at 0xb000_f010), then spin.
    let mut program = vec![
        i(LUI, 0, T0, 0xb001),
        i(ORI, 0, T1, 1 << Interrupt::VblankStart as u16),
        i(SW, T0, T1, 0xf010),
    ];
    program.extend(SPIN);
    load(&mut system, CODE, &program);
    // Handler: print 'V' then spin.
    let handler = [i(LUI, 0, T0, 0xb001), i(ORI, 0, T1, u16::from(b'V')), i(SB, T0, T1, 0xf180)];
    load(&mut system, INTERRUPT_VECTOR, &[&handler[..], &SPIN[..]].concat());

    system.ee.cop0_mut().write(cop0_reg::STATUS, STATUS_INT0);
    system.ee.set_pc(CODE);

    let timing = VideoTiming::NTSC;
    let first_vblank = timing.field_cycles - timing.vblank_cycles;
    system.run(first_vblank - 10).unwrap();
    assert!(system.bus.take_console_output().is_empty(), "too early");
    system.run(20).unwrap();
    assert_eq!(system.bus.take_console_output(), b"V");
    assert_eq!((system.ee.cop0().cause() >> 2) & 0x1f, 0, "ExcCode = interrupt");
}

#[test]
fn timer_counts_through_the_bus() {
    let mut system = system();
    // T0_MODE = CUE (bus clock), then read T0_COUNT after a delay.
    let mut program = vec![i(LUI, 0, T0, 0xb000), i(ORI, 0, T1, 1 << 7), i(SW, T0, T1, 0x0010)];
    program.extend([0; 100]); // nops
    program.push(i(LW, T0, T1, 0x0000));
    program.extend(SPIN);
    load(&mut system, CODE, &program);
    system.ee.cop0_mut().write(cop0_reg::STATUS, 0x7000_0000);
    system.ee.set_pc(CODE);

    system.run(program.len() as u64 - 2).unwrap();
    // Started counting after the SW (step 3); read 101 steps later at /2.
    assert_eq!(system.ee.gpr(T1 as usize) as u32, 50);
}

#[test]
fn vblank_toggles_gs_field_and_sets_intc_status() {
    let mut system = system();
    load(&mut system, CODE, &SPIN);
    system.ee.set_pc(CODE);
    let field = VideoTiming::NTSC.field_cycles;
    let csr = |system: &mut System| system.bus.read32(0x1200_1000);
    let before = csr(&mut system);
    system.run(field + 1).unwrap();
    assert_ne!(csr(&mut system) & (1 << 13), before & (1 << 13), "FIELD toggled");
    let both = (1 << Interrupt::VblankStart as u32) | (1 << Interrupt::VblankEnd as u32);
    assert_eq!(system.bus.intc.stat() & both, both);
}

#[test]
fn iop_signals_the_ee_through_sif() {
    const LW: u32 = 0x23;
    const T2: u32 = 10;
    let mut system = system();

    // IOP (IOP RAM 0x1000): SMFLG (0xbd00_0030) |= 0x1_0000, then spin.
    let iop_program = [i(LUI, 0, T0, 0xbd00), i(LUI, 0, T1, 0x0001), i(SW, T0, T1, 0x0030)];
    let iop_code: Vec<u8> =
        [&iop_program[..], &SPIN[..]].concat().iter().flat_map(|w| w.to_le_bytes()).collect();
    system.bus.iop_ram.as_mut_slice()[0x1000..0x1000 + iop_code.len()].copy_from_slice(&iop_code);
    system.iop.set_pc(0x8000_1000);

    // EE: poll SMFLG (0xb000_f230) until non-zero, then print 'S'.
    let ee_program = [
        i(LUI, 0, T0, 0xb001),
        i(LW, T0, T1, 0xf230),
        i(BEQ, T1, 0, 0xfffe),
        0,
        i(ORI, 0, T2, u16::from(b'S')),
        i(SB, T0, T2, 0xf180),
    ];
    load(&mut system, CODE, &[&ee_program[..], &SPIN[..]].concat());
    system.ee.set_pc(CODE);

    system.run(2_000).unwrap();
    assert_eq!(system.bus.take_console_output(), b"S");
    assert!(system.iop.cycles() > 0);
    assert!(system.iop.cycles() <= 2_000 / ps2_system::EE_CYCLES_PER_IOP_CYCLE);
}
