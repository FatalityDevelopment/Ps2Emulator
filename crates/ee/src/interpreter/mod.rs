//! Reference interpreter: instruction decoding and dispatch.
//!
//! Each primary opcode group is decoded here; non-trivial instruction
//! semantics live in the sibling modules, grouped by functional unit.
//! Trivial one-line operations are written inline in the dispatch tables
//! to keep the decode readable at a glance.

mod alu;
mod branch;
mod cop0;
mod cop1;
mod cop2;
mod load_store;
mod mmi;
mod muldiv;

use crate::{Bus, Ee, EeError, Exception, Instruction, cpu::sign_extend32, memory::Target};

type ExecResult = Result<(), EeError>;

impl Ee {
    /// Executes one decoded instruction (inlined into [`Ee::step`]).
    #[inline(always)]
    pub(crate) fn execute<B: Bus>(&mut self, bus: &mut B, i: Instruction) -> ExecResult {
        let (rs, rt) = (i.rs(), i.rt());
        match i.opcode() {
            0x00 => return self.special(i),
            0x01 => self.regimm(i),
            0x02 => self.op_j(i),
            0x03 => self.op_jal(i),
            0x04 => self.branch(self.gpr64(rs) == self.gpr64(rt), i),
            0x05 => self.branch(self.gpr64(rs) != self.gpr64(rt), i),
            0x06 => self.branch(self.gpr64(rs) as i64 <= 0, i),
            0x07 => self.branch(self.gpr64(rs) as i64 > 0, i),
            0x08 => self.op_addi(i),
            0x09 => self.set_gpr32(rt, self.gpr32(rs).wrapping_add(i.simm() as u32)),
            0x0a => self.set_gpr64(rt, u64::from((self.gpr64(rs) as i64) < i.simm64() as i64)),
            0x0b => self.set_gpr64(rt, u64::from(self.gpr64(rs) < i.simm64())),
            0x0c => self.set_gpr64(rt, self.gpr64(rs) & u64::from(i.imm())),
            0x0d => self.set_gpr64(rt, self.gpr64(rs) | u64::from(i.imm())),
            0x0e => self.set_gpr64(rt, self.gpr64(rs) ^ u64::from(i.imm())),
            0x0f => self.set_gpr32(rt, i.imm() << 16),
            0x10 => self.cop0_group(i),
            0x11 => self.cop1_group(i),
            0x12 => return self.cop2_group(bus, i),
            0x14 => self.branch_likely(self.gpr64(rs) == self.gpr64(rt), i),
            0x15 => self.branch_likely(self.gpr64(rs) != self.gpr64(rt), i),
            0x16 => self.branch_likely(self.gpr64(rs) as i64 <= 0, i),
            0x17 => self.branch_likely(self.gpr64(rs) as i64 > 0, i),
            0x18 => self.op_daddi(i),
            0x19 => self.set_gpr64(rt, self.gpr64(rs).wrapping_add(i.simm64())),
            0x1a => self.op_ldl(bus, i),
            0x1b => self.op_ldr(bus, i),
            0x1c => self.mmi(i),
            0x1e => self.op_lq(bus, i),
            0x1f => self.op_sq(bus, i),
            0x20 => self.load_signed::<u8, B>(bus, i),
            0x21 => self.load_signed::<u16, B>(bus, i),
            0x22 => self.op_lwl(bus, i),
            0x23 => self.load_signed::<u32, B>(bus, i),
            0x24 => self.load_unsigned::<u8, B>(bus, i),
            0x25 => self.load_unsigned::<u16, B>(bus, i),
            0x26 => self.op_lwr(bus, i),
            0x27 => self.load_unsigned::<u32, B>(bus, i),
            0x28 => self.store_gpr::<u8, B>(bus, i),
            0x29 => self.store_gpr::<u16, B>(bus, i),
            0x2a => self.op_swl(bus, i),
            0x2b => self.store_gpr::<u32, B>(bus, i),
            0x2c => self.op_sdl(bus, i),
            0x2d => self.op_sdr(bus, i),
            0x2e => self.op_swr(bus, i),
            // CACHE and PREF: caches are not modelled.
            0x2f | 0x33 => {}
            0x31 => self.op_lwc1(bus, i),
            0x36 => return self.op_lqc2(bus, i),
            0x37 => self.load_unsigned::<u64, B>(bus, i),
            0x39 => self.op_swc1(bus, i),
            0x3e => return self.op_sqc2(bus, i),
            0x3f => self.store_gpr::<u64, B>(bus, i),
            _ => self.raise(Exception::ReservedInstruction),
        }
        Ok(())
    }

