//! State hints on small programs. The first cases are Code Designer's own
//! (`TestAnalyzerHints.cs`, `TestPointerChainHints.cs`), so the comment
//! column reads the same with either analyzer.

use ps2_analysis::hints::{Context, HintLevel, Memory, hints};
use ps2_ee::Ee;

const BASE: u32 = 0x0010_0000;
const NOP: u32 = 0;
const SYSCALL: u32 = 0x0000_000c;

const ZERO: u32 = 0;
const V0: u32 = 2;
const V1: u32 = 3;
const A0: u32 = 4;
const A1: u32 = 5;
const T0: u32 = 8;
const S0: u32 = 16;
const GP: u32 = 28;
const SP: u32 = 29;
const RA: u32 = 31;

fn i_type(op: u32, rs: u32, rt: u32, imm: i32) -> u32 {
    (op << 26) | (rs << 21) | (rt << 16) | (imm as u32 & 0xffff)
}
fn r_type(rs: u32, rt: u32, rd: u32, funct: u32) -> u32 {
    (rs << 21) | (rt << 16) | (rd << 11) | funct
}
fn lui(rt: u32, imm: i32) -> u32 {
    i_type(0x0f, 0, rt, imm)
}
fn addiu(rt: u32, rs: u32, imm: i32) -> u32 {
    i_type(0x09, rs, rt, imm)
}
fn ori(rt: u32, rs: u32, imm: i32) -> u32 {
    i_type(0x0d, rs, rt, imm)
}
fn lw(rt: u32, offset: i32, base: u32) -> u32 {
    i_type(0x23, base, rt, offset)
}
fn sw(rt: u32, offset: i32, base: u32) -> u32 {
    i_type(0x2b, base, rt, offset)
}
fn beq(rs: u32, rt: u32, offset: i32) -> u32 {
    i_type(0x04, rs, rt, offset)
}
fn bne(rs: u32, rt: u32, offset: i32) -> u32 {
    i_type(0x05, rs, rt, offset)
}
fn jal(target: u32) -> u32 {
    (0x03 << 26) | ((target >> 2) & 0x03ff_ffff)
}
fn jr(rs: u32) -> u32 {
    r_type(rs, 0, 0, 0x08)
}
fn mult(rs: u32, rt: u32) -> u32 {
    r_type(rs, rt, 0, 0x18)
}
fn mfhi(rd: u32) -> u32 {
    r_type(0, 0, rd, 0x10)
}

/// Main RAM (the first 4 MiB) and nothing else.
struct Ram(Vec<u8>);

impl Ram {
    fn new() -> Self {
        Self(vec![0; 4 << 20])
    }

    fn word(mut self, address: u32, value: u32) -> Self {
        let at = address as usize;
        self.0[at..at + 4].copy_from_slice(&value.to_le_bytes());
        self
    }

    fn string(mut self, address: u32, text: &str) -> Self {
        let at = address as usize;
        self.0[at..at + text.len()].copy_from_slice(text.as_bytes());
        self.0[at + text.len()] = 0;
        self
    }

    /// 0x300010 -> 0x300100 -> 0x300200 -> 0x300300 "PlayerClass";
    /// 0x300020 -> 0x300400 "Weapon".
    fn chains() -> Self {
        Self::new()
            .word(0x0030_0010, 0x0030_0100)
            .word(0x0030_0100, 0x0030_0200)
            .word(0x0030_0200, 0x0030_0300)
            .word(0x0030_0020, 0x0030_0400)
            .string(0x0030_0300, "PlayerClass")
            .string(0x0030_0400, "Weapon")
    }
}

impl Memory for Ram {
    fn read(&mut self, address: u32, buf: &mut [u8]) -> bool {
        let physical = match address {
            0x0000_0000..=0x1fff_ffff => address,
            0x8000_0000..=0xbfff_ffff => address & 0x1fff_ffff,
            _ => return false,
        } as usize;
        match self.0.get(physical..physical + buf.len()) {
            Some(bytes) => {
                buf.copy_from_slice(bytes);
                true
            }
            None => false,
        }
    }
}

/// Lays `words` out from [`BASE`], 4 bytes apart.
fn rows(words: &[u32]) -> Vec<(u32, u32)> {
    words.iter().zip(0..).map(|(&word, k)| (BASE + 4 * k, word)).collect()
}

