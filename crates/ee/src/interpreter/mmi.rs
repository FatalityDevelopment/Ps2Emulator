//! MMI: the R5900's 128-bit "multimedia" SIMD instructions (opcode 0x1C),
//! plus the pipeline-1 multiply/divide and HI1/LO1 moves that share it.
//!
//! Lane naming follows the R5900 manual: `w[n]`, `h[n]`, `b[n]` with lane 0
//! least significant.

use super::{
    muldiv::{signed_divide, unsigned_divide},
    sext, with_high64,
};
use crate::{
    Ee, Exception, Instruction,
    lanes::{
        bytes, doubles, from_bytes, from_doubles, from_halves, from_words, halves, map_bytes,
        map_halves, map_words, words,
    },
};

use std::array::from_fn;

/// Product lanes accumulated into LO / HI by the halfword multiplies.
const LO_LANES: [usize; 4] = [0, 1, 4, 5];
const HI_LANES: [usize; 4] = [2, 3, 6, 7];

impl Ee {
    /// MMI (opcode 0x1C).
    pub(super) fn mmi(&mut self, i: Instruction) {
        match i.funct() {
            0x00 => self.op_madd(i, 0),
            0x01 => self.op_maddu(i, 0),
            0x04 => self.op_plzcw(i),
            0x08 => self.mmi0(i),
            0x09 => self.mmi2(i),
            0x10 => self.set_gpr64(i.rd(), (self.hi() >> 64) as u64),
            0x11 => self.set_hi(with_high64(self.hi(), self.gpr64(i.rs()))),
            0x12 => self.set_gpr64(i.rd(), (self.lo() >> 64) as u64),
            0x13 => self.set_lo(with_high64(self.lo(), self.gpr64(i.rs()))),
            0x18 => self.op_mult(i, 1),
            0x19 => self.op_multu(i, 1),
            0x1a => self.op_div(i, 1),
            0x1b => self.op_divu(i, 1),
            0x20 => self.op_madd(i, 1),
            0x21 => self.op_maddu(i, 1),
            0x28 => self.mmi1(i),
            0x29 => self.mmi3(i),
            0x30 => self.op_pmfhl(i),
            0x31 if i.sa() == 0 => self.op_pmthl_lw(i),
            0x34 => self.shift_halves(i, |h, n| h << n),
            0x36 => self.shift_halves(i, |h, n| h >> n),
            0x37 => self.shift_halves(i, |h, n| ((h as i16) >> n) as u16),
            0x3c => self.shift_words(i, |w, n| w << n),
            0x3e => self.shift_words(i, |w, n| w >> n),
            0x3f => self.shift_words(i, |w, n| ((w as i32) >> n) as u32),
            _ => self.raise(Exception::ReservedInstruction),
        }
    }

    /// MMI0: signed/wrapping arithmetic, compares and packing.
    fn mmi0(&mut self, i: Instruction) {
        let (s, t) = (self.gpr128(i.rs()), self.gpr128(i.rt()));
        let result = match i.sa() {
            0x00 => map_words(s, t, u32::wrapping_add),
            0x01 => map_words(s, t, u32::wrapping_sub),
            0x02 => map_words(s, t, |a, b| lane_mask((a as i32) > (b as i32))),
            0x03 => map_words(s, t, |a, b| (a as i32).max(b as i32) as u32),
            0x04 => map_halves(s, t, u16::wrapping_add),
            0x05 => map_halves(s, t, u16::wrapping_sub),
            0x06 => map_halves(s, t, |a, b| lane_mask((a as i16) > (b as i16))),
            0x07 => map_halves(s, t, |a, b| (a as i16).max(b as i16) as u16),
            0x08 => map_bytes(s, t, u8::wrapping_add),
            0x09 => map_bytes(s, t, u8::wrapping_sub),
            0x0a => map_bytes(s, t, |a, b| lane_mask((a as i8) > (b as i8))),
            0x10 => map_words(s, t, |a, b| (a as i32).saturating_add(b as i32) as u32),
            0x11 => map_words(s, t, |a, b| (a as i32).saturating_sub(b as i32) as u32),
            0x12 => from_words(interleave(words(s), words(t), false)),
            0x13 => from_words(pack_even(words(s), words(t))),
            0x14 => map_halves(s, t, |a, b| (a as i16).saturating_add(b as i16) as u16),
            0x15 => map_halves(s, t, |a, b| (a as i16).saturating_sub(b as i16) as u16),
            0x16 => from_halves(interleave(halves(s), halves(t), false)),
            0x17 => from_halves(pack_even(halves(s), halves(t))),
            0x18 => map_bytes(s, t, |a, b| (a as i8).saturating_add(b as i8) as u8),
            0x19 => map_bytes(s, t, |a, b| (a as i8).saturating_sub(b as i8) as u8),
            0x1a => from_bytes(interleave(bytes(s), bytes(t), false)),
            0x1b => from_bytes(pack_even(bytes(s), bytes(t))),
            0x1e => from_words(words(t).map(unpack_rgba5551)),
            0x1f => from_words(words(t).map(pack_rgba5551)),
            _ => return self.raise(Exception::ReservedInstruction),
        };
        self.set_gpr128(i.rd(), result);
    }