    /// Executes the next instruction if it is *self-contained*, and returns
    /// whether it did: one whose effects stay in the registers (other than
    /// COP0's), VU0, main RAM and the scratchpad. Neither the clock nor
    /// any deadline, interrupt or device can tell when it ran, so the
    /// recompiler runs it between blocks without going back to the host.
    ///
    /// Does what [`Ee::step`] does but for the clock, which the caller
    /// moves on by a cycle; after a taken branch the next one is its delay
    /// slot. An instruction that would raise an exception is
    /// left to `step`, but for reserved encodings, which raise theirs here.
    #[inline(never)]
    pub(crate) fn step_self_contained<B: Bus>(&mut self, bus: &mut B) -> bool {
        let pc = self.pc;
        let Target::Physical(at) = self.translate(pc) else { return false };
        if pc % 4 != 0 || bus.code_page(at).is_none() {
            return false;
        }
        let i = Instruction(bus.read32(at));
        if !self.is_self_contained(bus, i) {
            return false;
        }
        self.current_pc = pc;
        self.in_delay_slot = std::mem::take(&mut self.branch_pending);
        self.pc = self.next_pc;
        self.next_pc = self.pc.wrapping_add(4);
        let result = match i.opcode() {
            0x11 => {
                self.cop1_group(i);
                Ok(())
            }
            0x12 => self.cop2_group(bus, i),
            0x1c => {
                self.mmi(i);
                Ok(())
            }
            0x36 => self.op_lqc2(bus, i),
            0x3e => self.op_sqc2(bus, i),
            _ => self.execute(bus, i),
        };
        debug_assert!(result.is_ok(), "self-contained instructions are implemented");
        true
    }

    /// Whether `i` qualifies for [`Ee::step_self_contained`].
    fn is_self_contained<B: Bus>(&mut self, bus: &mut B, i: Instruction) -> bool {
        // Bytes the access must be aligned to; 1 where the instruction
        // drops the low address bits itself.
        let align = match i.opcode() {
            // JR, JALR, DIV, DIVU, MFSA, MTSA.
            0x00 => return matches!(i.funct(), 0x08 | 0x09 | 0x1a | 0x1b | 0x28 | 0x29),
            // The branches, MTSAB, MTSAH.
            0x01 => return matches!(i.rt(), 0x00..=0x03 | 0x10..=0x13 | 0x18 | 0x19),
            // The other jumps and branches.
            0x02..=0x07 | 0x14..=0x17 => return true,
            0x11 => return self.cop0.coprocessor_usable(1),
            // Not the control writes that reach VU1.
            0x12 => {
                let reaches_vu1 = i.rs() == 0x06 && matches!(i.rd(), 28 | 31);
                return !reaches_vu1 && self.cop0.coprocessor_usable(2) && bus.vu0().is_some();
            }
            0x1c => return true,
            // LWC1, SWC1.
            0x31 | 0x39 if self.cop0.coprocessor_usable(1) => 4,
            // LQC2, SQC2.
            0x36 | 0x3e if self.cop0.coprocessor_usable(2) && bus.vu0().is_some() => 1,
            // The left/right forms, LQ, SQ, and byte accesses.
            0x1a | 0x1b | 0x1e | 0x1f | 0x20 | 0x22 | 0x24 | 0x26 | 0x28 | 0x2a | 0x2c..=0x2e => 1,
            0x21 | 0x25 | 0x29 => 2,
            0x23 | 0x27 | 0x2b => 4,
            0x37 | 0x3f => 8,
            _ => return false,
        };
        let address = self.gpr32(i.rs()).wrapping_add(i.simm() as u32);
        let memory = match self.translate(address) {
            Target::Scratchpad(_) => true,
            Target::Physical(at) => bus.ram().is_some_and(|ram| (at as usize) < ram.len()),
        };
        memory && address % align == 0
    }

