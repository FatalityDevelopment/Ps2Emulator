//! COP1: the EE's single-precision floating point unit.
//!
//! The PS2 FPU is *not* IEEE 754 compliant:
//! - there are no infinities or NaNs: an all-ones exponent is treated as a
//!   regular number (read as ±`f32::MAX` here);
//! - denormals are flushed to signed zero, on input and on output;
//! - results always round toward zero;
//! - overflow clamps to ±`f32::MAX` and sets the O/SO flags, underflow
//!   flushes to zero and sets U/SU.
//!
//! Arithmetic is done in `f64` and then rounded toward zero into `f32`.
//! Products of two `f32`s are exact in `f64`, so `MUL` is bit-accurate; sums
//! and quotients may very rarely differ by one ULP due to double rounding.

/// FCR31 (control/status) bits.
pub(crate) mod flag {
    pub(crate) const SU: u32 = 1 << 3;
    pub(crate) const SO: u32 = 1 << 4;
    pub(crate) const SD: u32 = 1 << 5;
    pub(crate) const SI: u32 = 1 << 6;
    pub(crate) const U: u32 = 1 << 14;
    pub(crate) const O: u32 = 1 << 15;
    pub(crate) const D: u32 = 1 << 16;
    pub(crate) const I: u32 = 1 << 17;
    pub(crate) const C: u32 = 1 << 23;
}

pub(crate) const FCR0_REVISION: u32 = 0x2e30;
const FCR31_RESET: u32 = 0x0100_0001;
pub(crate) const FCR31_WRITABLE: u32 =
    flag::C | flag::I | flag::D | flag::O | flag::U | flag::SI | flag::SD | flag::SO | flag::SU;

pub(crate) const SIGN: u32 = 0x8000_0000;
const EXPONENT: u32 = 0x7f80_0000;
const MAX_MAGNITUDE: u32 = 0x7f7f_ffff;
/// Smallest magnitude that overflows the PS2 float range (2^128).
const OVERFLOW_THRESHOLD: f64 = 340_282_366_920_938_463_463_374_607_431_768_211_456.0;

/// Slots of `Ee::state` the FPU occupies: the 32 FPRs, then `ACC`, then
/// FCR31, each in the low word of its slot (so compiled code reaches them
/// like the GPRs).
pub(crate) const FPU_SLOTS: usize = 34;
/// Slot of `ACC`, from the first FPU slot.
pub(crate) const ACC: usize = 32;
/// Slot of FCR31, from the first FPU slot.
pub(crate) const FCR31: usize = 33;
/// FCR31 at reset.
pub(crate) const FCR31_RESET_VALUE: u32 = FCR31_RESET;

/// COP1 register file (see [`crate::Ee::fpu`]).
#[derive(Clone, Copy)]
pub struct Fpu<'a> {
    slots: &'a [u64; FPU_SLOTS],
}

/// Mutable COP1 register file (see [`crate::Ee::fpu_mut`]).
pub struct FpuMut<'a> {
    slots: &'a mut [u64; FPU_SLOTS],
}

impl<'a> Fpu<'a> {
    pub(crate) fn new(slots: &'a [u64; FPU_SLOTS]) -> Self {
        Self { slots }
    }

    /// Raw bits of FPR `index`.
    pub fn reg(&self, index: usize) -> u32 {
        self.slots[index] as u32
    }

    /// Raw bits of the accumulator `ACC`.
    pub fn acc(&self) -> u32 {
        self.slots[ACC] as u32
    }

    /// Control register as read by `CFC1`.
    pub fn control(&self, index: usize) -> u32 {
        match index {
            0 => FCR0_REVISION,
            31 => self.slots[FCR31] as u32,
            _ => 0,
        }
    }

    /// Value of the condition flag tested by `BC1T`/`BC1F`.
    pub fn condition(&self) -> bool {
        self.control(31) & flag::C != 0
    }

    /// FPR `index` as an operand value (see [`operand`]).
    pub(crate) fn value(&self, index: usize) -> f64 {
        operand(self.reg(index))
    }

    pub(crate) fn acc_value(&self) -> f64 {
        operand(self.acc())
    }
}

impl std::fmt::Debug for Fpu<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Fpu")
            .field("regs", &std::array::from_fn::<u32, 32, _>(|n| self.reg(n)))
            .field("acc", &self.acc())
            .field("fcr31", &self.control(31))
            .finish()
    }
}

impl<'a> FpuMut<'a> {
    pub(crate) fn new(slots: &'a mut [u64; FPU_SLOTS]) -> Self {
        Self { slots }
    }