    /// MMI1: absolute values, equality, unsigned saturation, funnel shift.
    fn mmi1(&mut self, i: Instruction) {
        let (s, t) = (self.gpr128(i.rs()), self.gpr128(i.rt()));
        let result = match i.sa() {
            0x01 => from_words(words(t).map(|w| (w as i32).saturating_abs() as u32)),
            0x02 => map_words(s, t, |a, b| lane_mask(a == b)),
            0x03 => map_words(s, t, |a, b| (a as i32).min(b as i32) as u32),
            0x04 => {
                let (s, t) = (halves(s), halves(t));
                from_halves(from_fn(|n| {
                    if n < 4 { s[n].wrapping_sub(t[n]) } else { s[n].wrapping_add(t[n]) }
                }))
            }
            0x05 => from_halves(halves(t).map(|h| (h as i16).saturating_abs() as u16)),
            0x06 => map_halves(s, t, |a, b| lane_mask(a == b)),
            0x07 => map_halves(s, t, |a, b| (a as i16).min(b as i16) as u16),
            0x0a => map_bytes(s, t, |a, b| lane_mask(a == b)),
            0x10 => map_words(s, t, u32::saturating_add),
            0x11 => map_words(s, t, u32::saturating_sub),
            0x12 => from_words(interleave(words(s), words(t), true)),
            0x14 => map_halves(s, t, u16::saturating_add),
            0x15 => map_halves(s, t, u16::saturating_sub),
            0x16 => from_halves(interleave(halves(s), halves(t), true)),
            0x18 => map_bytes(s, t, u8::saturating_add),
            0x19 => map_bytes(s, t, u8::saturating_sub),
            0x1a => from_bytes(interleave(bytes(s), bytes(t), true)),
            0x1b => funnel_shift(s, t, self.sa * 8),
            _ => return self.raise(Exception::ReservedInstruction),
        };
        self.set_gpr128(i.rd(), result);
    }

    /// MMI2: signed word/halfword multiply-accumulate, logic, permutes.
    fn mmi2(&mut self, i: Instruction) {
        let (s, t) = (self.gpr128(i.rs()), self.gpr128(i.rt()));
        match i.sa() {
            0x00 => self.multiply_words(i, true, u64::wrapping_add),
            0x02 => self.variable_shift(i, |w, n| w << n),
            0x03 => self.variable_shift(i, |w, n| w >> n),
            0x04 => self.multiply_words(i, true, u64::wrapping_sub),
            0x08 => self.set_gpr128(i.rd(), self.hi()),
            0x09 => self.set_gpr128(i.rd(), self.lo()),
            0x0a => {
                let (s, t) = (halves(s), halves(t));
                let result = from_fn(|n| if n % 2 == 0 { t[n / 2] } else { s[4 + n / 2] });
                self.set_gpr128(i.rd(), from_halves(result));
            }
            0x0c => self.multiply_words(i, true, |_, p| p),
            0x0d => self.divide_words(i, signed_divide),
            0x0e => self.set_gpr128(i.rd(), from_doubles([doubles(t)[0], doubles(s)[0]])),
            0x10 => self.multiply_halves(i, i32::wrapping_add),
            0x11 => self.multiply_halves_horizontal(i, false),
            0x12 => self.set_gpr128(i.rd(), s & t),
            0x13 => self.set_gpr128(i.rd(), s ^ t),
            0x14 => self.multiply_halves(i, i32::wrapping_sub),
            0x15 => self.multiply_halves_horizontal(i, true),
            0x1a => self.set_gpr128(i.rd(), permute_halves(t, [2, 1, 0, 3])),
            0x1b => self.set_gpr128(i.rd(), permute_halves(t, [3, 2, 1, 0])),
            0x1c => self.multiply_halves(i, |_, p| p),
            0x1d => self.op_pdivbw(i),
            0x1e => self.set_gpr128(i.rd(), permute_words(t, [2, 1, 0, 3])),
            0x1f => self.set_gpr128(i.rd(), permute_words(t, [1, 2, 0, 3])),
            _ => self.raise(Exception::ReservedInstruction),
        }
    }

