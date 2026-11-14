//! Loads and stores, including the unaligned (left/right) forms.
//!
//! The EE is little-endian. For the unaligned instructions, `shift` is the
//! byte offset of the effective address within its aligned word/doubleword.
//! Partial stores are performed as an aligned read-modify-write, which is
//! only observable on MMIO registers (where games do not use them).

use crate::{Bus, Ee, Instruction, memory::Access};

/// An access width whose loaded value can be sign- or zero-extended.
pub(super) trait Extend: Access {
    fn sign_extend(self) -> u64;
    fn zero_extend(self) -> u64;
    fn truncate(value: u64) -> Self;
}

macro_rules! impl_extend {
    ($ty:ty, $signed:ty) => {
        impl Extend for $ty {
            #[inline]
            fn sign_extend(self) -> u64 {
                i64::from(self as $signed) as u64
            }

            #[inline]
            fn zero_extend(self) -> u64 {
                u64::from(self)
            }

            #[inline]
            fn truncate(value: u64) -> Self {
                value as $ty
            }
        }
    };
}

impl_extend!(u8, i8);
impl_extend!(u16, i16);
impl_extend!(u32, i32);
impl_extend!(u64, i64);

// The common loads and stores are always inlined: `execute` has a copy in
// each execution loop, and without the hint they stay out of line.
impl Ee {
    /// Effective address `rs + simm`.
    #[inline(always)]
    fn effective_address(&self, i: Instruction) -> u32 {
        self.gpr32(i.rs()).wrapping_add(i.simm() as u32)
    }

    #[inline(always)]
    pub(super) fn load_signed<T: Extend, B: Bus>(&mut self, bus: &mut B, i: Instruction) {
        if let Some(value) = self.load::<T, B>(bus, self.effective_address(i)) {
            self.set_gpr64(i.rt(), value.sign_extend());
        }
    }

    #[inline(always)]
    pub(super) fn load_unsigned<T: Extend, B: Bus>(&mut self, bus: &mut B, i: Instruction) {
        if let Some(value) = self.load::<T, B>(bus, self.effective_address(i)) {
            self.set_gpr64(i.rt(), value.zero_extend());
        }
    }

    #[inline(always)]
    pub(super) fn store_gpr<T: Extend, B: Bus>(&mut self, bus: &mut B, i: Instruction) {
        let value = T::truncate(self.gpr64(i.rt()));
        self.store(bus, self.effective_address(i), value);
    }

    /// `LQ`: the low four address bits are ignored.
    #[inline(always)]
    pub(super) fn op_lq<B: Bus>(&mut self, bus: &mut B, i: Instruction) {
        if let Some(value) = self.load::<u128, B>(bus, self.effective_address(i) & !0xf) {
            self.set_gpr128(i.rt(), value);
        }
    }

    /// `SQ`: the low four address bits are ignored.
    #[inline(always)]
    pub(super) fn op_sq<B: Bus>(&mut self, bus: &mut B, i: Instruction) {
        let value = self.gpr128(i.rt());
        self.store(bus, self.effective_address(i) & !0xf, value);
    }

    pub(super) fn op_lwc1<B: Bus>(&mut self, bus: &mut B, i: Instruction) {
        if !self.require_coprocessor(1) {
            return;
        }
        if let Some(value) = self.load::<u32, B>(bus, self.effective_address(i)) {
            self.fpu_mut().set_reg(i.ft(), value);
        }
    }

    pub(super) fn op_swc1<B: Bus>(&mut self, bus: &mut B, i: Instruction) {
        if self.require_coprocessor(1) {
            let value = self.fpu().reg(i.ft());
            self.store(bus, self.effective_address(i), value);
        }
    }

    pub(super) fn op_lwl<B: Bus>(&mut self, bus: &mut B, i: Instruction) {
        let addr = self.effective_address(i);
        let Some(memory) = self.load::<u32, B>(bus, addr & !3) else { return };
        let shift = (addr & 3) * 8;
        let keep = (u64::from(u32::MAX) >> (shift + 8)) as u32;
        let value = (self.gpr32(i.rt()) & keep) | (memory << (24 - shift));
        self.set_gpr32(i.rt(), value);
    }

