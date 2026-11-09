//! Multimedia (128-bit SIMD) instructions.

mod common;

use common::{asm::*, *};

/// Runs a single MMI instruction `rd = op(rs, rt)` on preset registers.
fn exec(instruction: u32, rs: u128, rt: u128) -> ps2_ee::Ee {
    let (mut ee, mut bus) = setup(&[instruction]);
    ee.set_gpr(A0 as usize, rs);
    ee.set_gpr(A1 as usize, rt);
    ee.step(&mut bus).unwrap();
    ee
}

fn words(w: [u32; 4]) -> u128 {
    w.iter().rev().fold(0, |acc, &x| (acc << 32) | u128::from(x))
}

#[test]
fn paddw_wraps_each_lane() {
    let ee = exec(mmi(A0, A1, V0, 0x00, 0x08), words([1, u32::MAX, 3, 4]), words([1, 1, 1, 1]));
    assert_eq!(ee.gpr(V0 as usize), words([2, 0, 4, 5]));
}

#[test]
fn psubsb_saturates() {
    let ee = exec(mmi(A0, A1, V0, 0x19, 0x08), 0x80, 0x01);
    assert_eq!(ee.gpr(V0 as usize) & 0xff, 0x80);
}

#[test]
fn padduw_saturates_unsigned() {
    let ee = exec(mmi(A0, A1, V0, 0x10, 0x28), words([u32::MAX, 1, 0, 0]), words([1, 1, 0, 0]));
    assert_eq!(ee.gpr(V0 as usize), words([u32::MAX, 2, 0, 0]));
}

#[test]
fn pextlw_interleaves_low_words() {
    let ee = exec(mmi(A0, A1, V0, 0x12, 0x08), words([10, 11, 12, 13]), words([0, 1, 2, 3]));
    assert_eq!(ee.gpr(V0 as usize), words([0, 10, 1, 11]));
}

#[test]
fn pcpyld_and_pcpyud() {
    let (s, t) = (words([1, 2, 3, 4]), words([5, 6, 7, 8]));
    let ee = exec(mmi(A0, A1, V0, 0x0e, 0x09), s, t);
    assert_eq!(ee.gpr(V0 as usize), words([5, 6, 1, 2]));
    let ee = exec(mmi(A0, A1, V0, 0x0e, 0x29), s, t);
    assert_eq!(ee.gpr(V0 as usize), words([3, 4, 7, 8]));
}

#[test]
fn pceqw_produces_lane_masks() {
    let ee = exec(mmi(A0, A1, V0, 0x02, 0x28), words([1, 2, 3, 4]), words([1, 0, 3, 0]));
    assert_eq!(ee.gpr(V0 as usize), words([u32::MAX, 0, u32::MAX, 0]));
}

#[test]
fn qfsrv_uses_sa_set_by_mtsab() {
    let program = [mtsab(ZERO, 4), mmi(A0, A1, V0, 0x1b, 0x28)];
    let (mut ee, mut bus) = setup(&program);
    ee.set_gpr(A0 as usize, words([0xaaaa_aaaa, 0, 0, 0]));
    ee.set_gpr(A1 as usize, words([1, 2, 3, 4]));
    ee.run(&mut bus, 2).unwrap();
    assert_eq!(ee.sa(), 4);
    assert_eq!(ee.gpr(V0 as usize), words([2, 3, 4, 0xaaaa_aaaa]));
}

#[test]
fn pmulth_distributes_products_to_hi_lo() {
    let halves =
        |h: [i16; 8]| h.iter().rev().fold(0u128, |acc, &x| (acc << 16) | u128::from(x as u16));
    let ee = exec(mmi(A0, A1, V0, 0x1c, 0x09), halves([1, 2, 3, 4, 5, 6, 7, -8]), halves([2; 8]));
    assert_eq!(ee.lo(), words([2, 4, 10, 12]));
    assert_eq!(ee.hi(), words([6, 8, 14, (-16i32) as u32]));
    assert_eq!(ee.gpr(V0 as usize), words([2, 6, 10, 14]));
}

#[test]
fn pmaddw_accumulates_into_hi_lo() {
    let program = [mmi(A0, A1, V0, 0x0c, 0x09), mmi(A0, A1, V0, 0x00, 0x09)];
    let (mut ee, mut bus) = setup(&program);
    ee.set_gpr(A0 as usize, words([0x1000_0000, 0, 3, 0]));
    ee.set_gpr(A1 as usize, words([0x10, 0, 5, 0]));
    ee.run(&mut bus, 2).unwrap();
    assert_eq!(ee.gpr(V0 as usize), words([0, 2, 30, 0]));
    assert_eq!(ee.hi(), words([2, 0, 0, 0]));
}

#[test]
fn pmfhl_lw_gathers_low_words() {
    let program = [mmi(A0, 0, 0, 0x08, 0x29), mmi(A1, 0, 0, 0x09, 0x29), mmi(0, 0, V0, 0, 0x30)];
    let (mut ee, mut bus) = setup(&program);
    ee.set_gpr(A0 as usize, words([0x10, 0x11, 0x12, 0x13])); // -> HI
    ee.set_gpr(A1 as usize, words([0x20, 0x21, 0x22, 0x23])); // -> LO
    ee.run(&mut bus, 3).unwrap();
    assert_eq!(ee.gpr(V0 as usize), words([0x20, 0x10, 0x22, 0x12]));
}

#[test]
fn plzcw_counts_leading_sign_bits() {
    let ee = exec(mmi(A0, 0, V0, 0, 0x04), words([1, u32::MAX, 0, 0]), 0);
    assert_eq!(ee.gpr(V0 as usize), words([30, 31, 0, 0]));
}

#[test]
fn psraw_shifts_arithmetically() {
    let ee = exec(mmi(0, A1, V0, 4, 0x3f), 0, words([0x8000_0000, 0x10, 0, 0]));
    assert_eq!(ee.gpr(V0 as usize), words([0xf800_0000, 1, 0, 0]));
}