    /// MMI3: unsigned word multiply-accumulate, logic, permutes.
    fn mmi3(&mut self, i: Instruction) {
        let (s, t) = (self.gpr128(i.rs()), self.gpr128(i.rt()));
        match i.sa() {
            0x00 => self.multiply_words(i, false, u64::wrapping_add),
            0x03 => self.variable_shift(i, |w, n| ((w as i32) >> n) as u32),
            0x08 => self.set_hi(s),
            0x09 => self.set_lo(s),
            0x0a => {
                let (s, t) = (halves(s), halves(t));
                let result = from_fn(|n| if n % 2 == 0 { t[n] } else { s[n - 1] });
                self.set_gpr128(i.rd(), from_halves(result));
            }
            0x0c => self.multiply_words(i, false, |_, p| p),
            0x0d => self.divide_words(i, unsigned_divide),
            0x0e => self.set_gpr128(i.rd(), from_doubles([doubles(s)[1], doubles(t)[1]])),
            0x12 => self.set_gpr128(i.rd(), s | t),
            0x13 => self.set_gpr128(i.rd(), !(s | t)),
            0x1a => self.set_gpr128(i.rd(), permute_halves(t, [0, 2, 1, 3])),
            0x1b => {
                let t = halves(t);
                self.set_gpr128(i.rd(), from_halves(from_fn(|n| t[n & 4])));
            }
            0x1e => self.set_gpr128(i.rd(), permute_words(t, [0, 2, 1, 3])),
            _ => self.raise(Exception::ReservedInstruction),
        }
    }

    /// `PLZCW`: leading sign bits (excluding the sign itself) of `rs.w[0..2]`.
    fn op_plzcw(&mut self, i: Instruction) {
        let count = |w: u32| {
            let w = if (w as i32) < 0 { !w } else { w };
            w.leading_zeros() - 1
        };
        let s = words(self.gpr128(i.rs()));
        self.set_gpr64(i.rd(), (u64::from(count(s[1])) << 32) | u64::from(count(s[0])));
    }

    /// `PMFHL.fmt`: gathers HI/LO lanes into `rd`.
    fn op_pmfhl(&mut self, i: Instruction) {
        let (lo, hi) = (words(self.lo()), words(self.hi()));
        let result = match i.sa() {
            0x00 => from_words([lo[0], hi[0], lo[2], hi[2]]),
            0x01 => from_words([lo[1], hi[1], lo[3], hi[3]]),
            0x02 => {
                let clamp = |pair: usize| {
                    let value = ((u64::from(hi[pair]) << 32) | u64::from(lo[pair])) as i64;
                    value.clamp(i32::MIN.into(), i32::MAX.into()) as u64
                };
                from_doubles([clamp(0), clamp(2)])
            }
            0x03 => {
                let (lo, hi) = (halves(self.lo()), halves(self.hi()));
                from_halves([lo[0], lo[2], hi[0], hi[2], lo[4], lo[6], hi[4], hi[6]])
            }
            0x04 => {
                let order = [lo[0], lo[1], hi[0], hi[1], lo[2], lo[3], hi[2], hi[3]];
                from_halves(
                    order.map(|w| (w as i32).clamp(i16::MIN.into(), i16::MAX.into()) as u16),
                )
            }
            _ => return self.raise(Exception::ReservedInstruction),
        };
        self.set_gpr128(i.rd(), result);
    }

    /// `PMTHL.LW`: scatters `rs` words into the low words of HI/LO pairs.
    fn op_pmthl_lw(&mut self, i: Instruction) {
        let s = words(self.gpr128(i.rs()));
        let (mut lo, mut hi) = (words(self.lo()), words(self.hi()));
        (lo[0], hi[0], lo[2], hi[2]) = (s[0], s[1], s[2], s[3]);
        self.set_lo(from_words(lo));
        self.set_hi(from_words(hi));
    }

    /// `PSLLH`/`PSRLH`/`PSRAH`: constant halfword shifts by `sa & 0xf`.
    fn shift_halves(&mut self, i: Instruction, shift: impl Fn(u16, u32) -> u16) {
        let amount = i.sa() & 0xf;
        self.set_gpr128(i.rd(), from_halves(halves(self.gpr128(i.rt())).map(|h| shift(h, amount))));
    }

