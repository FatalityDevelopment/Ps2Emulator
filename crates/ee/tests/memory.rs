//! Loads, stores, unaligned accesses and the scratchpad.

mod common;

use common::{asm::*, *};
use ps2_ee::{Bus, Exception, cop0_reg};

fn with_base(program: &[u32]) -> Vec<u32> {
    let mut code = vec![lui(A0, (DATA_BASE >> 16) as i32)];
    code.extend_from_slice(program);
    code
}

#[test]
fn byte_and_halfword_extension() {
    let program = with_base(&[lb(T0, A0, 0), lhu(T1, A0, 0)]);
    let (mut ee, mut bus) = setup(&program);
    bus.set_word(DATA_BASE, 0x0000_ff80);
    ee.run(&mut bus, 3).unwrap();
    assert_eq!(gpr(&ee, T0 as usize) as i64, -128);
    assert_eq!(gpr(&ee, T1 as usize), 0xff80);
}

#[test]
fn store_and_load_round_trip() {
    let program = with_base(&[
        addiu(T0, ZERO, -2),
        sd(T0, A0, 8),
        sb(T0, A0, 0),
        ld(T1, A0, 8),
        lw(T2, A0, 0),
    ]);
    let (ee, mut bus) = run(&program, 6);
    assert_eq!(gpr(&ee, T1 as usize) as i64, -2);
    assert_eq!(gpr(&ee, T2 as usize), 0xfe);
    assert_eq!(bus.read64(0x2_0008), u64::MAX - 1);
}

#[test]
fn misaligned_load_raises_address_error() {
    let program = with_base(&[lw(T0, A0, 2)]);
    let (ee, _) = run(&program, 2);
    assert_eq!((ee.cop0().cause() >> 2) & 0x1f, Exception::AddressLoad.code());
    assert_eq!(ee.cop0().read(cop0_reg::BAD_VADDR), DATA_BASE + 2);
}

#[test]
fn unaligned_word_load_with_lwl_lwr() {
    let program = with_base(&[lwl(T0, A0, 4), lwr(T0, A0, 1)]);
    let (mut ee, mut bus) = setup(&program);
    bus.set_word(DATA_BASE, 0x4433_2211);
    bus.set_word(DATA_BASE + 4, 0x8877_6655);
    ee.run(&mut bus, 3).unwrap();
    assert_eq!(gpr(&ee, T0 as usize), 0x5544_3322);
}

#[test]
fn unaligned_word_store_with_swl_swr() {
    let program =
        with_base(&[lui(T0, 0xaabb), ori(T0, T0, 0xccdd), swl(T0, A0, 4), swr(T0, A0, 1)]);
    let (_, mut bus) = run(&program, 5);
    assert_eq!(bus.word(DATA_BASE), 0xbbcc_dd00);
    assert_eq!(bus.word(DATA_BASE + 4), 0x0000_00aa);
}

#[test]
fn quadword_access_ignores_low_address_bits() {
    let program = with_base(&[lq(T0, A0, 0x13), sq(T0, A0, 0x2f)]);
    let (mut ee, mut bus) = setup(&program);
    let value = 0x0011_2233_4455_6677_8899_aabb_ccdd_eeffu128;
    bus.write128(0x2_0010, value);
    ee.run(&mut bus, 3).unwrap();
    assert_eq!(ee.gpr(T0 as usize), value);
    assert_eq!(bus.read128(0x2_0020), value);
}

#[test]
fn doubleword_ops_preserve_upper_gpr_half() {
    let (mut ee, mut bus) = setup(&[addiu(T0, T0, 1)]);
    ee.set_gpr(T0 as usize, (0xabcd << 64) | 1);
    ee.step(&mut bus).unwrap();
    assert_eq!(ee.gpr(T0 as usize), (0xabcd << 64) | 2);
}

#[test]
fn scratchpad_is_internal_to_the_core() {
    let program = [lui(A0, 0x7000), addiu(T0, ZERO, 0x5a), sw(T0, A0, 0x10), lw(T1, A0, 0x10)];
    let (ee, mut bus) = run(&program, 4);
    assert_eq!(gpr(&ee, T1 as usize), 0x5a);
    assert_eq!(ee.scratchpad()[0x10], 0x5a);
    assert_eq!(bus.read32(0x10), 0, "bus untouched");
}

#[test]
fn debugger_accessors_translate_and_allow_misalignment() {
    let mut ee = ps2_ee::Ee::new();
    let mut bus = TestBus::new();
    ee.debug_write32(&mut bus, 0x8000_0100, 0x1122_3344);
    assert_eq!(ee.debug_read32(&mut bus, 0x0000_0100), 0x1122_3344, "KUSEG and KSEG0 alias");
    assert_eq!(ee.debug_read16(&mut bus, 0xa000_0101), 0x2233, "misaligned, byte by byte");
    ee.debug_write64(&mut bus, 0x0000_0203, 0x0102_0304_0506_0708);
    assert_eq!(ee.debug_read64(&mut bus, 0x0000_0203), 0x0102_0304_0506_0708);
    ee.debug_write8(&mut bus, 0x7000_0010, 0xab);
    assert_eq!(ee.debug_read8(&mut bus, 0x7000_4010), 0xab, "scratchpad, mirrored");
    assert_eq!(ee.cop0().cause() & 0x7c, 0, "no exception raised");
}

#[test]
fn physical_addresses_fold_aliases_except_the_scratchpad() {
    let ee = ps2_ee::Ee::new();
    assert_eq!(ee.physical_address(0x8001_0000), Some(0x0001_0000));
    assert_eq!(ee.physical_address(0xa001_0000), Some(0x0001_0000));
    assert_eq!(ee.physical_address(0x2001_0000), Some(0x0001_0000), "uncached mirror");
    assert_eq!(ee.physical_address(0x7000_0010), None, "inside the core");
}
