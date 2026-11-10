//! MIPS I interpreter for the R3000A.
//!
//! Loads write their destination through the load delay (`delay_load`);
//! everything else writes immediately (`set_reg`).

use crate::{Bus, Exception, Iop};

const RA: usize = 31;

/// Field accessors for a raw instruction word.
#[derive(Clone, Copy)]
struct Fields(u32);

impl Fields {
    fn opcode(self) -> u32 {
        self.0 >> 26
    }
    fn rs(self) -> usize {
        ((self.0 >> 21) & 0x1f) as usize
    }
    fn rt(self) -> usize {
        ((self.0 >> 16) & 0x1f) as usize
    }
    fn rd(self) -> usize {
        ((self.0 >> 11) & 0x1f) as usize
    }
    fn sa(self) -> u32 {
        (self.0 >> 6) & 0x1f
    }
    fn funct(self) -> u32 {
        self.0 & 0x3f
    }
    fn imm(self) -> u32 {
        self.0 & 0xffff
    }
    fn simm(self) -> u32 {
        i32::from(self.0 as i16) as u32
    }
    fn target(self) -> u32 {
        self.0 & 0x03ff_ffff
    }
}

impl Iop {
    pub(crate) fn execute<B: Bus>(&mut self, bus: &mut B, word: u32) {
        let i = Fields(word);
        let (rs, rt) = (i.rs(), i.rt());
        let (s, t) = (self.gpr[rs], self.gpr[rt]);
        match i.opcode() {
            0x00 => self.special(i),
            0x01 => self.regimm(i),
            0x02 => self.op_j(bus, (self.pc & 0xf000_0000) | (i.target() << 2)),
            0x03 => {
                self.set_reg(RA, self.next_pc);
                self.jump((self.pc & 0xf000_0000) | (i.target() << 2));
            }
            0x04 => self.branch(s == t, i),
            0x05 => self.branch(s != t, i),
            0x06 => self.branch(s as i32 <= 0, i),
            0x07 => self.branch(s as i32 > 0, i),
            0x08 => match (s as i32).checked_add(i.simm() as i32) {
                Some(value) => self.set_reg(rt, value as u32),
                None => self.raise(Exception::Overflow),
            },
            0x09 => self.set_reg(rt, s.wrapping_add(i.simm())),
            0x0a => self.set_reg(rt, u32::from((s as i32) < i.simm() as i32)),
            0x0b => self.set_reg(rt, u32::from(s < i.simm())),
            0x0c => self.set_reg(rt, s & i.imm()),
            0x0d => self.set_reg(rt, s | i.imm()),
            0x0e => self.set_reg(rt, s ^ i.imm()),
            0x0f => self.set_reg(rt, i.imm() << 16),
            0x10 => self.cop0_op(i),
            0x11..=0x13 => self.raise_coprocessor_unusable(i.opcode() & 3),
            0x20 => self.load_with(bus, i, |v: u8| v as i8 as u32),
            0x21 => self.load_with(bus, i, |v: u16| v as i16 as u32),
            0x22 => self.op_lwl(bus, i),
            0x23 => self.load_with(bus, i, |v: u32| v),
            0x24 => self.load_with(bus, i, |v: u8| u32::from(v)),
            0x25 => self.load_with(bus, i, |v: u16| u32::from(v)),
            0x26 => self.op_lwr(bus, i),
            0x28 => self.store(bus, address(s, i), t as u8),
            0x29 => self.store(bus, address(s, i), t as u16),
            0x2a => self.op_swl(bus, i),
            0x2b => self.store(bus, address(s, i), t),
            0x2e => self.op_swr(bus, i),
            0x30..=0x33 | 0x38..=0x3b => self.raise_coprocessor_unusable(i.opcode() & 3),
            _ => self.raise(Exception::ReservedInstruction),
        }
    }

    fn special(&mut self, i: Fields) {
        let (rd, sa) = (i.rd(), i.sa());
        let (s, t) = (self.gpr[i.rs()], self.gpr[i.rt()]);
        match i.funct() {
            0x00 => self.set_reg(rd, t << sa),
            0x02 => self.set_reg(rd, t >> sa),
            0x03 => self.set_reg(rd, ((t as i32) >> sa) as u32),
            0x04 => self.set_reg(rd, t << (s & 0x1f)),
            0x06 => self.set_reg(rd, t >> (s & 0x1f)),
            0x07 => self.set_reg(rd, ((t as i32) >> (s & 0x1f)) as u32),
            0x08 => self.jump(s),
            0x09 => {
                self.set_reg(rd, self.next_pc);
                self.jump(s);
            }
            0x0c => self.raise(Exception::Syscall),
            0x0d => self.raise(Exception::Breakpoint),
            0x10 => self.set_reg(rd, self.hi),
            0x11 => self.hi = s,
            0x12 => self.set_reg(rd, self.lo),
            0x13 => self.lo = s,
            0x18 => {
                let product = i64::from(s as i32) * i64::from(t as i32);
                (self.hi, self.lo) = ((product >> 32) as u32, product as u32);
            }
            0x19 => {
                let product = u64::from(s) * u64::from(t);
                (self.hi, self.lo) = ((product >> 32) as u32, product as u32);
            }
            0x1a => (self.lo, self.hi) = signed_divide(s, t),
            0x1b => (self.lo, self.hi) = unsigned_divide(s, t),
            0x20 => match (s as i32).checked_add(t as i32) {
                Some(value) => self.set_reg(rd, value as u32),
                None => self.raise(Exception::Overflow),
            },
            0x21 => self.set_reg(rd, s.wrapping_add(t)),
            0x22 => match (s as i32).checked_sub(t as i32) {
                Some(value) => self.set_reg(rd, value as u32),
                None => self.raise(Exception::Overflow),
            },
            0x23 => self.set_reg(rd, s.wrapping_sub(t)),
            0x24 => self.set_reg(rd, s & t),
            0x25 => self.set_reg(rd, s | t),
            0x26 => self.set_reg(rd, s ^ t),
            0x27 => self.set_reg(rd, !(s | t)),
            0x2a => self.set_reg(rd, u32::from((s as i32) < (t as i32))),
            0x2b => self.set_reg(rd, u32::from(s < t)),
            _ => self.raise(Exception::ReservedInstruction),
        }
    }

