//! State hints: what each instruction of a stretch of EE code does with
//! the values it sees, for a disassembly's comment column (`a0 =
//! 0x00301234`, `v0 ← [0x00301000] = 0x00000005 "Weapon"`, `→ 0x00102040
//! (a0 = 0x00000001)`, `[TAKEN]`, ...).
//!
//! The rows are run, one at a time, by the EE interpreter itself on a
//! private copy of the CPU. Its loads read real memory and see its own
//! stores, which never leave the copy. A value is shown only when the
//! simulation knows it: set by an instruction it ran from known inputs,
//! or taken from a paused CPU. The wording follows Code Designer's
//! analyzer (`MipsAnalyzer`), so the comment column reads the same with
//! either; `docs/codedesigner-analysis.md` lists where and why it differs.

mod names;
mod sim;
mod tail;
mod text;

use ps2_ee::{Ee, cop0_reg};

use sim::{Effects, Known, Machine};
use text::{Regs, Row};

use crate::usage::Flow;

/// How much the hints say.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum HintLevel {
    /// Everything: values, addresses, call arguments, stack frames.
    #[default]
    Full,
    /// Only hints that name a place: control flow, loads and stores,
    /// syscalls, and values that look like addresses.
    Addresses,
    /// None (rows are still simulated).
    Off,
}

/// Memory hints read: EE virtual addresses, without side effects.
pub trait Memory {
    /// Reads `buf.len()` bytes at `address`; `false` when any of them is
    /// not memory (device registers, nothing mapped).
    fn read(&mut self, address: u32, buf: &mut [u8]) -> bool;
}

/// Where the rows are and what is known about them.
pub struct Context<'a> {
    /// How much to say.
    pub level: HintLevel,
    /// The CPU the simulation copies: its scratchpad always, and its
    /// registers when it is paused (`pc`).
    pub cpu: &'a Ee,
    /// Where the paused CPU stands. Rows from there on get its whole
    /// register file and say which way branches go; rows elsewhere get
    /// the registers a function keeps for its whole body (`gp` anywhere,
    /// `sp`, `fp` and `s0`–`s7` in [`Context::pc_function`]).
    pub pc: Option<u32>,
    /// Whether an address is in the function the PC is in.
    pub pc_function: &'a dyn Fn(u32) -> bool,
    /// Whether a function starts at an address: nothing but `gp` carries
    /// into it from the rows above.
    pub function_start: &'a dyn Fn(u32) -> bool,
    /// The label at an address, which hints show in its place.
    pub label: &'a dyn Fn(u32) -> Option<String>,
}

/// `gp`.
const GP: u32 = 1 << 28;
/// What a function keeps for its whole body: `s0`–`s7`, `gp`, `sp`, `fp`.
const LONG_LIVED: u32 = (0xff << 16) | (1 << 28) | (1 << 29) | (1 << 30);
/// What survives a call: the long-lived registers and `zero`.
const CALLEE_SAVED: u32 = LONG_LIVED | 1;
/// FPU registers that survive a call (`$f20`–`$f31`).
const CALLEE_SAVED_FPR: u32 = !0 << 20;
/// What survives into code reached from elsewhere: `gp` and `zero`.
const ACROSS_JUMP: u32 = GP | 1;
/// `Status` for the private CPU: coprocessors usable, interrupts held
/// off (`ERL`), bootstrap vectors.
const STATUS: u32 = (1 << 28) | (1 << 29) | (1 << 30) | (1 << 22) | (1 << 2);

/// The name of EE kernel syscall `number` (0 to 127), as PCSX2 names it.
pub fn syscall_name(number: u32) -> Option<&'static str> {
    names::syscall(number)
}

/// Hints for `rows` (address, instruction word; consecutive rows 4 bytes
/// apart run as a sequence, delay slots included), one per row, empty
/// where there is nothing to say.
pub fn hints(rows: &[(u32, u32)], memory: &mut dyn Memory, context: &Context<'_>) -> Vec<String> {
    let mut ee = context.cpu.clone();
    ee.cop0_mut().write(cop0_reg::STATUS, STATUS);
    let mut analysis =
        Analysis { machine: Machine::new(ee, Known::NONE, memory), context, state_hints: false };
    if let Some(&(first, _)) = rows.first() {
        analysis.seed_context(first);
    }
    let mut hints = vec![String::new(); rows.len()];
    let mut i = 0;
    while i < rows.len() {
        let (address, word) = rows[i];
        analysis.enter(address);
        let effects = Effects::of(word);
        let slot = (effects.gpr.flow != Flow::None)
            .then(|| rows.get(i + 1).filter(|&&(at, _)| at == address.wrapping_add(4)))
            .flatten()
            .copied();
        if effects.gpr.flow == Flow::Call
            && let Some((slot_address, slot_word)) = slot
        {
            // A call's arguments are often set in its delay slot: run the
            // slot first and describe the call with what it leaves.
            hints[i + 1] = analysis.row(slot_address, slot_word, &Effects::of(slot_word));
            hints[i] = analysis.row(address, word, &effects);
            analysis.returned();
            i += 2;
            continue;
        }
        hints[i] = analysis.row(address, word, &effects);
        if effects.gpr.flow != Flow::None {
            if let Some((slot_address, slot_word)) = slot {
                hints[i + 1] = analysis.row(slot_address, slot_word, &Effects::of(slot_word));
                i += 1;
            }
            match effects.gpr.flow {
                Flow::Jump => analysis.jumped(),
                Flow::Call => analysis.returned(),
                _ => analysis.state_hints = false,
            }
        }
        i += 1;
    }
    hints
}

