//! Save states: a loaded state runs on exactly as the saved machine did,
//! and a state that does not fit leaves the machine as it was.

use ps2_system::{BIOS_SIZE, Bios, DEFAULT_RTC, System};

const fn i(op: u32, rs: u32, rt: u32, imm: u16) -> u32 {
    (op << 26) | (rs << 21) | (rt << 16) | imm as u32
}

const fn r(rs: u32, rt: u32, rd: u32, shift: u32, funct: u32) -> u32 {
    (rs << 21) | (rt << 16) | (rd << 11) | (shift << 6) | funct
}

const LUI: u32 = 0x0f;
const ORI: u32 = 0x0d;
const ANDI: u32 = 0x0c;
const ADDIU: u32 = 0x09;
const LW: u32 = 0x23;
const SW: u32 = 0x2b;
const BEQ: u32 = 0x04;
const SLL: u32 = 0x00;
const ADDU: u32 = 0x21;
const T0: u32 = 8;
const T1: u32 = 9;
const T2: u32 = 10;
const T3: u32 = 11;
const T4: u32 = 12;
const S0: u32 = 16;
const S1: u32 = 17;
const S2: u32 = 18;
/// Where the program runs (KSEG0).
const MAIN: u32 = 0x8010_0000;

/// Counts in a loop, logging EE timer 0 and the count to a ring in RAM
/// and the count to the scratchpad, while the IOP runs the (blank) BIOS
/// and the vblank events go on.
fn program() -> Vec<u32> {
    vec![
        i(LUI, 0, T0, 0xb000),  // EE timers (KSEG1)
        i(ORI, 0, T1, 0x80),    // T0_MODE: count, bus clock
        i(SW, T0, T1, 0x10),    //
        i(LUI, 0, S0, 0x8020),  // ring in RAM
        i(LUI, 0, S2, 0x7000),  // scratchpad
        i(LW, T0, T2, 0),       // loop: T0_COUNT
        i(ADDIU, S1, S1, 1),    //
        i(ANDI, S1, T3, 0x1ff), //
        r(0, T3, T3, 3, SLL),   //
        r(S0, T3, T4, 0, ADDU), //
        i(SW, T4, T2, 0),       //
        i(SW, T4, S1, 4),       //
        i(SW, S2, S1, 0),       //
        i(BEQ, 0, 0, -9i16 as u16),
        0,
    ]
}

fn system_with(bios: Vec<u8>) -> System {
    let mut system = System::with_rtc(Bios::new(bios).unwrap(), DEFAULT_RTC);
    for (k, word) in program().iter().enumerate() {
        let at = (MAIN & 0x1fff_ffff) as usize + 4 * k;
        system.bus.ram.as_mut_slice()[at..at + 4].copy_from_slice(&word.to_le_bytes());
    }
    system.ee.cop0_mut().write(12, 0x7000_0000);
    system.ee.set_pc(MAIN);
    system
}

fn system() -> System {
    system_with(vec![0; BIOS_SIZE])
}

/// The first part (section) where two states differ, or `None`.
fn difference(a: &[u8], b: &[u8]) -> Option<String> {
    let at = a.iter().zip(b).position(|(x, y)| x != y).or((a.len() != b.len()).then_some(0))?;
    // Walk the sections after the 12-byte header: name length, name,
    // 8-byte length, contents.
    let mut pos = 12;
    while pos + 4 <= a.len() {
        let name_len = u32::from_le_bytes(a[pos..pos + 4].try_into().unwrap()) as usize;
        let name = String::from_utf8_lossy(&a[pos + 4..pos + 4 + name_len]).into_owned();
        let len_at = pos + 4 + name_len;
        let len = u64::from_le_bytes(a[len_at..len_at + 8].try_into().unwrap()) as usize;
        let end = len_at + 8 + len;
        if at < end {
            return Some(format!("{name}, byte {} of {len}", at.saturating_sub(len_at + 8)));
        }
        pos = end;
    }
    Some(format!("byte {at}"))
}

fn assert_same(found: &[u8], expected: &[u8], what: &str) {
    if let Some(part) = difference(found, expected) {
        panic!("{what}: the states differ in {part}");
    }
}

/// More than a field, so vblank events fall on both sides of the save.
const RUN: u64 = 6_000_000;

#[test]
fn a_loaded_state_runs_on_as_the_saved_machine() {
    let mut saved = system();
    saved.run(RUN).unwrap();
    let state = saved.save_state();
    saved.run(RUN).unwrap();
    let expected = saved.save_state();

    // Into another machine, somewhere else in its run.
    let mut other = system();
    other.run(1234).unwrap();
    other.load_state(&state).unwrap();
    assert_same(&other.save_state(), &state, "a loaded state saves as it was");
    other.run(RUN).unwrap();
    assert_same(&other.save_state(), &expected, "the loaded machine ran on");

    // Back in time on the same machine, interpreted this time.
    saved.load_state(&state).unwrap();
    saved.set_recompiler(false);
    saved.run(RUN).unwrap();
    assert_same(&saved.save_state(), &expected, "the interpreter ran on");
}

#[test]
fn states_that_do_not_fit_change_nothing() {
    let mut source = system();
    source.run(RUN).unwrap();
    let state = source.save_state();

    let mut target = system();
    target.run(1000).unwrap();
    let before = target.save_state();
    let refused = |target: &mut System, bytes: &[u8]| {
        let error = target.load_state(bytes).unwrap_err().to_string();
        assert_same(&target.save_state(), &before, &format!("refused ({error})"));
        error
    };

    assert!(refused(&mut target, b"not a state").contains("not a PS2 save state"));
    let mut future = state.clone();
    future[8] = 99;
    assert!(refused(&mut target, &future).contains("version 99"));
    // Past the BIOS check: the machine is put back.
    assert!(refused(&mut target, &state[..state.len() - 100]).contains("dev9"));
    let mut longer = state.clone();
    longer.push(0);
    assert!(refused(&mut target, &longer).contains("past the last part"));

    let mut other_bios = vec![0; BIOS_SIZE];
    other_bios[0] = 1;
    let mut elsewhere = system_with(other_bios);
    let before = elsewhere.save_state();
    assert!(elsewhere.load_state(&state).unwrap_err().to_string().contains("another BIOS"));
    assert_same(&elsewhere.save_state(), &before, "refused (another BIOS)");
}
