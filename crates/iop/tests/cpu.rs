//! R3000A behaviour: load delay, exceptions, RFE, cache isolation.

use ps2_iop::{Bus, Exception, Iop, cop0_reg};

const RAM_SIZE: usize = 2 * 1024 * 1024;
const CODE: u32 = 0x8000_1000;
const DATA: u32 = 0x8000_8000;
const VECTOR: u32 = 0x8000_0080;

struct Ram(Vec<u8>);

impl Ram {
    fn slice(&mut self, addr: u32, len: usize) -> &mut [u8] {
        let start = addr as usize & (RAM_SIZE - 1);
        &mut self.0[start..start + len]
    }
}

impl Bus for Ram {
    fn read8(&mut self, addr: u32) -> u8 {
        self.slice(addr, 1)[0]
    }
    fn read16(&mut self, addr: u32) -> u16 {
        u16::from_le_bytes(self.slice(addr, 2).try_into().unwrap())
    }
    fn read32(&mut self, addr: u32) -> u32 {
        u32::from_le_bytes(self.slice(addr, 4).try_into().unwrap())
    }
    fn write8(&mut self, addr: u32, value: u8) {
        self.slice(addr, 1)[0] = value;
    }
    fn write16(&mut self, addr: u32, value: u16) {
        self.slice(addr, 2).copy_from_slice(&value.to_le_bytes());
    }
    fn write32(&mut self, addr: u32, value: u32) {
        self.slice(addr, 4).copy_from_slice(&value.to_le_bytes());
    }
}

const fn i(op: u32, rs: u32, rt: u32, imm: u16) -> u32 {
    (op << 26) | (rs << 21) | (rt << 16) | imm as u32
}
const fn r(rs: u32, rt: u32, rd: u32, sa: u32, funct: u32) -> u32 {
    (rs << 21) | (rt << 16) | (rd << 11) | (sa << 6) | funct
}

const T0: u32 = 8;
const T1: u32 = 9;
const T2: u32 = 10;
const A0: u32 = 4;
const RA: u32 = 31;
const NOP: u32 = 0;
const fn lw(rt: u32, base: u32, off: u16) -> u32 {
    i(0x23, base, rt, off)
}
const fn addu(rd: u32, rs: u32, rt: u32) -> u32 {
    r(rs, rt, rd, 0, 0x21)
}
const fn addiu(rt: u32, rs: u32, imm: u16) -> u32 {
    i(0x09, rs, rt, imm)
}
const fn lui(rt: u32, imm: u16) -> u32 {
    i(0x0f, 0, rt, imm)
}
const fn sw(rt: u32, base: u32, off: u16) -> u32 {
    i(0x2b, base, rt, off)
}

/// Loads `program` at `CODE` with `a0 = DATA`, kernel mode, normal vectors.
fn setup(program: &[u32]) -> (Iop, Ram) {
    let mut ram = Ram(vec![0; RAM_SIZE]);
    for (n, &word) in program.iter().enumerate() {
        ram.write32((CODE & 0x1fff_ffff) + 4 * n as u32, word);
    }
    let mut iop = Iop::new();
    iop.cop0_mut().write(cop0_reg::STATUS, 0);
    iop.set_gpr(A0 as usize, DATA);
    iop.set_pc(CODE);
    (iop, ram)
}

fn exc_code(iop: &Iop) -> u32 {
    (iop.cop0().cause() >> 2) & 0x1f
}

#[test]
fn loaded_value_is_not_visible_in_the_delay_slot() {
    let (mut iop, mut ram) = setup(&[lw(T0, A0, 0), addu(T1, T0, 0), addu(T2, T0, 0)]);
    ram.write32(DATA & 0x1fff_ffff, 42);
    iop.set_gpr(T0 as usize, 7);
    iop.run(&mut ram, 3);
    assert_eq!(iop.gpr(T1 as usize), 7, "old value in the load delay slot");
    assert_eq!(iop.gpr(T2 as usize), 42);
}

#[test]
fn write_in_delay_slot_wins_over_the_load() {
    let (mut iop, mut ram) = setup(&[lw(T0, A0, 0), addiu(T0, 0, 5), NOP]);
    ram.write32(DATA & 0x1fff_ffff, 42);
    iop.run(&mut ram, 3);
    assert_eq!(iop.gpr(T0 as usize), 5);
}

