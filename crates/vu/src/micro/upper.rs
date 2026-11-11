//! Upper (FMAC) operations.
//!
//! An operation is decoded once into a [`Handler`]: a function compiled for
//! one arithmetic, one kind of second operand and one destination
//! ([`fmac`]'s const parameters), so executing it is one indirect call into
//! straight-line code with no decisions left per field. This is the first
//! stage of the VU recompiler: the decode-once step a native code generator
//! needs too, with Rust functions as its output.

use super::{UpperResult, Vu, f, field_mask};
use crate::float::{self, FieldFlags};

/// Executes one decoded upper operation, returning its uncommitted result.
pub(super) type Handler = fn(&Vu, u32) -> UpperResult;

// The arithmetic of an FMAC operation (`fmac`'s `A`).
const ADD: u8 = 0;
const SUB: u8 = 1;
const MUL: u8 = 2;
/// `ACC + fs × ft`.
const MADD: u8 = 3;
/// `ACC - fs × ft`.
const MSUB: u8 = 4;
const MAX: u8 = 5;
const MIN: u8 = 6;

// The second operand (`fmac`'s `O`).
const VECTOR: u8 = 0;
/// One field of `ft` (the low two bits of the operation) for all four.
const BROADCAST: u8 = 1;
const Q: u8 = 2;
const I: u8 = 3;

/// The handler for upper operation `op`.
pub(super) fn handler(op: u32) -> Handler {
    let function = op & 0x3f;
    if function < 0x3c {
        return match function {
            0x00..=0x03 => fmac_handler(ADD, BROADCAST, false),
            0x04..=0x07 => fmac_handler(SUB, BROADCAST, false),
            0x08..=0x0b => fmac_handler(MADD, BROADCAST, false),
            0x0c..=0x0f => fmac_handler(MSUB, BROADCAST, false),
            0x10..=0x13 => fmac_handler(MAX, BROADCAST, false),
            0x14..=0x17 => fmac_handler(MIN, BROADCAST, false),
            0x18..=0x1b => fmac_handler(MUL, BROADCAST, false),
            0x1c => fmac_handler(MUL, Q, false),
            0x1d => fmac_handler(MAX, I, false),
            0x1e => fmac_handler(MUL, I, false),
            0x1f => fmac_handler(MIN, I, false),
            0x20 => fmac_handler(ADD, Q, false),
            0x21 => fmac_handler(MADD, Q, false),
            0x22 => fmac_handler(ADD, I, false),
            0x23 => fmac_handler(MADD, I, false),
            0x24 => fmac_handler(SUB, Q, false),
            0x25 => fmac_handler(MSUB, Q, false),
            0x26 => fmac_handler(SUB, I, false),
            0x27 => fmac_handler(MSUB, I, false),
            0x28 => fmac_handler(ADD, VECTOR, false),
            0x29 => fmac_handler(MADD, VECTOR, false),
            0x2a => fmac_handler(MUL, VECTOR, false),
            0x2b => fmac_handler(MAX, VECTOR, false),
            0x2c => fmac_handler(SUB, VECTOR, false),
            0x2d => fmac_handler(MSUB, VECTOR, false),
            0x2e => outer_product::<false>,
            0x2f => fmac_handler(MIN, VECTOR, false),
            _ => nop,
        };
    }
    match ((op >> 4) & 0x7c) | (op & 3) {
        0x00..=0x03 => fmac_handler(ADD, BROADCAST, true),
        0x04..=0x07 => fmac_handler(SUB, BROADCAST, true),
        0x08..=0x0b => fmac_handler(MADD, BROADCAST, true),
        0x0c..=0x0f => fmac_handler(MSUB, BROADCAST, true),
        0x10 => convert::<false, 0>,
        0x11 => convert::<false, 4>,
        0x12 => convert::<false, 12>,
        0x13 => convert::<false, 15>,
        0x14 => convert::<true, 0>,
        0x15 => convert::<true, 4>,
        0x16 => convert::<true, 12>,
        0x17 => convert::<true, 15>,
        0x18..=0x1b => fmac_handler(MUL, BROADCAST, true),
        0x1c => fmac_handler(MUL, Q, true),
        0x1d => abs,
        0x1e => fmac_handler(MUL, I, true),
        0x1f => clip,
        0x20 => fmac_handler(ADD, Q, true),
        0x21 => fmac_handler(MADD, Q, true),
        0x22 => fmac_handler(ADD, I, true),
        0x23 => fmac_handler(MADD, I, true),
        0x24 => fmac_handler(SUB, Q, true),
        0x25 => fmac_handler(MSUB, Q, true),
        0x26 => fmac_handler(SUB, I, true),
        0x27 => fmac_handler(MSUB, I, true),
        0x28 => fmac_handler(ADD, VECTOR, true),
        0x29 => fmac_handler(MADD, VECTOR, true),
        0x2a => fmac_handler(MUL, VECTOR, true),
        0x2c => fmac_handler(SUB, VECTOR, true),
        0x2d => fmac_handler(MSUB, VECTOR, true),
        0x2e => outer_product::<true>,
        // 0x2f is NOP; the rest are undefined and do nothing.
        _ => nop,
    }
}