struct Run<'a> {
    level: HintLevel,
    cpu: Ee,
    pc: Option<u32>,
    pc_function: &'a dyn Fn(u32) -> bool,
    function_start: &'a dyn Fn(u32) -> bool,
    label: &'a dyn Fn(u32) -> Option<String>,
}

impl Default for Run<'_> {
    fn default() -> Self {
        Self {
            level: HintLevel::Full,
            cpu: Ee::new(),
            pc: None,
            pc_function: &|_| false,
            function_start: &|_| false,
            label: &|_| None,
        }
    }
}

impl Run<'_> {
    fn on(&self, rows: &[(u32, u32)], memory: &mut Ram) -> Vec<String> {
        let context = Context {
            level: self.level,
            cpu: &self.cpu,
            pc: self.pc,
            pc_function: self.pc_function,
            function_start: self.function_start,
            label: self.label,
        };
        hints(rows, memory, &context)
    }
}

/// Hints for `words` from [`BASE`] on empty memory.
fn cold(words: &[u32]) -> Vec<String> {
    Run::default().on(&rows(words), &mut Ram::new())
}

fn contains(hint: &str, part: &str) {
    assert!(hint.contains(part), "{hint:?} should contain {part:?}");
}

// --- Code Designer's TestAnalyzerHints ---------------------------------

#[test]
fn lui_addiu_shows_the_combined_address() {
    let h = cold(&[lui(A0, 0x30), addiu(A0, A0, 0x1234)]);
    assert_eq!(h[0], "a0 = 0x00300000");
    assert_eq!(h[1], "a0 = 0x00301234");
}

#[test]
fn lui_addiu_sign_extends_a_negative_immediate() {
    let h = cold(&[lui(A0, 0x30), addiu(A0, A0, 0xfff0)]);
    assert_eq!(h[1], "a0 = 0x002FFFF0");
}

#[test]
fn an_unknown_source_gives_no_value() {
    assert_eq!(cold(&[addiu(A1, A0, 4)]), [""]);
}

#[test]
fn a_stack_frame_is_described_without_a_known_sp() {
    let h = cold(&[addiu(SP, SP, -64), addiu(SP, SP, 64)]);
    assert_eq!(h, ["allocate 64-byte stack frame", "free 64-byte stack frame"]);
}

#[test]
fn a_branch_target_is_the_real_row_address_after_a_gap() {
    let rows = [(BASE, NOP), (BASE + 0x14, beq(ZERO, ZERO, 1)), (BASE + 0x18, NOP)];
    let h = Run::default().on(&rows, &mut Ram::new());
    assert_eq!(h[1], "→ 0x0010001C");
}

#[test]
fn a_load_shows_the_loaded_value() {
    let mut ram = Ram::new().word(0x0030_1000, 0xcafe_babe);
    let h = Run::default().on(&rows(&[lui(A0, 0x30), lw(A0, 0x1000, A0)]), &mut ram);
    contains(&h[1], "a0 ← [0x00301000] = 0xCAFEBABE");
}

#[test]
fn a_syscall_is_named_from_v1() {
    let h = cold(&[lui(V1, 0), ori(V1, V1, 0x3c), SYSCALL]);
    assert_eq!(h[2], "syscall $v1=0x003C (RFU060) — OS exception");
}

#[test]
fn a_call_shows_the_argument_set_in_its_delay_slot() {
    let h = cold(&[jal(0x0020_0000), addiu(A0, ZERO, 5)]);
    assert_eq!(h[0], "→ 0x00200000 (a0 = 0x00000005)");
    assert_eq!(h[1], "a0 = 0x00000005");
}

#[test]
fn the_addresses_level_keeps_places_and_drops_plain_values() {
    let words = [addiu(T0, ZERO, 5), lui(A0, 0x30), addiu(A0, A0, 0x1234), jal(0x0020_0000), NOP];
    let run = Run { level: HintLevel::Addresses, ..Run::default() };
    let h = run.on(&rows(&words), &mut Ram::new());
    assert_eq!(h[0], "", "t0 = 5 is a plain value");
    contains(&h[2], "0x00301234");
    contains(&h[3], "0x00200000");
}