#[test]
fn lwl_lwr_merge_with_in_flight_load() {
    // Unaligned word at DATA+1 via the usual lwr/lwl pair, back to back.
    let program = [i(0x26, A0, T0, 1), i(0x22, A0, T0, 4), NOP];
    let (mut iop, mut ram) = setup(&program);
    ram.write32(DATA & 0x1fff_ffff, 0x4433_2211);
    ram.write32((DATA & 0x1fff_ffff) + 4, 0x8877_6655);
    iop.run(&mut ram, 3);
    assert_eq!(iop.gpr(T0 as usize), 0x5544_3322);
}

#[test]
fn cache_isolation_discards_stores() {
    let (mut iop, mut ram) = setup(&[addiu(T0, 0, 9), sw(T0, A0, 0)]);
    iop.cop0_mut().write(cop0_reg::STATUS, 1 << 16);
    iop.run(&mut ram, 2);
    assert_eq!(ram.read32(DATA & 0x1fff_ffff), 0);
}

#[test]
fn syscall_pushes_mode_stack_and_rfe_pops_it() {
    let (mut iop, mut ram) = setup(&[r(0, 0, 0, 0, 0x0c)]);
    // Handler: rfe (cop0 0x10 / funct 0x10) in the delay slot of jr k0.
    let handler = [r(26, 0, 0, 0, 0x08), (0x10 << 26) | (0x10 << 21) | 0x10];
    for (n, &word) in handler.iter().enumerate() {
        ram.write32((VECTOR & 0x1fff_ffff) + 4 * n as u32, word);
    }
    iop.cop0_mut().write(cop0_reg::STATUS, 0b11); // KUc | IEc
    iop.set_gpr(26, CODE + 4);
    iop.step(&mut ram);
    assert_eq!(exc_code(&iop), Exception::Syscall.code());
    assert_eq!(iop.cop0().read(cop0_reg::EPC), CODE);
    assert_eq!(iop.cop0().status() & 0x3f, 0b1100);
    assert_eq!(iop.pc(), VECTOR);
    iop.run(&mut ram, 2);
    assert_eq!(iop.cop0().status() & 0x3f, 0b00_00_11, "RFE: prev -> current, old -> prev");
    assert_eq!(iop.pc(), CODE + 4);
}

#[test]
fn overflow_in_delay_slot_sets_bd() {
    let program = [i(0x04, 0, 0, 4), r(T0, T0, T1, 0, 0x20)];
    let (mut iop, mut ram) = setup(&program);
    iop.set_gpr(T0 as usize, 0x7fff_ffff);
    iop.run(&mut ram, 2);
    assert_eq!(exc_code(&iop), Exception::Overflow.code());
    assert_eq!(iop.cop0().read(cop0_reg::EPC), CODE);
    assert_ne!(iop.cop0().cause() & (1 << 31), 0);
    assert_eq!(iop.gpr(T1 as usize), 0);
}

#[test]
fn interrupt_taken_only_when_enabled_and_unmasked() {
    let (mut iop, mut ram) = setup(&[NOP; 4]);
    iop.set_interrupt(true);
    iop.step(&mut ram);
    assert_eq!(iop.pc(), CODE + 4, "IEc clear");
    iop.cop0_mut().write(cop0_reg::STATUS, 1 | (1 << 10));
    iop.step(&mut ram);
    assert_eq!(exc_code(&iop), Exception::Interrupt.code());
    assert_eq!(iop.cop0().read(cop0_reg::EPC), CODE + 4);
}

#[test]
fn regimm_link_and_division_edge_cases() {
    let program = [
        i(0x01, 0, 0x11, 4), // bgezal zero, +4 (taken, links)
        NOP,
        lui(T0, 0x8000),
        addiu(T1, 0, 0xffff),
        r(T0, T1, 0, 0, 0x1a), // div MIN / -1
    ];
    let (mut iop, mut ram) = setup(&program);
    iop.run(&mut ram, 2);
    assert_eq!(iop.gpr(RA as usize), CODE + 8);
    assert_eq!(iop.pc(), CODE + 20);

    let (mut iop, mut ram) = setup(&program[2..]);
    iop.run(&mut ram, 3);
    assert_eq!((iop.lo(), iop.hi()), (0x8000_0000, 0));
}