/// The [`fmac`] instance for `arith` with `operand`, into the accumulator
/// (`to_acc`) or `fd`.
fn fmac_handler(arith: u8, operand: u8, to_acc: bool) -> Handler {
    macro_rules! instance {
        ($arith:ident) => {
            match (operand, to_acc) {
                (VECTOR, false) => fmac::<$arith, VECTOR, false> as Handler,
                (VECTOR, true) => fmac::<$arith, VECTOR, true>,
                (BROADCAST, false) => fmac::<$arith, BROADCAST, false>,
                (BROADCAST, true) => fmac::<$arith, BROADCAST, true>,
                (Q, false) => fmac::<$arith, Q, false>,
                (Q, true) => fmac::<$arith, Q, true>,
                (_, false) => fmac::<$arith, I, false>,
                (_, true) => fmac::<$arith, I, true>,
            }
        };
    }
    match arith {
        ADD => instance!(ADD),
        SUB => instance!(SUB),
        MUL => instance!(MUL),
        MADD => instance!(MADD),
        MSUB => instance!(MSUB),
        MAX => instance!(MAX),
        _ => instance!(MIN),
    }
}

/// `NOP` and undefined codes.
fn nop(_: &Vu, _: u32) -> UpperResult {
    UpperResult::default()
}

/// FMAC arithmetic `A` on `fs` and operand `O`, into `fd` or (`ACC`) the
/// accumulator. All four fields are computed; the field mask selects what
/// is written and which flags count.
fn fmac<const A: u8, const O: u8, const ACC: bool>(vu: &Vu, op: u32) -> UpperResult {
    let mask = field_mask(op);
    let fs = vu.vf[((op >> 11) & 0x1f) as usize];
    let ft = vu.vf[((op >> 16) & 0x1f) as usize];
    let second = match O {
        VECTOR => ft,
        BROADCAST => [ft[(op & 3) as usize]; 4],
        Q => [vu.q; 4],
        _ => [vu.i; 4],
    };
    let mut value = [0; 4];
    let mac = if A == MAX || A == MIN {
        for k in 0..4 {
            let (a, b) = (fs[k], second[k]);
            let a_wins = (float::as_ordered(a) > float::as_ordered(b)) == (A == MAX);
            value[k] = if a_wins { a } else { b };
        }
        None
    } else {
        let mut mac = 0;
        for k in 0..4 {
            let (a, b) = (f(fs[k]), f(second[k]));
            let exact = match A {
                ADD => a + b,
                SUB => a - b,
                MUL => a * b,
                MADD => f(vu.acc[k]) + a * b,
                _ => f(vu.acc[k]) - a * b,
            };
            let (bits, flags) = float::result(exact);
            value[k] = bits;
            mac |= mac_bits(flags, k);
        }
        // Each flag group is laid out like the field mask (x highest).
        Some(mac & (u16::from(mask) * 0x1111))
    };
    if ACC {
        UpperResult { acc: Some((mask, value)), mac, ..UpperResult::default() }
    } else {
        let fd = ((op >> 6) & 0x1f) as usize;
        UpperResult { vf: Some((fd, mask, value)), mac, ..UpperResult::default() }
    }
}