#[test]
fn the_off_level_says_nothing() {
    let run = Run { level: HintLevel::Off, ..Run::default() };
    let h = run.on(&rows(&[lui(A0, 0x30), addiu(A0, A0, 0x1234)]), &mut Ram::new());
    assert!(h.iter().all(String::is_empty));
}

#[test]
fn a_call_forgets_caller_saved_registers() {
    let h = cold(&[
        lui(A0, 0x10),
        lui(S0, 0x20),
        jal(0x0020_0000),
        NOP,
        addiu(A1, A0, 4),
        addiu(T0, S0, 4),
    ]);
    assert_eq!(h[4], "", "a0 is caller-saved, unknown after the call");
    assert_eq!(h[5], "t0 = 0x00200004", "s0 is callee-saved, still known");
}

#[test]
fn state_resets_at_a_function_start() {
    let run = Run { function_start: &|a| a == BASE + 8, ..Run::default() };
    let h = run.on(
        &rows(&[lui(A0, 0x30), lui(GP, 0x40), addiu(A1, A0, 4), addiu(A1, GP, 4)]),
        &mut Ram::new(),
    );
    assert_eq!(h[2], "", "a0 belongs to the code above the function");
    assert_eq!(h[3], "a1 = 0x00400004", "gp carries into every function");
}

// --- Code Designer's TestPointerChainHints -----------------------------

#[test]
fn a_chain_is_shown_on_a_load_and_followed_through_the_loaded_register() {
    let h = Run::default()
        .on(&rows(&[lui(V0, 0x30), lw(A0, 0x10, V0), lw(A1, 0, A0)]), &mut Ram::chains());
    assert_eq!(
        h[1],
        "a0 ← [0x00300010] = 0x00300100 0x00300010 -> 0x00300100 -> 0x00300200 -> 0x00300300 -> \"PlayerClass\""
    );
    contains(&h[2], "[0x00300100]");
    contains(&h[2], "\"PlayerClass\"");
}

/// A paused CPU with `s0` an object pointer and `gp` a global base.
fn paused() -> Ee {
    let mut cpu = Ee::new();
    cpu.set_gpr(S0 as usize, 0x0030_0010);
    cpu.set_gpr(GP as usize, 0x0030_0000);
    cpu
}

#[test]
fn paused_long_lived_registers_resolve_before_the_pc() {
    let run =
        Run { cpu: paused(), pc: Some(BASE + 0x100), pc_function: &|_| true, ..Run::default() };
    let h = run.on(&rows(&[lw(A0, 0, S0), lw(A1, 0x20, GP), NOP]), &mut Ram::chains());
    contains(&h[0], "\"PlayerClass\"");
    contains(&h[1], "\"Weapon\"");
}

#[test]
fn paused_outside_the_pc_function_only_gp_carries() {
    let run = Run { cpu: paused(), pc: Some(BASE + 0x100), ..Run::default() };
    let h = run.on(&rows(&[lw(A0, 0, S0), lw(A1, 0x20, GP)]), &mut Ram::chains());
    assert_eq!(h[0], "a0 ← [s0 + 0x0000]", "s0 belongs to another function");
    contains(&h[1], "\"Weapon\"");
}

// --- The simulation ----------------------------------------------------

#[test]
fn branches_say_which_way_they_go_only_from_a_paused_cpu() {
    let words = [NOP, bne(S0, ZERO, -2), NOP, beq(S0, ZERO, 4), NOP];
    assert_eq!(cold(&words)[1], "→ 0x00100000", "no outcome from a blank state");
    let run = Run { cpu: paused(), pc: Some(BASE), ..Run::default() };
    let h = run.on(&rows(&words), &mut Ram::new());
    assert_eq!(h[1], "→ 0x00100000 [TAKEN] [loop]");
    assert_eq!(h[3], "→ 0x00100020", "past the first branch the outcome is no longer certain");
}

#[test]
fn a_stored_value_reloads() {
    let words = [lui(SP, 0x0020), addiu(T0, ZERO, 7), sw(T0, 0x10, SP), lw(A0, 0x10, SP)];
    let h = cold(&words);
    assert_eq!(h[2], "[0x00200010] ← t0 = 0x00000007");
    assert_eq!(h[3], "a0 ← [0x00200010] = 0x00000007");
}

