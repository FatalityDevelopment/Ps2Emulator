//! State hints for disassembled lines (`DisassembleRequest.hints`), on
//! the emulation thread: live memory, the paused CPU, and what the EE
//! index and the symbols know about where functions start.

use std::sync::Arc;

use ps2_analysis::{
    CodeIndex, address,
    hints::{self, Context, HintLevel, Memory},
};
use ps2_debug::{AddressSpace, Debugger, space};
use ps2_system::System;

use crate::{analysis::AnalysisState, proto};

/// How far before the first line the simulation starts inside a known
/// function (from its entry, at most this far back), and without one.
const FUNCTION_LEAD_IN: u32 = 0x4000;
const LEAD_IN: u32 = 0x80;
/// Without an index, rows this close to the PC count as its function.
const NEAR_PC: u32 = 0x1_0000;

/// The protocol's level, or `None` for no hints.
pub(crate) fn level_from_wire(level: i32) -> Option<HintLevel> {
    match proto::HintLevel::try_from(level).unwrap_or_default() {
        proto::HintLevel::HintsNone => None,
        proto::HintLevel::HintsAddresses => Some(HintLevel::Addresses),
        proto::HintLevel::HintsFull => Some(HintLevel::Full),
    }
}

/// The EE's view of memory, without side effects.
struct Live<'a>(&'a mut System);

impl Memory for Live<'_> {
    fn read(&mut self, address: u32, buf: &mut [u8]) -> bool {
        space::read(self.0, AddressSpace::EeVirtual, u64::from(address), buf).is_ok()
    }
}

/// Whether `a` is IOP code seen through the EE's window: no EE hints.
fn iop(a: u32) -> bool {
    (address::IOP_RAM..address::IOP_RAM + address::IOP_RAM_SIZE)
        .contains(&address::normalize(a, false))
}

/// The word at EE `address` in live memory.
fn word(system: &mut System, address: u32) -> Option<u32> {
    let mut bytes = [0; 4];
    space::read(system, AddressSpace::EeVirtual, u64::from(address), &mut bytes).ok()?;
    Some(u32::from_le_bytes(bytes))
}

/// Hints for `lines` (address, word; consecutive), one each.
pub(crate) fn hint(
    system: &mut System,
    debugger: &Debugger,
    lines: &[(u32, u32)],
    level: HintLevel,
    analysis: &AnalysisState,
    index: Option<&Arc<crate::analysis::Built>>,
) -> Vec<String> {
    let Some(&(first, _)) = lines.first() else { return Vec::new() };
    if iop(first) {
        return vec![String::new(); lines.len()];
    }
    let index: Option<&CodeIndex> = index.map(|built| &built.index);
    let function = |a: u32| index.and_then(|index| index.function_at(address::normalize(a, false)));

    // Start where the registers the lines use were set: the function's
    // entry, or a little way back.
    let lead_start = match function(first) {
        Some(f) => {
            let entry = first.wrapping_sub(address::normalize(first, false).wrapping_sub(f.start));
            entry.max(first.saturating_sub(FUNCTION_LEAD_IN))
        }
        None => first.saturating_sub(LEAD_IN),
    };
    let mut rows = Vec::with_capacity(lines.len() + ((first - lead_start) / 4) as usize);
    for at in (lead_start..first).step_by(4) {
        match word(system, at) {
            Some(w) => rows.push((at, w)),
            None => rows.clear(), // unreadable: start after it
        }
    }
    let lead = rows.len();
    rows.extend_from_slice(lines);

    let paused = debugger.paused();
    let cpu = system.ee.clone();
    let pc = paused.then(|| cpu.pc());
    let pc_function = |a: u32| match (pc, pc.and_then(function)) {
        (_, Some(f)) => (f.start..=f.end).contains(&address::normalize(a, false)),
        (Some(pc), None) => a.abs_diff(pc) <= NEAR_PC,
        (None, None) => false,
    };
    let function_start =
        |a: u32| function(a).is_some_and(|f| f.start == address::normalize(a, false));
    let symbols = analysis.symbols();
    let label = |a: u32| symbols.at(a).map(|s| s.name.clone());
    let context = Context {
        level,
        cpu: &cpu,
        pc,
        pc_function: &pc_function,
        function_start: &function_start,
        label: &label,
    };
    let mut hints = hints::hints(&rows, &mut Live(system), &context);
    hints.drain(..lead);
    hints
}
