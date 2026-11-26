//! The code index on small images. These are the cases of Code Designer's
//! own index (`TestXrefIndex.cs` in its Bridge), so the two agree.

use ps2_analysis::{CodeIndex, Cpu, Function, Ref, RefKind, Table, TableKind};

const BASE: u32 = 0x0010_0000;
const JR_RA: u32 = 0x03e0_0008;

// Registers.
const ZERO: u32 = 0;
const AT: u32 = 1;
const V0: u32 = 2;
const A0: u32 = 4;
const A1: u32 = 5;
const T0: u32 = 8;
const T1: u32 = 9;
const SP: u32 = 29;

fn i_type(op: u32, rs: u32, rt: u32, imm: i32) -> u32 {
    (op << 26) | (rs << 21) | (rt << 16) | (imm as u32 & 0xffff)
}

fn r_type(rs: u32, rt: u32, rd: u32, shift: u32, funct: u32) -> u32 {
    (rs << 21) | (rt << 16) | (rd << 11) | (shift << 6) | funct
}

fn jal(target: u32) -> u32 {
    (0x03 << 26) | ((target >> 2) & 0x03ff_ffff)
}
fn beq(rs: u32, rt: u32, offset: i32) -> u32 {
    i_type(0x04, rs, rt, offset)
}
fn lui(rt: u32, imm: i32) -> u32 {
    i_type(0x0f, 0, rt, imm)
}
fn addiu(rt: u32, rs: u32, imm: i32) -> u32 {
    i_type(0x09, rs, rt, imm)
}
fn sltiu(rt: u32, rs: u32, imm: i32) -> u32 {
    i_type(0x0b, rs, rt, imm)
}
fn lw(rt: u32, offset: i32, base: u32) -> u32 {
    i_type(0x23, base, rt, offset)
}
fn sw(rt: u32, offset: i32, base: u32) -> u32 {
    i_type(0x2b, base, rt, offset)
}
fn lwc1(ft: u32, offset: i32, base: u32) -> u32 {
    i_type(0x31, base, ft, offset)
}
fn mov(rd: u32, rs: u32) -> u32 {
    r_type(rs, ZERO, rd, 0, 0x25) // or rd, rs, zero
}
fn sll(rd: u32, rt: u32, shift: u32) -> u32 {
    r_type(0, rt, rd, shift, 0x00)
}
fn addu(rd: u32, rs: u32, rt: u32) -> u32 {
    r_type(rs, rt, rd, 0, 0x21)
}
fn jr(rs: u32) -> u32 {
    r_type(rs, 0, 0, 0, 0x08)
}

fn image(words: &[u32]) -> Vec<u8> {
    words.iter().flat_map(|w| w.to_le_bytes()).collect()
}

fn index(words: &[u32]) -> CodeIndex {
    CodeIndex::build(BASE, image(words), Cpu::Ee)
}

fn has(index: &CodeIndex, target: u32, from: u32, kind: RefKind) -> bool {
    index.refs().contains(&Ref { target, from, kind })
}

#[test]
fn jal_is_a_call_to_its_target() {
    let index = index(&[jal(0x0020_0000), 0]);
    assert!(has(&index, 0x0020_0000, BASE, RefKind::Call));
}

#[test]
fn branch_targets_use_the_rows_address() {
    // beq zero, zero, +2 at BASE + 4: BASE + 4 + 4 + 8.
    let index = index(&[0, beq(ZERO, ZERO, 2), 0]);
    assert!(has(&index, BASE + 0x10, BASE + 4, RefKind::Jump));
}

#[test]
fn built_addresses_and_their_accesses_are_indexed() {
    let index = index(&[lui(A0, 0x0030), addiu(A0, A0, -16), lw(V0, 8, A0), sw(V0, 0x1234, A0)]);
    assert!(has(&index, 0x002f_fff0, BASE + 4, RefKind::Address));
    assert!(has(&index, 0x002f_fff8, BASE + 8, RefKind::Load));
    assert!(has(&index, 0x0030_1224, BASE + 12, RefKind::Store));
    assert_eq!(index.refs_to(0x802f_fff8).len(), 1, "any alias of the target finds it");
}

#[test]
fn kseg0_pointers_fold_to_physical() {
    let index = index(&[0x8012_3450]);
    assert!(has(&index, 0x0012_3450, BASE, RefKind::Pointer));
}

