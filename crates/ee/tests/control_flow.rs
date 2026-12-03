//! Integer ALU, branches, jumps, exceptions and interrupts.

mod common;

use common::{asm::*, *};
use ps2_ee::{EeError, Exception, cop0_reg};

const VECTOR_COMMON: u32 = 0x8000_0180;
const VECTOR_INTERRUPT: u32 = 0x8000_0200;

fn exc_code(ee: &ps2_ee::Ee) -> u32 {
    (ee.cop0().cause() >> 2) & 0x1f
}

#[test]
fn builds_constants_and_ignores_zero_register() {
    let (ee, _) =
        run(&[lui(T0, 0x1234), ori(T0, T0, 0x5678), addiu(T1, ZERO, -1), addiu(ZERO, ZERO, 5)], 4);
    assert_eq!(gpr(&ee, T0 as usize), 0x1234_5678);
    assert_eq!(gpr(&ee, T1 as usize), u64::MAX);
    assert_eq!(ee.gpr(0), 0);
}

#[test]
fn word_results_are_sign_extended() {
    let (ee, _) = run(&[lui(T0, 0x7fff), ori(T0, T0, 0xffff), addu(T1, T0, T0)], 3);
    assert_eq!(gpr(&ee, T1 as usize), 0xffff_ffff_ffff_fffe);
}

#[test]
fn doubleword_shift_and_add() {
    let (ee, _) = run(&[addiu(T0, ZERO, 1), dsll32(T1, T0, 4), daddu(T2, T1, T0)], 3);
    assert_eq!(gpr(&ee, T2 as usize), (1 << 36) | 1);
}

#[test]
fn taken_branch_executes_delay_slot() {
    let program = [
        beq(ZERO, ZERO, 2),
        addiu(T0, ZERO, 1), // delay slot
        addiu(T1, ZERO, 1), // skipped
        addiu(T2, ZERO, 1), // target
    ];
    let (ee, _) = run(&program, 3);
    assert_eq!(gpr(&ee, T0 as usize), 1);
    assert_eq!(gpr(&ee, T1 as usize), 0);
    assert_eq!(gpr(&ee, T2 as usize), 1);
}

#[test]
fn not_taken_likely_branch_nullifies_delay_slot() {
    let program = [beql(ZERO, T0, 4), addiu(T1, ZERO, 1), addiu(T2, ZERO, 1)];
    let (mut ee, mut bus) = setup(&program);
    ee.set_gpr(T0 as usize, 1);
    ee.run(&mut bus, 2).unwrap();
    assert_eq!(gpr(&ee, T1 as usize), 0);
    assert_eq!(gpr(&ee, T2 as usize), 1);
}

#[test]
fn jal_links_past_delay_slot_and_jr_returns() {
    let function = PROGRAM_BASE + 0x100;
    let (mut ee, mut bus) = setup(&[jal(function), NOP, addiu(T0, ZERO, 7)]);
    bus.set_word(function, jr(RA));
    bus.set_word(function + 4, NOP);
    ee.run(&mut bus, 5).unwrap();
    assert_eq!(gpr(&ee, RA as usize), u64::from(PROGRAM_BASE + 8));
    assert_eq!(gpr(&ee, T0 as usize), 7);
}

#[test]
fn signed_overflow_raises_exception_without_writing() {
    let (mut ee, mut bus) = setup(&[lui(T0, 0x7fff), add(T1, T0, T0)]);
    ee.set_gpr(T1 as usize, 0xdead);
    ee.run(&mut bus, 2).unwrap();
    assert_eq!(gpr(&ee, T1 as usize), 0xdead);
    assert_eq!(exc_code(&ee), Exception::Overflow.code());
    assert_eq!(ee.cop0().read(cop0_reg::EPC), PROGRAM_BASE + 4);
    assert_eq!(ee.pc(), VECTOR_COMMON);
}

#[test]
fn exception_in_delay_slot_reports_branch_address() {
    let (mut ee, mut bus) = setup(&[beq(ZERO, ZERO, 4), SYSCALL]);
    ee.run(&mut bus, 2).unwrap();
    assert_eq!(exc_code(&ee), Exception::Syscall.code());
    assert_eq!(ee.cop0().read(cop0_reg::EPC), PROGRAM_BASE);
    assert_ne!(ee.cop0().cause() & (1 << 31), 0, "Cause.BD");
}

#[test]
fn syscall_handler_returns_with_eret() {
    let (mut ee, mut bus) = setup(&[SYSCALL, addiu(T0, ZERO, 1)]);
    // Handler: skip the syscall by bumping EPC, then return.
    let handler = [
        lui(T1, (PROGRAM_BASE >> 16) as i32),
        ori(T1, T1, 4),
        mtc0(T1, cop0_reg::EPC as u32),
        ERET,
    ];
    for (n, word) in handler.into_iter().enumerate() {
        bus.set_word(VECTOR_COMMON + 4 * n as u32, word);
    }
    ee.run(&mut bus, 6).unwrap();
    assert_eq!(gpr(&ee, T0 as usize), 1);
    assert_eq!(ee.cop0().status() & 0b10, 0, "EXL cleared");
}