/// `ITOFn` (`TO_FIXED` false) and `FTOIn`: `ft = convert(fs)` with
/// `FRACTION` fraction bits.
fn convert<const TO_FIXED: bool, const FRACTION: u32>(vu: &Vu, op: u32) -> UpperResult {
    let fs = vu.vf[((op >> 11) & 0x1f) as usize];
    let ft = ((op >> 16) & 0x1f) as usize;
    let value = fs.map(|bits| {
        if TO_FIXED { float::to_fixed(bits, FRACTION) } else { float::from_fixed(bits, FRACTION) }
    });
    UpperResult { vf: Some((ft, field_mask(op), value)), ..UpperResult::default() }
}

/// `ABS`: `ft = |fs|`.
fn abs(vu: &Vu, op: u32) -> UpperResult {
    let fs = vu.vf[((op >> 11) & 0x1f) as usize];
    let ft = ((op >> 16) & 0x1f) as usize;
    let value = fs.map(|bits| bits & 0x7fff_ffff);
    UpperResult { vf: Some((ft, field_mask(op), value)), ..UpperResult::default() }
}

/// `OPMULA` (`ACC`: `ACC.xyz = fs.yzx × ft.zxy`) and `OPMSUB`
/// (`fd.xyz = ACC.xyz - fs.yzx × ft.zxy`): the cross product pair.
fn outer_product<const ACC: bool>(vu: &Vu, op: u32) -> UpperResult {
    let fs = vu.vf[((op >> 11) & 0x1f) as usize];
    let ft = vu.vf[((op >> 16) & 0x1f) as usize];
    let (a, b) = ([1, 2, 0], [2, 0, 1]);
    let mut value = [0; 4];
    let mut mac = 0;
    for k in 0..3 {
        let product = f(fs[a[k]]) * f(ft[b[k]]);
        let exact = if ACC { product } else { f(vu.acc[k]) - product };
        let (bits, flags) = float::result(exact);
        value[k] = bits;
        mac |= mac_bits(flags, k);
    }
    let (mask, mac) = (0b1110, Some(mac));
    if ACC {
        UpperResult { acc: Some((mask, value)), mac, ..UpperResult::default() }
    } else {
        let fd = ((op >> 6) & 0x1f) as usize;
        UpperResult { vf: Some((fd, mask, value)), mac, ..UpperResult::default() }
    }
}

/// `CLIP`: judges fs.xyz against ±|ft.w|, shifting six new bits into
/// the clip flags (+x, -x, +y, -y, +z, -z). The new judgement joins
/// the latest ones, including those still in the pipeline.
///
/// Like PCSX2 this compares the bit patterns as sign-magnitude
/// integers, with a denormal `w` counting as the largest denormal.
fn clip(vu: &Vu, op: u32) -> UpperResult {
    let fs = vu.vf[((op >> 11) & 0x1f) as usize];
    let w = vu.vf[((op >> 16) & 0x1f) as usize][3];
    let limit = if w & 0x7f80_0000 != 0 { (w & 0x7fff_ffff) as i32 } else { 0x007f_ffff };
    let mut judgement = 0;
    for (k, &bits) in fs.iter().take(3).enumerate() {
        let above = bits as i32 > limit;
        let below = (bits ^ 0x8000_0000) as i32 > limit;
        judgement |= (u32::from(above) | (u32::from(below) << 1)) << (2 * k);
    }
    let clip = ((vu.pipeline.pending.clip << 6) | judgement) & 0xff_ffff;
    UpperResult { clip: Some(clip), ..UpperResult::default() }
}

impl Vu {
    /// Executes an upper operation, returning its uncommitted result
    /// (macro mode; microprograms call the handler they cached).
    pub(super) fn upper(&self, op: u32) -> UpperResult {
        handler(op)(self, op)
    }
}

/// MAC flag bits for field `k` (x = 0 maps to bit 3 of each group).
#[inline]
fn mac_bits(flags: FieldFlags, k: usize) -> u16 {
    let bit = 3 - k;
    (u16::from(flags.zero) << bit)
        | (u16::from(flags.sign) << (4 + bit))
        | (u16::from(flags.underflow) << (8 + bit))
        | (u16::from(flags.overflow) << (12 + bit))
}