    /// `LWR` only sign-extends when it loads the full word (`shift == 0`);
    /// otherwise the upper 32 bits of `rt` are preserved.
    pub(super) fn op_lwr<B: Bus>(&mut self, bus: &mut B, i: Instruction) {
        let addr = self.effective_address(i);
        let Some(memory) = self.load::<u32, B>(bus, addr & !3) else { return };
        let shift = (addr & 3) * 8;
        if shift == 0 {
            self.set_gpr32(i.rt(), memory);
        } else {
            let keep = !(u32::MAX >> shift);
            let low = (self.gpr32(i.rt()) & keep) | (memory >> shift);
            let upper = self.gpr64(i.rt()) & !u64::from(u32::MAX);
            self.set_gpr64(i.rt(), upper | u64::from(low));
        }
    }

    pub(super) fn op_swl<B: Bus>(&mut self, bus: &mut B, i: Instruction) {
        let addr = self.effective_address(i);
        let Some(memory) = self.load::<u32, B>(bus, addr & !3) else { return };
        let shift = (addr & 3) * 8;
        let keep = ((u64::from(u32::MAX) << (shift + 8)) & u64::from(u32::MAX)) as u32;
        let value = (memory & keep) | (self.gpr32(i.rt()) >> (24 - shift));
        self.store(bus, addr & !3, value);
    }

    pub(super) fn op_swr<B: Bus>(&mut self, bus: &mut B, i: Instruction) {
        let addr = self.effective_address(i);
        let Some(memory) = self.load::<u32, B>(bus, addr & !3) else { return };
        let shift = (addr & 3) * 8;
        let keep = !(u32::MAX << shift);
        let value = (memory & keep) | (self.gpr32(i.rt()) << shift);
        self.store(bus, addr & !3, value);
    }

    pub(super) fn op_ldl<B: Bus>(&mut self, bus: &mut B, i: Instruction) {
        let addr = self.effective_address(i);
        let Some(memory) = self.load::<u64, B>(bus, addr & !7) else { return };
        let shift = (addr & 7) * 8;
        let keep = (u128::from(u64::MAX) >> (shift + 8)) as u64;
        self.set_gpr64(i.rt(), (self.gpr64(i.rt()) & keep) | (memory << (56 - shift)));
    }

    pub(super) fn op_ldr<B: Bus>(&mut self, bus: &mut B, i: Instruction) {
        let addr = self.effective_address(i);
        let Some(memory) = self.load::<u64, B>(bus, addr & !7) else { return };
        let shift = (addr & 7) * 8;
        let keep = !(u64::MAX >> shift);
        self.set_gpr64(i.rt(), (self.gpr64(i.rt()) & keep) | (memory >> shift));
    }

    pub(super) fn op_sdl<B: Bus>(&mut self, bus: &mut B, i: Instruction) {
        let addr = self.effective_address(i);
        let Some(memory) = self.load::<u64, B>(bus, addr & !7) else { return };
        let shift = (addr & 7) * 8;
        let keep = ((u128::from(u64::MAX) << (shift + 8)) & u128::from(u64::MAX)) as u64;
        let value = (memory & keep) | (self.gpr64(i.rt()) >> (56 - shift));
        self.store(bus, addr & !7, value);
    }

    pub(super) fn op_sdr<B: Bus>(&mut self, bus: &mut B, i: Instruction) {
        let addr = self.effective_address(i);
        let Some(memory) = self.load::<u64, B>(bus, addr & !7) else { return };
        let shift = (addr & 7) * 8;
        let keep = !(u64::MAX << shift);
        let value = (memory & keep) | (self.gpr64(i.rt()) << shift);
        self.store(bus, addr & !7, value);
    }
}
