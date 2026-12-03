//! IOP breakpoints and memory watches, for the debugger.
//!
//! While [`System::iop_debug`] holds an [`IopDebug`], the IOP runs in a
//! checked loop instead of its usual one: before each instruction it looks
//! for a breakpoint at that address, and a load or store (its address from
//! the base register and offset, worked out before it runs) is matched
//! against the watched ranges. A breakpoint stops the IOP before the
//! instruction; a watch stops it after the access, as EE watchpoints do. A
//! stopped IOP stays stopped (the EE runs on) until the debugger resumes
//! it. Without an `IopDebug` the usual loop runs, at no cost.
//!
//! Addresses are IOP physical addresses, with RAM's mirrors folded onto its
//! first 2 MiB.

use std::{collections::BTreeSet, ops::Range};

use crate::{System, iop_bus::IopBus};

/// IOP RAM: 2 MiB, mirrored through the first 8 MiB.
const IOP_RAM_SIZE: u32 = 2 << 20;
const IOP_RAM_MIRRORS: u32 = 8 << 20;

/// An IOP address as the breakpoints and watches key it.
pub fn iop_physical(address: u32) -> u32 {
    let physical = address & 0x1fff_ffff;
    if physical < IOP_RAM_MIRRORS { physical % IOP_RAM_SIZE } else { physical }
}

/// A watched range of IOP memory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IopWatch {
    /// Physical addresses ([`iop_physical`]).
    pub range: Range<u32>,
    /// Stop on loads.
    pub reads: bool,
    /// Stop on stores.
    pub writes: bool,
}

/// Why the IOP stopped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IopStop {
    /// Before the instruction at `pc` (a breakpoint's).
    Breakpoint {
        /// The instruction's address.
        pc: u32,
    },
    /// After the instruction at `pc` accessed a watched range.
    Watch {
        /// The instruction's address.
        pc: u32,
        /// The physical address accessed.
        address: u32,
        /// Bytes accessed.
        size: u8,
        /// A store.
        write: bool,
        /// The value loaded or stored.
        value: u32,
    },
}

/// The IOP's breakpoints and watches, and whether it stopped at one.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct IopDebug {
    /// Instruction addresses ([`iop_physical`]) to stop before.
    pub breakpoints: BTreeSet<u32>,
    /// Ranges whose loads or stores stop the IOP after them.
    pub watches: Vec<IopWatch>,
    stop: Option<IopStop>,
    /// The first instruction after resuming does not stop at a breakpoint.
    skip: Option<u32>,
}

/// A load or store's width and direction from its opcode.
fn access_of(word: u32) -> Option<(u8, bool)> {
    Some(match word >> 26 {
        0x20 | 0x24 => (1, false),        // lb, lbu
        0x21 | 0x25 => (2, false),        // lh, lhu
        0x22 | 0x23 | 0x26 => (4, false), // lwl, lw, lwr
        0x28 => (1, true),                // sb
        0x29 => (2, true),                // sh
        0x2a | 0x2b | 0x2e => (4, true),  // swl, sw, swr
        0x32 => (4, false),               // lwc2
        0x3a => (4, true),                // swc2
        _ => return None,
    })
}

impl IopDebug {
    fn watched(&self, address: u32, size: u8, write: bool) -> bool {
        let end = address.saturating_add(u32::from(size));
        self.watches.iter().any(|w| {
            address < w.range.end && w.range.start < end && if write { w.writes } else { w.reads }
        })
    }
}

impl System {
    /// Where the IOP stopped, taking it (it stays stopped until
    /// [`System::resume_iop`]).
    pub fn iop_stop(&self) -> Option<IopStop> {
        self.iop_debug.as_ref().and_then(|d| d.stop)
    }

    /// Lets a stopped IOP go on; a breakpoint on its current instruction
    /// does not stop it again at once.
    pub fn resume_iop(&mut self) {
        let pc = iop_physical(self.iop.pc());
        if let Some(debug) = self.iop_debug.as_deref_mut()
            && debug.stop.take().is_some()
        {
            debug.skip = Some(pc);
        }
    }

    /// Sets the IOP's breakpoints and watches (none: the usual loop runs).
    /// A stop not yet resumed is kept.
    pub fn set_iop_debug(&mut self, breakpoints: BTreeSet<u32>, watches: Vec<IopWatch>) {
        let (stop, skip) = self.iop_debug.as_ref().map_or((None, None), |d| (d.stop, d.skip));
        self.iop_debug = (!breakpoints.is_empty() || !watches.is_empty() || stop.is_some())
            .then(|| Box::new(IopDebug { breakpoints, watches, stop, skip }));
    }

    /// The IOP up to `target` (IOP cycles), checking breakpoints and
    /// watches before each instruction.
    #[cold]
    #[inline(never)]
    pub(crate) fn run_iop_debug(&mut self, target: u64) {
        while self.iop.cycles() < target {
            let debug = self.iop_debug.as_deref_mut().expect("checked loop runs with IopDebug");
            if debug.stop.is_some() {
                return;
            }
            if self.bus.iop_lines_dirty {
                self.iop.set_interrupt(self.bus.iop_intc.pending());
                self.bus.iop_lines_dirty = false;
            }
            let pc = self.iop.pc();
            let key = iop_physical(pc);
            let skip = debug.skip.take();
            if skip != Some(key) && debug.breakpoints.contains(&key) {
                debug.stop = Some(IopStop::Breakpoint { pc });
                return;
            }
            // A load or store: where it goes, before it runs.
            let access = if debug.watches.is_empty() || key >= IOP_RAM_SIZE {
                None
            } else {
                let word = u32::from_le_bytes(self.bus.iop_ram.read::<4>(key));
                access_of(word).map(|(size, write)| {
                    let base = self.iop.gpr(((word >> 21) & 31) as usize);
                    let address = iop_physical(base.wrapping_add(word as u16 as i16 as u32));
                    let stored = self.iop.gpr(((word >> 16) & 31) as usize);
                    (address, size, write, stored)
                })
            };
            let now = self.iop.cycles() * crate::system::EE_CYCLES_PER_IOP_CYCLE;
            let mut bus = IopBus { bus: &mut self.bus, now, pc };
            self.iop.step(&mut bus);
            if let Some((address, size, write, stored)) = access {
                let debug = self.iop_debug.as_deref_mut().expect("still set");
                if debug.watched(address, size, write) {
                    let value = if write {
                        stored
                    } else if address < IOP_RAM_SIZE {
                        let at = address & !3;
                        u32::from_le_bytes(self.bus.iop_ram.read::<4>(at)) >> (8 * (address & 3))
                    } else {
                        0
                    };
                    let mask = if size >= 4 { u32::MAX } else { (1 << (8 * size)) - 1 };
                    debug.stop =
                        Some(IopStop::Watch { pc, address, size, write, value: value & mask });
                    return;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ram_mirrors_fold_onto_the_first_two_mib() {
        assert_eq!(iop_physical(0x8001_2340), 0x1_2340);
        assert_eq!(iop_physical(0xa021_2340), 0x1_2340);
        assert_eq!(iop_physical(0x1f80_1070), 0x1f80_1070, "registers keep their address");
    }

    #[test]
    fn loads_and_stores_are_recognised() {
        assert_eq!(access_of(0x8c82_0004), Some((4, false)), "lw v0, 4(a0)");
        assert_eq!(access_of(0xa082_0000), Some((1, true)), "sb v0, 0(a0)");
        assert_eq!(access_of(0x2402_0001), None, "addiu");
    }
}