    /// `PSLLW`/`PSRLW`/`PSRAW`: constant word shifts by `sa`.
    fn shift_words(&mut self, i: Instruction, shift: impl Fn(u32, u32) -> u32) {
        let amount = i.sa();
        self.set_gpr128(i.rd(), from_words(words(self.gpr128(i.rt())).map(|w| shift(w, amount))));
    }

    /// `PSLLVW`/`PSRLVW`/`PSRAVW`: shifts `rt.w[0]` and `rt.w[2]` by the
    /// matching `rs` words, sign-extending each result to a doubleword.
    fn variable_shift(&mut self, i: Instruction, shift: impl Fn(u32, u32) -> u32) {
        let (s, t) = (words(self.gpr128(i.rs())), words(self.gpr128(i.rt())));
        let lane = |n: usize| sext(shift(t[n], s[n] & 0x1f));
        self.set_gpr128(i.rd(), from_doubles([lane(0), lane(2)]));
    }

    /// Word multiplies on `w[0]` and `w[2]` (`PMULTW`, `PMADDW`, ...).
    ///
    /// `combine` merges the previous `HI:LO` pair with the 64-bit product.
    fn multiply_words(&mut self, i: Instruction, signed: bool, combine: impl Fn(u64, u64) -> u64) {
        let (s, t) = (words(self.gpr128(i.rs())), words(self.gpr128(i.rt())));
        let (lo, hi) = (words(self.lo()), words(self.hi()));
        let result = [0, 2].map(|n| {
            let product = if signed {
                (i64::from(s[n] as i32) * i64::from(t[n] as i32)) as u64
            } else {
                u64::from(s[n]) * u64::from(t[n])
            };
            combine((u64::from(hi[n]) << 32) | u64::from(lo[n]), product)
        });
        self.set_lo(from_doubles(result.map(|r| sext(r as u32))));
        self.set_hi(from_doubles(result.map(|r| sext((r >> 32) as u32))));
        self.set_gpr128(i.rd(), from_doubles(result));
    }

    /// `PDIVW`/`PDIVUW`: divides `rs.w[n]` by `rt.w[n]` for `n` in {0, 2}.
    fn divide_words(&mut self, i: Instruction, divide: fn(u32, u32) -> (u32, u32)) {
        let (s, t) = (words(self.gpr128(i.rs())), words(self.gpr128(i.rt())));
        let [(q0, r0), (q1, r1)] = [0, 2].map(|n| divide(s[n], t[n]));
        self.set_lo(from_doubles([sext(q0), sext(q1)]));
        self.set_hi(from_doubles([sext(r0), sext(r1)]));
    }

    /// `PDIVBW`: divides each `rs` word by the halfword `rt.h[0]`.
    fn op_pdivbw(&mut self, i: Instruction) {
        let divisor = i32::from(halves(self.gpr128(i.rt()))[0] as i16) as u32;
        let results = words(self.gpr128(i.rs())).map(|w| signed_divide(w, divisor));
        self.set_lo(from_words(results.map(|(q, _)| q)));
        self.set_hi(from_words(results.map(|(_, r)| r)));
    }

    /// Halfword multiplies (`PMULTH`, `PMADDH`, `PMSUBH`).
    ///
    /// Products 0,1,4,5 go to LO and 2,3,6,7 to HI; `rd` receives the even
    /// products' accumulated values.
    fn multiply_halves(&mut self, i: Instruction, combine: impl Fn(i32, i32) -> i32) {
        let products = self.halfword_products(i);
        let (lo, hi) = (words(self.lo()), words(self.hi()));
        let lo = from_fn(|n| combine(lo[n] as i32, products[LO_LANES[n]]) as u32);
        let hi = from_fn(|n| combine(hi[n] as i32, products[HI_LANES[n]]) as u32);
        self.write_halfword_results(i, lo, hi);
    }

    /// `PHMADH`/`PHMSBH`: horizontal add/subtract of adjacent products.
    ///
    /// The odd words of HI/LO receive the odd product (inverted for
    /// `PHMSBH`, matching hardware).
    fn multiply_halves_horizontal(&mut self, i: Instruction, subtract: bool) {
        let p = self.halfword_products(i);
        let pair = |even: usize| -> [u32; 2] {
            let (low, high) = (p[even], p[even + 1]);
            if subtract {
                [high.wrapping_sub(low) as u32, !high as u32]
            } else {
                [high.wrapping_add(low) as u32, high as u32]
            }
        };
        let ([l0, l1], [h0, h1], [l2, l3], [h2, h3]) = (pair(0), pair(2), pair(4), pair(6));
        self.write_halfword_results(i, [l0, l1, l2, l3], [h0, h1, h2, h3]);
    }