    fn view(&self) -> Fpu<'_> {
        Fpu { slots: self.slots }
    }

    /// Raw bits of FPR `index`.
    pub fn reg(&self, index: usize) -> u32 {
        self.view().reg(index)
    }

    /// Sets the raw bits of FPR `index`.
    pub fn set_reg(&mut self, index: usize, bits: u32) {
        self.slots[index] = u64::from(bits);
    }

    /// Raw bits of the accumulator `ACC`.
    pub fn acc(&self) -> u32 {
        self.view().acc()
    }

    pub(crate) fn set_acc(&mut self, bits: u32) {
        self.slots[ACC] = u64::from(bits);
    }

    /// Control register as read by `CFC1`.
    pub fn control(&self, index: usize) -> u32 {
        self.view().control(index)
    }

    /// Control register write as done by `CTC1`.
    pub fn set_control(&mut self, index: usize, value: u32) {
        if index == 31 {
            let fcr31 = self.control(31);
            self.slots[FCR31] = u64::from((fcr31 & !FCR31_WRITABLE) | (value & FCR31_WRITABLE));
        }
    }

    pub(crate) fn set_condition(&mut self, value: bool) {
        self.set_flags(flag::C, value);
    }

    pub(crate) fn set_flags(&mut self, flags: u32, value: bool) {
        let fcr31 = self.control(31);
        let fcr31 = if value { fcr31 | flags } else { fcr31 & !flags };
        self.slots[FCR31] = u64::from(fcr31);
    }

    /// Rounds `exact` into PS2 format, updating the O/U and sticky flags.
    pub(crate) fn round(&mut self, exact: f64) -> u32 {
        let mut fcr31 = self.control(31) & !(flag::O | flag::U);
        let (bits, status) = round_toward_zero(exact);
        match status {
            Rounding::Overflow => fcr31 |= flag::O | flag::SO,
            Rounding::Underflow => fcr31 |= flag::U | flag::SU,
            Rounding::Exact => {}
        }
        self.slots[FCR31] = u64::from(fcr31);
        bits
    }
}

/// Interprets raw bits as a PS2 float operand.
pub(crate) fn operand(bits: u32) -> f64 {
    let bits = match bits & EXPONENT {
        0 => bits & SIGN,
        EXPONENT => (bits & SIGN) | MAX_MAGNITUDE,
        _ => bits,
    };
    f64::from(f32::from_bits(bits))
}

/// Whether the raw bits have a zero exponent (zero or denormal).
pub(crate) fn is_zero(bits: u32) -> bool {
    bits & EXPONENT == 0
}

/// Signed maximum magnitude, used for clamped results.
pub(crate) fn signed_max(sign: u32) -> u32 {
    (sign & SIGN) | MAX_MAGNITUDE
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Rounding {
    Exact,
    Overflow,
    Underflow,
}

/// Rounds an `f64` toward zero into PS2 float bits, clamping out-of-range values.
pub(crate) fn round_toward_zero(exact: f64) -> (u32, Rounding) {
    let sign = if exact.is_sign_negative() { SIGN } else { 0 };
    let magnitude = exact.abs();
    if magnitude >= OVERFLOW_THRESHOLD {
        return (signed_max(sign), Rounding::Overflow);
    }
    if magnitude != 0.0 && magnitude < f64::from(f32::MIN_POSITIVE) {
        return (sign, Rounding::Underflow);
    }

    #[allow(clippy::cast_possible_truncation)]
    let nearest = magnitude as f32;
    let truncated = if f64::from(nearest) > magnitude {
        f32::from_bits(nearest.to_bits() - 1)
    } else {
        nearest
    };
    (sign | truncated.to_bits(), Rounding::Exact)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn operands_have_no_denormals_or_infinities() {
        assert_eq!(operand(0x0000_0001), 0.0);
        assert!(operand(0x8000_0001).is_sign_negative());
        assert_eq!(operand(0x7f80_0000), f64::from(f32::MAX));
        assert_eq!(operand(0xffff_ffff), -f64::from(f32::MAX));
    }

    #[test]
    fn rounds_toward_zero() {
        let one_third = 1.0 / 3.0;
        let (bits, status) = round_toward_zero(one_third);
        assert_eq!(status, Rounding::Exact);
        assert!(f64::from(f32::from_bits(bits)) <= one_third);
        assert_eq!(bits, 0x3eaa_aaaa);
        assert_eq!(round_toward_zero(-one_third).0, 0xbeaa_aaaa);
    }

    #[test]
    fn clamps_overflow_and_flushes_underflow() {
        assert_eq!(round_toward_zero(1e39), (0x7f7f_ffff, Rounding::Overflow));
        assert_eq!(round_toward_zero(-1e39), (0xff7f_ffff, Rounding::Overflow));
        assert_eq!(round_toward_zero(-1e-39), (0x8000_0000, Rounding::Underflow));
    }

    #[test]
    fn control_register_writes_are_masked() {
        let mut slots = [0; FPU_SLOTS];
        slots[FCR31] = u64::from(FCR31_RESET);
        let mut fpu = FpuMut::new(&mut slots);
        fpu.set_control(31, 0xffff_ffff);
        assert_eq!(fpu.control(31), FCR31_RESET | FCR31_WRITABLE);
        assert_eq!(fpu.control(0), FCR0_REVISION);
    }
}
