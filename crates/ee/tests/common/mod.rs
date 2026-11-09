//! Shared helpers for interpreter integration tests: a flat RAM bus and a
//! minimal instruction encoder.

#![allow(dead_code, unreachable_pub)]

use ps2_ee::{Bus, Ee, cop0_reg};

/// Virtual address (KSEG0) where test programs are loaded.
pub const PROGRAM_BASE: u32 = 0x8001_0000;
/// Virtual address (KSEG0) of a scratch data area.
pub const DATA_BASE: u32 = 0x8002_0000;
/// Status with BEV/ERL cleared: kernel mode, COP0/1 usable, normal vectors.
pub const STATUS_KERNEL: u32 = 0x3000_0000;

const RAM_SIZE: usize = 4 * 1024 * 1024;

/// Flat little-endian RAM mirrored across the physical address space.
pub struct TestBus {
    pub ram: Vec<u8>,
}

impl TestBus {
    pub fn new() -> Self {
        Self { ram: vec![0; RAM_SIZE] }
    }

    fn slice(&mut self, addr: u32, len: usize) -> &mut [u8] {
        let start = addr as usize & (RAM_SIZE - 1);
        &mut self.ram[start..start + len]
    }

    /// Reads a word at a virtual KSEG0/KSEG1 address.
    pub fn word(&mut self, vaddr: u32) -> u32 {
        self.read32(vaddr & 0x1fff_ffff)
    }

    /// Writes a word at a virtual KSEG0/KSEG1 address.
    pub fn set_word(&mut self, vaddr: u32, value: u32) {
        self.write32(vaddr & 0x1fff_ffff, value);
    }
}

macro_rules! bus_access {
    ($read:ident, $write:ident, $ty:ty) => {
        fn $read(&mut self, addr: u32) -> $ty {
            <$ty>::from_le_bytes(self.slice(addr, size_of::<$ty>()).try_into().unwrap())
        }

        fn $write(&mut self, addr: u32, value: $ty) {
            self.slice(addr, size_of::<$ty>()).copy_from_slice(&value.to_le_bytes());
        }
    };
}

impl Bus for TestBus {
    bus_access!(read8, write8, u8);
    bus_access!(read16, write16, u16);
    bus_access!(read32, write32, u32);
    bus_access!(read64, write64, u64);
    bus_access!(read128, write128, u128);
}

/// Loads `program` at [`PROGRAM_BASE`] and returns a core ready to run it
/// in kernel mode with normal exception vectors.
pub fn setup(program: &[u32]) -> (Ee, TestBus) {
    let mut bus = TestBus::new();
    for (n, &word) in program.iter().enumerate() {
        bus.set_word(PROGRAM_BASE + 4 * n as u32, word);
    }
    let mut ee = Ee::new();
    ee.cop0_mut().write(cop0_reg::STATUS, STATUS_KERNEL);
    ee.set_pc(PROGRAM_BASE);
    (ee, bus)
}

/// Runs `program` for `steps` instructions.
pub fn run(program: &[u32], steps: u64) -> (Ee, TestBus) {
    let (mut ee, mut bus) = setup(program);
    ee.run(&mut bus, steps).expect("program uses only implemented instructions");
    (ee, bus)
}

/// Low doubleword of a GPR.
pub fn gpr(ee: &Ee, index: usize) -> u64 {
    ee.gpr(index) as u64
}

/// Minimal R5900 encoder for the instructions used in tests.
#[rustfmt::skip]
pub mod asm {
    pub const ZERO: u32 = 0;
    pub const AT: u32 = 1;
    pub const V0: u32 = 2;
    pub const V1: u32 = 3;
    pub const A0: u32 = 4;
    pub const A1: u32 = 5;
    pub const A2: u32 = 6;
    pub const A3: u32 = 7;
    pub const T0: u32 = 8;
    pub const T1: u32 = 9;
    pub const T2: u32 = 10;
    pub const RA: u32 = 31;

    pub fn r(rs: u32, rt: u32, rd: u32, sa: u32, funct: u32) -> u32 {
        (rs << 21) | (rt << 16) | (rd << 11) | (sa << 6) | funct
    }

    pub fn i(opcode: u32, rs: u32, rt: u32, imm: i32) -> u32 {
        (opcode << 26) | (rs << 21) | (rt << 16) | (imm as u32 & 0xffff)
    }

    pub fn mmi(rs: u32, rt: u32, rd: u32, sa: u32, funct: u32) -> u32 {
        (0x1c << 26) | r(rs, rt, rd, sa, funct)
    }

    pub fn cop(n: u32, sub: u32, rt: u32, rd: u32, sa: u32, funct: u32) -> u32 {
        ((0x10 + n) << 26) | r(sub, rt, rd, sa, funct)
    }