    fn halfword_products(&self, i: Instruction) -> [i32; 8] {
        let (s, t) = (halves(self.gpr128(i.rs())), halves(self.gpr128(i.rt())));
        from_fn(|n| i32::from(s[n] as i16) * i32::from(t[n] as i16))
    }

    fn write_halfword_results(&mut self, i: Instruction, lo: [u32; 4], hi: [u32; 4]) {
        self.set_lo(from_words(lo));
        self.set_hi(from_words(hi));
        self.set_gpr128(i.rd(), from_words([lo[0], hi[0], lo[2], hi[2]]));
    }
}

/// All-ones when `condition` holds, zero otherwise.
fn lane_mask<T: Default + std::ops::Not<Output = T>>(condition: bool) -> T {
    if condition { !T::default() } else { T::default() }
}

/// `PEXTL*` / `PEXTU*`: interleaves the lower (or upper) halves of `t`
/// (even lanes) and `s` (odd lanes).
fn interleave<T: Copy, const N: usize>(s: [T; N], t: [T; N], upper: bool) -> [T; N] {
    let base = if upper { N / 2 } else { 0 };
    from_fn(|n| if n % 2 == 0 { t[base + n / 2] } else { s[base + n / 2] })
}

/// `PPAC*`: packs the even lanes of `t` (low half) and `s` (high half).
fn pack_even<T: Copy, const N: usize>(s: [T; N], t: [T; N]) -> [T; N] {
    from_fn(|n| if n < N / 2 { t[2 * n] } else { s[2 * (n - N / 2)] })
}

/// Applies the same 4-lane permutation to both 64-bit halves.
fn permute_halves(value: u128, order: [usize; 4]) -> u128 {
    let h = halves(value);
    from_halves(from_fn(|n| h[(n & 4) + order[n & 3]]))
}

fn permute_words(value: u128, order: [usize; 4]) -> u128 {
    let w = words(value);
    from_words(order.map(|n| w[n]))
}

/// `QFSRV`: the low quadword of `(rs:rt) >> shift`.
fn funnel_shift(s: u128, t: u128, shift: u32) -> u128 {
    if shift == 0 { t } else { (t >> shift) | (s << (128 - shift)) }
}

/// `PEXT5`: expands 1:5:5:5 to 8:8:8:8.
fn unpack_rgba5551(w: u32) -> u32 {
    ((w & 0x001f) << 3) | ((w & 0x03e0) << 6) | ((w & 0x7c00) << 9) | ((w & 0x8000) << 16)
}

/// `PPAC5`: packs 8:8:8:8 down to 1:5:5:5.
fn pack_rgba5551(w: u32) -> u32 {
    ((w >> 3) & 0x001f) | ((w >> 6) & 0x03e0) | ((w >> 9) & 0x7c00) | ((w >> 16) & 0x8000)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interleave_and_pack_are_inverse_layouts() {
        let s = [10u32, 11, 12, 13];
        let t = [0u32, 1, 2, 3];
        assert_eq!(interleave(s, t, false), [0, 10, 1, 11]);
        assert_eq!(interleave(s, t, true), [2, 12, 3, 13]);
        assert_eq!(pack_even(s, t), [0, 2, 10, 12]);
    }

    #[test]
    fn rgba5551_round_trips() {
        let packed = 0x0000_d6b5;
        assert_eq!(pack_rgba5551(unpack_rgba5551(packed)), packed);
    }

    #[test]
    fn funnel_shift_by_bytes() {
        let s = 0xffff_ffff_ffff_ffff_ffff_ffff_ffff_ffffu128;
        assert_eq!(funnel_shift(s, 0, 0), 0);
        assert_eq!(funnel_shift(s, 0, 8), 0xff << 120);
        assert_eq!(funnel_shift(s, 1, 120), s << 8);
    }

    #[test]
    fn halfword_permutes() {
        let value = from_halves([0, 1, 2, 3, 4, 5, 6, 7]);
        assert_eq!(halves(permute_halves(value, [3, 2, 1, 0])), [3, 2, 1, 0, 7, 6, 5, 4]);
        assert_eq!(halves(permute_halves(value, [2, 1, 0, 3])), [2, 1, 0, 3, 6, 5, 4, 7]);
    }
}