#[test]
fn misaligned_load_raises_address_error() {
    let (mut iop, mut ram) = setup(&[lw(T0, A0, 2)]);
    iop.step(&mut ram);
    assert_eq!(exc_code(&iop), Exception::AddressLoad.code());
    assert_eq!(iop.cop0().read(cop0_reg::BAD_VADDR), DATA + 2);
}

/// RAM that records [`Bus::import_call`] reports.
struct Recorder {
    ram: Ram,
    calls: Vec<(u32, u16, u32)>,
}

impl Bus for Recorder {
    fn read8(&mut self, addr: u32) -> u8 {
        self.ram.read8(addr)
    }
    fn read16(&mut self, addr: u32) -> u16 {
        self.ram.read16(addr)
    }
    fn read32(&mut self, addr: u32) -> u32 {
        self.ram.read32(addr)
    }
    fn write8(&mut self, addr: u32, value: u8) {
        self.ram.write8(addr, value);
    }
    fn write16(&mut self, addr: u32, value: u16) {
        self.ram.write16(addr, value);
    }
    fn write32(&mut self, addr: u32, value: u32) {
        self.ram.write32(addr, value);
    }
    fn import_call(&mut self, stub: u32, index: u16, gpr: &[u32; 32]) {
        self.calls.push((stub, index, gpr[A1 as usize]));
    }
}

const A1: u32 = 5;
const fn j(target: u32) -> u32 {
    (0x02 << 26) | ((target >> 2) & 0x03ff_ffff)
}

#[test]
fn jump_through_an_import_stub_is_reported_with_in_flight_load() {
    let target = CODE + 0x100;
    // lw a1 is still in flight when the stub's J executes.
    let (mut iop, ram) = setup(&[lw(A1, A0, 0), j(target), addiu(0, 0, 14), NOP]);
    let mut bus = Recorder { ram, calls: Vec::new() };
    bus.write32(DATA & 0x1fff_ffff, 0x1234);
    iop.run(&mut bus, 3);
    assert_eq!(bus.calls, [((CODE & 0x1fff_ffff) + 4, 14, 0x1234)]);
    assert_eq!(iop.pc(), target);
}

#[test]
fn plain_jump_is_not_an_import_call() {
    let (mut iop, ram) = setup(&[j(CODE + 0x100), NOP]);
    let mut bus = Recorder { ram, calls: Vec::new() };
    iop.run(&mut bus, 2);
    assert!(bus.calls.is_empty());
}

#[test]
fn idle_loops_skip_whole_trips_round() {
    let jump_to_self = (0x02 << 26) | ((CODE >> 2) & 0x03ff_ffff);
    let branch_to_self = i(0x04, 0, 0, 0xffff);
    for head in [jump_to_self, branch_to_self] {
        // From the jump and from its delay slot.
        for before in 0..2 {
            let (mut stepped, mut ram) = setup(&[head, NOP]);
            let mut skipped = stepped.clone();
            for _ in 0..before + 9 {
                stepped.step(&mut ram);
            }
            for _ in 0..before {
                skipped.step(&mut ram);
            }
            assert_eq!(skipped.skip_idle(&mut ram, 9), 8);
            skipped.step(&mut ram);
            assert_eq!(format!("{skipped:?}"), format!("{stepped:?}"), "{head:#x} from {before}");
        }
    }

    // Not idle: something in the slot, an interrupt to take, a loop that
    // goes elsewhere.
    let (mut iop, mut ram) = setup(&[jump_to_self, addiu(T0, T0, 1)]);
    assert_eq!(iop.skip_idle(&mut ram, 10), 0);
    let (mut iop, mut ram) = setup(&[jump_to_self, NOP]);
    iop.cop0_mut().write(cop0_reg::STATUS, 1 | (1 << 10));
    iop.set_interrupt(true);
    assert_eq!(iop.skip_idle(&mut ram, 10), 0);
    let (mut iop, mut ram) = setup(&[jump_to_self + 1, NOP]);
    assert_eq!(iop.skip_idle(&mut ram, 10), 0);
}