#[test]
fn reserved_instruction_raises_exception() {
    let (ee, _) = run(&[0x13 << 26], 1);
    assert_eq!(exc_code(&ee), Exception::ReservedInstruction.code());
}

#[test]
fn unimplemented_instruction_reports_error_and_keeps_pc() {
    // COP2 is unimplemented on a bus without a VU0 (the test bus).
    let qmfc2 = (0x12 << 26) | (0x01 << 21);
    let (mut ee, mut bus) = setup(&[qmfc2]);
    ee.cop0_mut().write(cop0_reg::STATUS, STATUS_KERNEL | (1 << 30)); // CU2
    let error = ee.step(&mut bus).unwrap_err();
    assert!(matches!(error, EeError::Unimplemented { pc: PROGRAM_BASE, .. }));
    assert_eq!(ee.pc(), PROGRAM_BASE);
}

#[test]
fn coprocessor_unusable_when_cu1_clear() {
    let (mut ee, mut bus) = setup(&[mtc1(ZERO, 0)]);
    ee.cop0_mut().write(cop0_reg::STATUS, STATUS_KERNEL & !(1 << 29));
    ee.step(&mut bus).unwrap();
    assert_eq!(exc_code(&ee), Exception::CoprocessorUnusable.code());
    assert_eq!((ee.cop0().cause() >> 28) & 3, 1, "Cause.CE");
}

#[test]
fn external_interrupt_enters_interrupt_vector() {
    let (mut ee, mut bus) = setup(&[NOP, NOP]);
    let ie_eie_im2 = 1 | (1 << 16) | (1 << 10);
    ee.cop0_mut().write(cop0_reg::STATUS, STATUS_KERNEL | ie_eie_im2);
    ee.step(&mut bus).unwrap();
    ee.set_int0(true);
    ee.step(&mut bus).unwrap();
    assert_eq!(exc_code(&ee), Exception::Interrupt.code());
    assert_eq!(ee.cop0().read(cop0_reg::EPC), PROGRAM_BASE + 4);
    assert_eq!(ee.pc(), VECTOR_INTERRUPT + 4, "handler's first instruction executed");
}

#[test]
fn masked_interrupt_is_ignored() {
    let (mut ee, mut bus) = setup(&[NOP, NOP]);
    ee.set_int0(true);
    ee.run(&mut bus, 2).unwrap();
    assert_eq!(ee.pc(), PROGRAM_BASE + 8);
}

#[test]
fn count_compare_raises_timer_interrupt() {
    let (mut ee, mut bus) = setup(&[NOP; 8]);
    let ie_eie_im7 = 1 | (1 << 16) | (1 << 15);
    ee.cop0_mut().write(cop0_reg::STATUS, STATUS_KERNEL | ie_eie_im7);
    ee.cop0_mut().write(cop0_reg::COUNT, 0);
    ee.cop0_mut().write(cop0_reg::COMPARE, 3);
    ee.run(&mut bus, 4).unwrap();
    assert_eq!(exc_code(&ee), Exception::Interrupt.code());
    assert_eq!(ee.cop0().read(cop0_reg::EPC), PROGRAM_BASE + 12);
}

#[test]
fn multiply_and_divide_pipelines() {
    let program = [
        addiu(T0, ZERO, -6),
        addiu(T1, ZERO, 4),
        mult(T2, T0, T1),
        div(T0, T1),
        mflo(A0),
        mfhi(A1),
        mmi(T0, T1, A2, 0, 0x18), // MULT1
    ];
    let (ee, _) = run(&program, 7);
    assert_eq!(gpr(&ee, T2 as usize) as i64, -24);
    assert_eq!(gpr(&ee, A0 as usize) as i64, -1);
    assert_eq!(gpr(&ee, A1 as usize) as i64, -2);
    assert_eq!(gpr(&ee, A2 as usize) as i64, -24);
    assert_eq!((ee.lo() >> 64) as i64, -24, "LO1");
}

#[test]
fn a_trapped_syscall_stops_before_running_and_others_still_trap_to_the_kernel() {
    const SYSCALL: u32 = 0x0000_000c;
    // li v1, 7; syscall (ExecPS2) — stopped for the host.
    let (mut ee, mut bus) = setup(&[addiu(3, 0, 7), SYSCALL]);
    ee.trap_syscall(Some(7));
    ee.step(&mut bus).unwrap();
    let pc = ee.pc();
    assert_eq!(ee.step(&mut bus), Err(EeError::SyscallTrap { pc, number: 7 }));
    assert_eq!(ee.pc(), pc, "the syscall has not run");
    assert_eq!(exc_code(&ee), 0, "no exception was taken");
    // Cleared, the same syscall runs as usual.
    ee.trap_syscall(None);
    ee.step(&mut bus).unwrap();
    assert_eq!((ee.pc(), exc_code(&ee)), (VECTOR_COMMON, 8));

    // Another syscall number is not stopped.
    let (mut ee, mut bus) = setup(&[addiu(3, 0, 0x4a), SYSCALL]);
    ee.trap_syscall(Some(7));
    ee.run(&mut bus, 2).unwrap();
    assert_eq!(ee.pc(), VECTOR_COMMON);
}