struct Analysis<'m, 'c> {
    machine: Machine<'m>,
    context: &'c Context<'c>,
    /// The registers are a paused CPU's, so branch outcomes are real.
    state_hints: bool,
}

impl Analysis<'_, '_> {
    /// Takes the paused CPU's long-lived registers that hold at `address`.
    fn seed_context(&mut self, address: u32) {
        if self.context.pc.is_none() {
            return;
        }
        let mask = if (self.context.pc_function)(address) { LONG_LIVED } else { GP };
        for r in (1..32).filter(|r| mask & (1 << r) != 0) {
            self.machine.ee.set_gpr(r, self.context.cpu.gpr(r));
        }
        self.machine.known.gpr |= mask;
    }

    /// Before the row at `address`: the paused CPU's state at its PC, or a
    /// fresh start at a function's entry.
    fn enter(&mut self, address: u32) {
        if self.context.pc == Some(address) {
            let mut ee = self.context.cpu.clone();
            ee.cop0_mut().write(cop0_reg::STATUS, STATUS);
            // The simulation's scratchpad stores stay.
            ee.scratchpad_mut().copy_from_slice(self.machine.ee.scratchpad());
            self.machine.ee = ee;
            self.machine.known = Known::ALL;
            self.state_hints = true;
        } else if (self.context.function_start)(address) {
            let gp = self.machine.known.gpr & GP;
            self.machine.known = Known::NONE;
            self.machine.known.gpr |= gp;
            self.machine.forget_unknown_stores();
            self.seed_context(address);
            self.state_hints = false;
        }
    }

    /// After a call returns: the callee may have changed anything a
    /// function need not keep.
    fn returned(&mut self) {
        let known = &mut self.machine.known;
        known.gpr &= CALLEE_SAVED;
        known.fpr &= CALLEE_SAVED_FPR;
        known.state = 0;
        self.state_hints = false;
    }

    /// After a jump: what follows is reached from somewhere else.
    fn jumped(&mut self) {
        let known = &mut self.machine.known;
        known.gpr &= ACROSS_JUMP;
        known.fpr = 0;
        known.state = 0;
        self.machine.forget_unknown_stores();
        self.state_hints = false;
    }

    /// Runs one row and returns its hint.
    fn row(&mut self, address: u32, word: u32, effects: &Effects) -> String {
        let before = Regs::of(&self.machine.ee);
        let known = self.machine.known;
        let outcome = self.machine.step(word, address, effects);
        let row = Row {
            word,
            pc: address,
            effects,
            before: &before,
            known,
            after: &self.machine.ee,
            outcome,
        };
        let text = row.text();
        // Branch outcomes only from real registers the branch reads.
        let reads_known = effects.gpr.reads & !known.gpr == 0;
        let mut hint = text.text;
        if self.state_hints && reads_known {
            hint += text.state;
        }
        if hint.is_empty() || !keep(self.context.level, word, effects, &hint) {
            return String::new();
        }
        let target = text::code_target(word, address, &before, known);
        tail::annotate(hint, &mut self.machine, self.context.label, target)
    }
}

/// Whether a hint survives `level`: at [`HintLevel::Addresses`], hints
/// that name a place.
fn keep(level: HintLevel, word: u32, effects: &Effects, hint: &str) -> bool {
    match level {
        HintLevel::Full => true,
        HintLevel::Off => false,
        HintLevel::Addresses => {
            let op = word >> 26;
            let memory = matches!(
                op,
                0x1a | 0x1b | 0x1e..=0x27 | 0x28..=0x2e | 0x31 | 0x36 | 0x37 | 0x39 | 0x3e | 0x3f
            );
            let syscall = op == 0 && word & 0x3f == 0x0c;
            text::is_flow(effects)
                || syscall
                || memory
                || hint.match_indices("0x").any(|(at, _)| {
                    hint.get(at + 2..at + 10)
                        .filter(|digits| digits.bytes().all(|b| b.is_ascii_hexdigit()))
                        .and_then(|digits| u32::from_str_radix(digits, 16).ok())
                        .is_some_and(tail::plausible)
                })
        }
    }
}
