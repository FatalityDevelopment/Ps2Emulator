//! Integer multiply/divide using the HI/LO registers.
//!
//! The R5900 has two multiply/divide pipelines. Pipeline 0 (`MULT`, `DIV`,
//! ...) uses the low doublewords of HI/LO; pipeline 1 (`MULT1`, `DIV1`, ...)
//! uses the high doublewords. Each half holds a sign-extended 32-bit result.

use super::{sext, with_high64, with_low64};
use crate::{Ee, Instruction};

impl Ee {
    pub(super) fn op_mult(&mut self, i: Instruction, pipe: usize) {
        let product = i64::from(self.gpr32(i.rs()) as i32) * i64::from(self.gpr32(i.rt()) as i32);
        self.write_product(i, pipe, product as u64);
    }

    pub(super) fn op_multu(&mut self, i: Instruction, pipe: usize) {
        let product = u64::from(self.gpr32(i.rs())) * u64::from(self.gpr32(i.rt()));
        self.write_product(i, pipe, product);
    }

    pub(super) fn op_madd(&mut self, i: Instruction, pipe: usize) {
        let product = i64::from(self.gpr32(i.rs()) as i32) * i64::from(self.gpr32(i.rt()) as i32);
        let sum = self.hilo_accumulator(pipe).wrapping_add(product as u64);
        self.write_product(i, pipe, sum);
    }

    pub(super) fn op_maddu(&mut self, i: Instruction, pipe: usize) {
        let product = u64::from(self.gpr32(i.rs())) * u64::from(self.gpr32(i.rt()));
        let sum = self.hilo_accumulator(pipe).wrapping_add(product);
        self.write_product(i, pipe, sum);
    }

    pub(super) fn op_div(&mut self, i: Instruction, pipe: usize) {
        let (quotient, remainder) = signed_divide(self.gpr32(i.rs()), self.gpr32(i.rt()));
        self.set_hilo(pipe, quotient, remainder);
    }

    pub(super) fn op_divu(&mut self, i: Instruction, pipe: usize) {
        let (quotient, remainder) = unsigned_divide(self.gpr32(i.rs()), self.gpr32(i.rt()));
        self.set_hilo(pipe, quotient, remainder);
    }

    /// The 64-bit value `HI:LO` formed from the low words of a pipeline.
    fn hilo_accumulator(&self, pipe: usize) -> u64 {
        let shift = 64 * pipe;
        let lo = (self.lo() >> shift) as u32;
        let hi = (self.hi() >> shift) as u32;
        (u64::from(hi) << 32) | u64::from(lo)
    }

    /// Splits a 64-bit result into HI/LO and copies LO to `rd`.
    fn write_product(&mut self, i: Instruction, pipe: usize, result: u64) {
        let lo = result as u32;
        self.set_hilo(pipe, lo, (result >> 32) as u32);
        self.set_gpr32(i.rd(), lo);
    }

    /// Writes sign-extended words into one pipeline's half of LO and HI.
    pub(super) fn set_hilo(&mut self, pipe: usize, lo: u32, hi: u32) {
        if pipe == 0 {
            self.set_lo(with_low64(self.lo(), sext(lo)));
            self.set_hi(with_low64(self.hi(), sext(hi)));
        } else {
            self.set_lo(with_high64(self.lo(), sext(lo)));
            self.set_hi(with_high64(self.hi(), sext(hi)));
        }
    }
}

/// Signed 32-bit division with the R5900's results for the edge cases:
/// division by zero yields `(rs < 0 ? 1 : -1, rs)` and `MIN / -1` yields
/// `(MIN, 0)`.
pub(super) fn signed_divide(dividend: u32, divisor: u32) -> (u32, u32) {
    let (n, d) = (dividend as i32, divisor as i32);
    match d {
        0 => (if n < 0 { 1 } else { u32::MAX }, dividend),
        _ => (n.wrapping_div(d) as u32, n.wrapping_rem(d) as u32),
    }
}

/// Unsigned 32-bit division; division by zero yields `(u32::MAX, rs)`.
pub(super) fn unsigned_divide(dividend: u32, divisor: u32) -> (u32, u32) {
    match divisor {
        0 => (u32::MAX, dividend),
        _ => (dividend / divisor, dividend % divisor),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signed_division_edge_cases() {
        assert_eq!(signed_divide(7, 0), (u32::MAX, 7));
        assert_eq!(signed_divide(-7i32 as u32, 0), (1, -7i32 as u32));
        assert_eq!(signed_divide(i32::MIN as u32, u32::MAX), (i32::MIN as u32, 0));
        assert_eq!(signed_divide(-7i32 as u32, 2), (-3i32 as u32, -1i32 as u32));
    }

    #[test]
    fn unsigned_division_edge_cases() {
        assert_eq!(unsigned_divide(9, 0), (u32::MAX, 9));
        assert_eq!(unsigned_divide(9, 4), (2, 1));
    }
}