    /// SPECIAL (opcode 0x00): register-register operations.
    #[inline(always)]
    fn special(&mut self, i: Instruction) -> Result<(), EeError> {
        let (rs, rt, rd, sa) = (i.rs(), i.rt(), i.rd(), i.sa());
        let (s, t) = (self.gpr64(rs), self.gpr64(rt));
        match i.funct() {
            0x00 => self.set_gpr32(rd, (t as u32) << sa),
            0x02 => self.set_gpr32(rd, (t as u32) >> sa),
            0x03 => self.set_gpr32(rd, ((t as i32) >> sa) as u32),
            0x04 => self.set_gpr32(rd, (t as u32) << (s & 0x1f)),
            0x06 => self.set_gpr32(rd, (t as u32) >> (s & 0x1f)),
            0x07 => self.set_gpr32(rd, ((t as i32) >> (s & 0x1f)) as u32),
            0x08 => self.jump(s as u32),
            0x09 => self.op_jalr(i),
            0x0a if t == 0 => self.set_gpr64(rd, s),
            0x0b if t != 0 => self.set_gpr64(rd, s),
            0x0a | 0x0b => {}
            0x0c => return self.op_syscall(),
            0x0d => self.raise(Exception::Breakpoint),
            // SYNC: memory ordering is always strict here.
            0x0f => {}
            0x10 => self.set_gpr64(rd, self.hi() as u64),
            0x11 => self.set_hi(with_low64(self.hi(), s)),
            0x12 => self.set_gpr64(rd, self.lo() as u64),
            0x13 => self.set_lo(with_low64(self.lo(), s)),
            0x14 => self.set_gpr64(rd, t << (s & 0x3f)),
            0x16 => self.set_gpr64(rd, t >> (s & 0x3f)),
            0x17 => self.set_gpr64(rd, ((t as i64) >> (s & 0x3f)) as u64),
            0x18 => self.op_mult(i, 0),
            0x19 => self.op_multu(i, 0),
            0x1a => self.op_div(i, 0),
            0x1b => self.op_divu(i, 0),
            0x20 => self.op_add(i),
            0x21 => self.set_gpr32(rd, (s as u32).wrapping_add(t as u32)),
            0x22 => self.op_sub(i),
            0x23 => self.set_gpr32(rd, (s as u32).wrapping_sub(t as u32)),
            0x24 => self.set_gpr64(rd, s & t),
            0x25 => self.set_gpr64(rd, s | t),
            0x26 => self.set_gpr64(rd, s ^ t),
            0x27 => self.set_gpr64(rd, !(s | t)),
            0x28 => self.set_gpr64(rd, u64::from(self.sa)),
            0x29 => self.sa = (s as u32) & 0xf,
            0x2a => self.set_gpr64(rd, u64::from((s as i64) < (t as i64))),
            0x2b => self.set_gpr64(rd, u64::from(s < t)),
            0x2c => self.op_dadd(i),
            0x2d => self.set_gpr64(rd, s.wrapping_add(t)),
            0x2e => self.op_dsub(i),
            0x2f => self.set_gpr64(rd, s.wrapping_sub(t)),
            0x30 => self.trap_if(s as i64 >= t as i64),
            0x31 => self.trap_if(s >= t),
            0x32 => self.trap_if((s as i64) < t as i64),
            0x33 => self.trap_if(s < t),
            0x34 => self.trap_if(s == t),
            0x36 => self.trap_if(s != t),
            0x38 => self.set_gpr64(rd, t << sa),
            0x3a => self.set_gpr64(rd, t >> sa),
            0x3b => self.set_gpr64(rd, ((t as i64) >> sa) as u64),
            0x3c => self.set_gpr64(rd, t << (sa + 32)),
            0x3e => self.set_gpr64(rd, t >> (sa + 32)),
            0x3f => self.set_gpr64(rd, ((t as i64) >> (sa + 32)) as u64),
            _ => self.raise(Exception::ReservedInstruction),
        }
        Ok(())
    }

    /// `SYSCALL`: the syscall exception, unless the host asked to see this
    /// syscall first ([`Ee::trap_syscall`]).
    fn op_syscall(&mut self) -> Result<(), EeError> {
        if let Some(number) = self.syscall_trap {
            let v1 = self.gpr32(3) as i32;
            if v1 == number || v1 == number.wrapping_neg() {
                return Err(EeError::SyscallTrap { pc: self.current_pc, number });
            }
        }
        self.raise(Exception::Syscall);
        Ok(())
    }

    /// REGIMM (opcode 0x01): branches/traps against zero or an immediate.
    fn regimm(&mut self, i: Instruction) {
        let s = self.gpr64(i.rs());
        let (negative, imm) = ((s as i64) < 0, i.simm64());
        match i.rt() {
            0x00 => self.branch(negative, i),
            0x01 => self.branch(!negative, i),
            0x02 => self.branch_likely(negative, i),
            0x03 => self.branch_likely(!negative, i),
            0x08 => self.trap_if(s as i64 >= imm as i64),
            0x09 => self.trap_if(s >= imm),
            0x0a => self.trap_if((s as i64) < imm as i64),
            0x0b => self.trap_if(s < imm),
            0x0c => self.trap_if(s == imm),
            0x0e => self.trap_if(s != imm),
            0x10 => self.branch_and_link(negative, i, false),
            0x11 => self.branch_and_link(!negative, i, false),
            0x12 => self.branch_and_link(negative, i, true),
            0x13 => self.branch_and_link(!negative, i, true),
            0x18 => self.sa = (s as u32 ^ i.imm()) & 0xf,
            0x19 => self.sa = ((s as u32 ^ i.imm()) & 0x7) << 1,
            _ => self.raise(Exception::ReservedInstruction),
        }
    }

    fn trap_if(&mut self, condition: bool) {
        if condition {
            self.raise(Exception::Trap);
        }
    }
}

/// Replaces the low doubleword of a quadword.
#[inline]
fn with_low64(value: u128, low: u64) -> u128 {
    (value & !u128::from(u64::MAX)) | u128::from(low)
}

/// Replaces the high doubleword of a quadword.
#[inline]
fn with_high64(value: u128, high: u64) -> u128 {
    (value & u128::from(u64::MAX)) | (u128::from(high) << 64)
}

/// Sign-extends a word into a `u64`, as stored in HI/LO halves.
#[inline]
fn sext(value: u32) -> u64 {
    sign_extend32(value)
}
