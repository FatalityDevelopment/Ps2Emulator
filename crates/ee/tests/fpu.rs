//! COP1 floating point instructions.

mod common;

use common::{asm::*, *};

const ADD: u32 = 0x00;
const MUL: u32 = 0x02;
const DIV: u32 = 0x03;
const CVT_W: u32 = 0x24;
const C_LT: u32 = 0x34;

/// Runs `program` with `$f1 = a` and `$f2 = b` preloaded.
fn run_fpu(program: &[u32], a: f32, b: f32) -> ps2_ee::Ee {
    let (mut ee, mut bus) = setup(program);
    ee.fpu_mut().set_reg(1, a.to_bits());
    ee.fpu_mut().set_reg(2, b.to_bits());
    ee.run(&mut bus, program.len() as u64).unwrap();
    ee
}

fn f(ee: &ps2_ee::Ee, index: usize) -> f32 {
    f32::from_bits(ee.fpu().reg(index))
}

#[test]
fn arithmetic_rounds_toward_zero() {
    let ee = run_fpu(&[fpu_s(ADD, 3, 1, 2), fpu_s(MUL, 4, 1, 2)], 1.5, 2.25);
    assert_eq!(f(&ee, 3), 3.75);
    assert_eq!(f(&ee, 4), 3.375);

    let ee = run_fpu(&[fpu_s(DIV, 3, 1, 2)], 1.0, 3.0);
    assert_eq!(ee.fpu().reg(3), 0x3eaa_aaaa, "1/3 truncated, not rounded up");
}

#[test]
fn overflow_clamps_and_sets_flags() {
    let ee = run_fpu(&[fpu_s(MUL, 3, 1, 2)], f32::MAX, 2.0);
    assert_eq!(f(&ee, 3), f32::MAX);
    assert_ne!(ee.fpu().control(31) & (1 << 15), 0, "O flag");
}

#[test]
fn divide_by_zero_sets_d_flag() {
    let ee = run_fpu(&[fpu_s(DIV, 3, 1, 2)], -1.0, 0.0);
    assert_eq!(f(&ee, 3), -f32::MAX);
    assert_ne!(ee.fpu().control(31) & (1 << 16), 0, "D flag");
}

#[test]
fn convert_to_word_truncates_and_saturates() {
    let ee = run_fpu(&[fpu_s(CVT_W, 3, 1, 0), fpu_s(CVT_W, 4, 2, 0)], -2.9, 3e9);
    assert_eq!(ee.fpu().reg(3) as i32, -2);
    assert_eq!(ee.fpu().reg(4), i32::MAX as u32);
}

#[test]
fn compare_and_branch_on_condition() {
    let program = [fpu_s(C_LT, 0, 1, 2), bc1t(2), NOP, addiu(T0, ZERO, 1), addiu(T1, ZERO, 1)];
    let ee = run_fpu(&program, 1.0, 2.0);
    assert_eq!(gpr(&ee, T0 as usize), 0, "skipped by branch");
    assert_eq!(gpr(&ee, T1 as usize), 1);
}

#[test]
fn moves_between_gpr_and_fpr() {
    let program = [lui(T0, 0x3f80), mtc1(T0, 5), mfc1(T1, 5), cfc1(T2, 0)];
    let ee = run_fpu(&program, 0.0, 0.0);
    assert_eq!(f(&ee, 5), 1.0);
    assert_eq!(gpr(&ee, T1 as usize), 0x3f80_0000);
    assert_eq!(gpr(&ee, T2 as usize), 0x2e30);
}