#[test]
fn small_integers_are_not_pointers() {
    let index = index(&[0x0000_0400, 0x0000_1000]);
    assert!(index.refs().iter().all(|r| r.kind != RefKind::Pointer));
}

#[test]
fn overwriting_a_register_stops_tracking_it() {
    let index = index(&[lui(A0, 0x0030), mov(A0, A1), lw(V0, 8, A0)]);
    assert!(index.refs().iter().all(|r| r.kind != RefKind::Load));
}

#[test]
fn functions_start_at_call_targets_and_prologues() {
    // BASE:        caller          jal BASE+0x10; nop; jr ra; nop
    // BASE + 0x10: called          addiu sp,-16; jr ra; addiu sp,16; nop (padding)
    // BASE + 0x20: uncalled, opening a frame after jr ra and padding
    let index = index(&[
        jal(BASE + 0x10),
        0,
        JR_RA,
        0,
        addiu(SP, SP, -16),
        JR_RA,
        addiu(SP, SP, 16),
        0,
        addiu(SP, SP, -32),
        JR_RA,
        addiu(SP, SP, 32),
    ]);
    let functions = index.functions();
    assert!(
        functions.contains(&Function { start: BASE + 0x10, end: BASE + 0x18 }),
        "padding trimmed"
    );
    assert!(functions.contains(&Function { start: BASE + 0x20, end: BASE + 0x28 }));
    assert_eq!(
        index.function_at(BASE + 0x14),
        Some(Function { start: BASE + 0x10, end: BASE + 0x18 })
    );
    assert_eq!(index.function_at(BASE + 0x1c), None, "padding is in no function");
}

#[test]
fn switch_tables_are_found_with_their_bound_and_cases() {
    let mut words = [0u32; 0x14];
    words[0] = sltiu(AT, A0, 3);
    words[1] = beq(AT, ZERO, 10);
    words[2] = sll(T0, A0, 2);
    words[3] = lui(T1, 0x0010);
    words[4] = addu(T1, T1, T0);
    words[5] = lw(T1, 0x40, T1);
    words[6] = jr(T1);
    words[0x10] = BASE + 0x20;
    words[0x11] = BASE + 0x24;
    words[0x12] = BASE + 0x28;
    words[0x13] = BASE + 0x2c; // beyond the sltiu bound: not in the table
    let index = index(&words);
    assert!(index.tables().contains(&Table {
        start: BASE + 0x40,
        count: 3,
        kind: TableKind::Jump
    }));
    assert!(has(&index, BASE + 0x24, BASE + 0x44, RefKind::Case));
    assert_eq!(index.table_at(BASE + 0x48).map(|(_, entry)| entry), Some(2));
}

#[test]
fn pointer_tables_need_a_reference_to_their_start() {
    let table = [0x0020_0000, 0x0020_0010, 0x0020_0020, 0x0020_0030];
    let unreferenced = index(&[&[0][..], &table].concat());
    assert!(unreferenced.tables().is_empty(), "no code points at it");

    let code = [lui(A0, 0x0010), addiu(A0, A0, 0x10), JR_RA, 0];
    let referenced = index(&[&code[..], &table].concat());
    assert!(referenced.tables().contains(&Table {
        start: BASE + 0x10,
        count: 4,
        kind: TableKind::Pointer
    }));
}

#[test]
fn float_tables_start_at_an_lwc1_target() {
    let index = index(&[
        lui(A0, 0x0010),
        lwc1(0, 0x10, A0),
        JR_RA,
        0,
        1.5f32.to_bits(),
        (-2.0f32).to_bits(),
        0,
        0x7fc0_0000, // NaN ends it
    ]);
    assert!(index.tables().contains(&Table {
        start: BASE + 0x10,
        count: 3,
        kind: TableKind::Float
    }));
}

#[test]
fn iop_code_maps_targets_into_the_mirror() {
    let base = 0x1c01_0000;
    let index = CodeIndex::build(base, image(&[jal(0x0001_2340), 0]), Cpu::Iop);
    assert!(has(&index, 0x1c01_2340, base, RefKind::Call));
    assert_eq!(index.refs_to(0x0001_2340).len(), 1, "IOP addresses fold in an IOP index");
}

#[test]
fn counts_split_code_and_data_references() {
    let index = index(&[jal(0x0020_0000), 0, 0x0020_0000]);
    assert_eq!(index.count_to(0x0020_0000), (1, 1));
}