    /// REGIMM: bit 0 of `rt` selects `>= 0`, and `rt & 0x1e == 0x10` links
    /// (other encodings alias to `BLTZ`/`BGEZ`, as on hardware).
    fn regimm(&mut self, i: Fields) {
        let s = self.gpr[i.rs()] as i32;
        let taken = if i.rt() & 1 != 0 { s >= 0 } else { s < 0 };
        if i.rt() & 0x1e == 0x10 {
            self.set_reg(RA, self.next_pc);
        }
        self.branch(taken, i);
    }

    fn cop0_op(&mut self, i: Fields) {
        match i.rs() {
            0x00 => self.delay_load(i.rt(), self.cop0.read(i.rd())),
            0x04 => self.cop0.write(i.rd(), self.gpr[i.rt()]),
            0x10 if i.funct() == 0x10 => self.cop0.return_from_exception(),
            _ => self.raise(Exception::ReservedInstruction),
        }
    }

    fn branch(&mut self, taken: bool, i: Fields) {
        if taken {
            self.jump(self.pc.wrapping_add(i.simm() << 2));
        }
    }

    fn load_with<T: crate::cpu::Access, B: Bus>(
        &mut self,
        bus: &mut B,
        i: Fields,
        extend: impl Fn(T) -> u32,
    ) {
        if let Some(value) = self.load::<T, B>(bus, address(self.gpr[i.rs()], i)) {
            self.delay_load(i.rt(), extend(value));
        }
    }

    fn op_lwl<B: Bus>(&mut self, bus: &mut B, i: Fields) {
        let addr = address(self.gpr[i.rs()], i);
        let Some(memory) = self.load::<u32, B>(bus, addr & !3) else { return };
        let shift = (addr & 3) * 8;
        let keep = (u64::from(u32::MAX) >> (shift + 8)) as u32;
        let value = (self.reg_with_in_flight(i.rt()) & keep) | (memory << (24 - shift));
        self.delay_load(i.rt(), value);
    }

    fn op_lwr<B: Bus>(&mut self, bus: &mut B, i: Fields) {
        let addr = address(self.gpr[i.rs()], i);
        let Some(memory) = self.load::<u32, B>(bus, addr & !3) else { return };
        let shift = (addr & 3) * 8;
        let keep = if shift == 0 { 0 } else { !(u32::MAX >> shift) };
        let value = (self.reg_with_in_flight(i.rt()) & keep) | (memory >> shift);
        self.delay_load(i.rt(), value);
    }

    fn op_swl<B: Bus>(&mut self, bus: &mut B, i: Fields) {
        let addr = address(self.gpr[i.rs()], i);
        let Some(memory) = self.load::<u32, B>(bus, addr & !3) else { return };
        let shift = (addr & 3) * 8;
        let keep = ((u64::from(u32::MAX) << (shift + 8)) & u64::from(u32::MAX)) as u32;
        self.store(bus, addr & !3, (memory & keep) | (self.gpr[i.rt()] >> (24 - shift)));
    }

    fn op_swr<B: Bus>(&mut self, bus: &mut B, i: Fields) {
        let addr = address(self.gpr[i.rs()], i);
        let Some(memory) = self.load::<u32, B>(bus, addr & !3) else { return };
        let shift = (addr & 3) * 8;
        let keep = !(u32::MAX << shift);
        self.store(bus, addr & !3, (memory & keep) | (self.gpr[i.rt()] << shift));
    }
}

/// Effective address `base + simm`.
fn address(base: u32, i: Fields) -> u32 {
    base.wrapping_add(i.simm())
}

/// Signed division; by zero gives `(rs < 0 ? 1 : -1, rs)`, `MIN / -1` gives
/// `(MIN, 0)`. Returns `(lo, hi)`.
fn signed_divide(n: u32, d: u32) -> (u32, u32) {
    match d {
        0 => (if (n as i32) < 0 { 1 } else { u32::MAX }, n),
        _ => ((n as i32).wrapping_div(d as i32) as u32, (n as i32).wrapping_rem(d as i32) as u32),
    }
}

/// Unsigned division; by zero gives `(u32::MAX, rs)`. Returns `(lo, hi)`.
fn unsigned_divide(n: u32, d: u32) -> (u32, u32) {
    match d {
        0 => (u32::MAX, n),
        _ => (n / d, n % d),
    }
}