#[test]
fn a_store_of_an_unknown_value_makes_the_memory_unknown() {
    let mut ram = Ram::new().word(0x0020_0010, 5);
    let h = Run::default().on(
        &rows(&[lui(SP, 0x0020), sw(T0, 0x10, SP), lw(A0, 0x10, SP), addiu(A1, A0, 1)]),
        &mut ram,
    );
    assert_eq!(h[2], "a0 ← [0x00200010]", "not memory's stale 5");
    assert_eq!(h[3], "");
}

#[test]
fn stores_never_reach_memory() {
    let mut ram = Ram::new();
    Run::default().on(&rows(&[lui(A0, 0x0020), addiu(T0, ZERO, 7), sw(T0, 0, A0)]), &mut ram);
    assert_eq!(ram.0[0x0020_0000], 0);
}

#[test]
fn a_load_from_a_device_register_names_it_and_gives_no_value() {
    let h = cold(&[lui(A0, 0xb001), lw(V0, -0x1000, A0), addiu(V1, V0, 1)]);
    assert_eq!(h[1], "v0 ← [0xB000F000] [INTC_STAT]");
    assert_eq!(h[2], "", "a device register's value is not memory's");
}

#[test]
fn hi_and_lo_are_known_only_once_set() {
    assert_eq!(cold(&[mfhi(V0)]), [""], "HI from a blank state is not known");
    let h = cold(&[addiu(A0, ZERO, -2), addiu(A1, ZERO, 3), mult(A0, A1), mfhi(V0)]);
    assert_eq!(h[2], "HI=0xFFFFFFFF, LO=0xFFFFFFFA");
    assert_eq!(h[3], "v0 = HI=0xFFFFFFFF");
}

#[test]
fn a_misaligned_load_produces_nothing() {
    let h = cold(&[lui(A0, 0x30), lw(V0, 2, A0), addiu(V1, V0, 1)]);
    assert!(h[1].starts_with("v0 ← [0x00300002]"), "{}", h[1]);
    assert_eq!(h[2], "");
}

#[test]
fn a_return_and_a_jump_through_a_known_register() {
    let h = cold(&[jr(RA), NOP, lui(T0, 0x10), jr(T0), NOP]);
    assert_eq!(h[0], "return");
    assert_eq!(h[3], "→ 0x00100000");
}

#[test]
fn labels_replace_the_addresses_they_name() {
    let label = |a: u32| (a == 0x0020_0000).then(|| "Player_Update".to_owned());
    let run = Run { label: &label, ..Run::default() };
    let h = run.on(&rows(&[jal(0x0020_0000), addiu(A0, ZERO, 1)]), &mut Ram::new());
    assert_eq!(h[0], "→ Player_Update (a0 = 0x00000001)");
}

#[test]
fn a_string_is_named_where_an_address_is_built() {
    let mut ram = Ram::new().string(0x0030_1234, "Weapon");
    let h = Run::default().on(&rows(&[lui(A0, 0x30), addiu(A0, A0, 0x1234)]), &mut ram);
    assert_eq!(h[1], "a0 = 0x00301234 \"Weapon\"");
}

#[test]
fn a_branch_target_is_never_read_as_a_string() {
    let mut ram = Ram::new().string(0x0010_0008, "code");
    let h = Run::default().on(&rows(&[beq(ZERO, ZERO, 1), NOP]), &mut ram);
    assert_eq!(h[0], "→ 0x00100008");
}

#[test]
fn code_after_a_jump_sees_memory_as_it_is() {
    let mut ram = Ram::new().word(0x0020_0010, 5);
    let words = [
        lui(SP, 0x0020),
        sw(T0, 0x10, SP),
        beq(ZERO, ZERO, 2),
        NOP,
        lui(SP, 0x0020),
        lw(A0, 0x10, SP),
    ];
    let h = Run::default().on(&rows(&words), &mut ram);
    assert_eq!(h[5], "a0 ← [0x00200010] = 0x00000005", "the unknown store was on another path");
}

#[test]
fn a_device_register_does_not_read_back_what_was_stored() {
    let words =
        [lui(V1, 0x1000), ori(V1, V1, 0xf000), addiu(A0, ZERO, 4), sw(A0, 0, V1), lw(V0, 0, V1)];
    let h = cold(&words);
    assert_eq!(h[3], "[0x1000F000] ← a0 = 0x00000004 [INTC_STAT]");
    assert_eq!(h[4], "v0 ← [0x1000F000] [INTC_STAT]");
}