    pub const NOP: u32 = 0;
    pub const SYSCALL: u32 = 0x0c;
    pub const ERET: u32 = (0x10 << 26) | (0x10 << 21) | 0x18;

    pub fn sll(rd: u32, rt: u32, sa: u32) -> u32 { r(0, rt, rd, sa, 0x00) }
    pub fn jr(rs: u32) -> u32 { r(rs, 0, 0, 0, 0x08) }
    pub fn mfhi(rd: u32) -> u32 { r(0, 0, rd, 0, 0x10) }
    pub fn mflo(rd: u32) -> u32 { r(0, 0, rd, 0, 0x12) }
    pub fn mult(rd: u32, rs: u32, rt: u32) -> u32 { r(rs, rt, rd, 0, 0x18) }
    pub fn div(rs: u32, rt: u32) -> u32 { r(rs, rt, 0, 0, 0x1a) }
    pub fn add(rd: u32, rs: u32, rt: u32) -> u32 { r(rs, rt, rd, 0, 0x20) }
    pub fn addu(rd: u32, rs: u32, rt: u32) -> u32 { r(rs, rt, rd, 0, 0x21) }
    pub fn daddu(rd: u32, rs: u32, rt: u32) -> u32 { r(rs, rt, rd, 0, 0x2d) }
    pub fn dsll32(rd: u32, rt: u32, sa: u32) -> u32 { r(0, rt, rd, sa, 0x3c) }

    pub fn beq(rs: u32, rt: u32, offset: i32) -> u32 { i(0x04, rs, rt, offset) }
    pub fn bne(rs: u32, rt: u32, offset: i32) -> u32 { i(0x05, rs, rt, offset) }
    pub fn beql(rs: u32, rt: u32, offset: i32) -> u32 { i(0x14, rs, rt, offset) }
    pub fn addiu(rt: u32, rs: u32, imm: i32) -> u32 { i(0x09, rs, rt, imm) }
    pub fn ori(rt: u32, rs: u32, imm: i32) -> u32 { i(0x0d, rs, rt, imm) }
    pub fn lui(rt: u32, imm: i32) -> u32 { i(0x0f, 0, rt, imm) }
    pub fn jal(target: u32) -> u32 { (0x03 << 26) | ((target >> 2) & 0x03ff_ffff) }

    pub fn lq(rt: u32, base: u32, offset: i32) -> u32 { i(0x1e, base, rt, offset) }
    pub fn sq(rt: u32, base: u32, offset: i32) -> u32 { i(0x1f, base, rt, offset) }
    pub fn lb(rt: u32, base: u32, offset: i32) -> u32 { i(0x20, base, rt, offset) }
    pub fn lwl(rt: u32, base: u32, offset: i32) -> u32 { i(0x22, base, rt, offset) }
    pub fn lw(rt: u32, base: u32, offset: i32) -> u32 { i(0x23, base, rt, offset) }
    pub fn lhu(rt: u32, base: u32, offset: i32) -> u32 { i(0x25, base, rt, offset) }
    pub fn lwr(rt: u32, base: u32, offset: i32) -> u32 { i(0x26, base, rt, offset) }
    pub fn sb(rt: u32, base: u32, offset: i32) -> u32 { i(0x28, base, rt, offset) }
    pub fn swl(rt: u32, base: u32, offset: i32) -> u32 { i(0x2a, base, rt, offset) }
    pub fn sw(rt: u32, base: u32, offset: i32) -> u32 { i(0x2b, base, rt, offset) }
    pub fn swr(rt: u32, base: u32, offset: i32) -> u32 { i(0x2e, base, rt, offset) }
    pub fn ld(rt: u32, base: u32, offset: i32) -> u32 { i(0x37, base, rt, offset) }
    pub fn sd(rt: u32, base: u32, offset: i32) -> u32 { i(0x3f, base, rt, offset) }

    pub fn mtc0(rt: u32, rd: u32) -> u32 { cop(0, 0x04, rt, rd, 0, 0) }
    pub fn mtc1(rt: u32, fs: u32) -> u32 { cop(1, 0x04, rt, fs, 0, 0) }
    pub fn mfc1(rt: u32, fs: u32) -> u32 { cop(1, 0x00, rt, fs, 0, 0) }
    pub fn cfc1(rt: u32, fs: u32) -> u32 { cop(1, 0x02, rt, fs, 0, 0) }
    pub fn fpu_s(funct: u32, fd: u32, fs: u32, ft: u32) -> u32 { cop(1, 0x10, ft, fs, fd, funct) }
    pub fn bc1t(offset: i32) -> u32 { (0x11 << 26) | (0x08 << 21) | (1 << 16) | (offset as u32 & 0xffff) }

    pub fn mtsab(rs: u32, imm: i32) -> u32 { i(0x01, rs, 0x18, imm) }
}
