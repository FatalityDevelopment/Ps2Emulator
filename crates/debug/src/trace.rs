//! Traces: what the EE does while it runs, recorded inside the run loop,
//! and the IOP's device register accesses.
//!
//! A [`Trace`] keeps, as asked: which instructions ran (coverage), calls
//! with their arguments, returns, taken branches and jumps, every
//! instruction, loads and stores to chosen ranges ("who writes this"), and
//! the IOP's loads and stores to device registers in chosen ranges ("every
//! instruction touching the CDVD S-command registers"). Records are
//! bounded; coverage is not (a bit per RAM word). While a trace records
//! anything of the EE's the debugger runs the interpreter one instruction
//! at a time, as it does for breakpoints, so traces cost nothing otherwise;
//! IOP accesses are recorded by the bus at full speed (see
//! [`ps2_system::iop_access`]).

use std::collections::BTreeSet;
use std::ops::Range;

use ps2_analysis::usage::{Flow, usage};
use ps2_system::{AccessObserver, bus::RAM_SIZE, iop_access::IopAccess};

/// Identifies a trace.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TraceId(pub u32);

/// Records a trace keeps by default, and at most.
pub const DEFAULT_RECORDS: usize = 1 << 16;
/// Records a trace keeps at most.
pub const MAX_RECORDS: usize = 1 << 22;

/// Loads or stores a trace logs: physical bus addresses.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccessRange {
    /// Physical addresses.
    pub range: Range<u32>,
    /// Log loads.
    pub reads: bool,
    /// Log stores.
    pub writes: bool,
}

/// What a trace records.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TraceSpec {
    /// Which instructions run.
    pub coverage: bool,
    /// Calls (`jal`, `jalr`, `bal`) and returns (`jr ra`).
    pub calls: bool,
    /// Taken branches and jumps (not calls or returns).
    pub branches: bool,
    /// Every instruction's address.
    pub instructions: bool,
    /// Loads and stores to these ranges.
    pub accesses: Vec<AccessRange>,
    /// The IOP's loads and stores to device registers in these ranges (IOP
    /// physical addresses).
    pub iop_accesses: Vec<AccessRange>,
    /// Records to keep, at most (0: [`DEFAULT_RECORDS`]); later ones are
    /// counted, not kept.
    pub limit: usize,
}

/// One thing a trace saw. Addresses are virtual, as the EE ran them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Record {
    /// A call.
    Call {
        /// The calling instruction.
        from: u32,
        /// The callee.
        to: u32,
        /// The stack pointer the callee got.
        sp: u32,
        /// `a0`–`a3` as the callee got them (after the delay slot).
        args: [u32; 4],
        /// Through a register (`jalr`).
        indirect: bool,
    },
    /// A return (`jr ra`).
    Return {
        /// The `jr`.
        from: u32,
        /// Where it returned to.
        to: u32,
    },
    /// A taken branch or jump.
    Branch {
        /// The branch.
        from: u32,
        /// Its target.
        to: u32,
        /// A jump through a register.
        indirect: bool,
    },
    /// An instruction ran.
    Instruction {
        /// Its address.
        pc: u32,
    },
    /// A load or store by the IOP to a device register.
    IopAccess {
        /// The IOP instruction that made it.
        pc: u32,
        /// IOP physical address.
        address: u32,
        /// Bytes.
        size: u8,
        /// A store.
        write: bool,
        /// What was read or written.
        value: u32,
    },
    /// A load or store.
    Access {
        /// The instruction that made it.
        pc: u32,
        /// Physical address.
        address: u32,
        /// Bytes.
        size: u8,
        /// A store.
        write: bool,
        /// What was read or written.
        value: u128,
    },
}

/// Executed instructions, by physical address.
#[derive(Clone, Debug, Default)]
pub struct Coverage {
    /// A bit per word of main RAM.
    ram: Vec<u64>,
    /// Everything else (the boot ROM, the scratchpad).
    other: BTreeSet<u32>,
    count: usize,
}

impl Coverage {
    fn insert(&mut self, address: u32) {
        let word = address as usize / 4;
        if (address as usize) < RAM_SIZE {
            if self.ram.is_empty() {
                self.ram = vec![0; RAM_SIZE / 4 / 64];
            }
            let (slot, bit) = (word / 64, word % 64);
            if self.ram[slot] >> bit & 1 == 0 {
                self.ram[slot] |= 1 << bit;
                self.count += 1;
            }
        } else if self.other.insert(address) {
            self.count += 1;
        }
    }

    /// Whether the instruction at physical `address` ran.
    pub fn contains(&self, address: u32) -> bool {
        if (address as usize) < RAM_SIZE {
            let word = address as usize / 4;
            self.ram.get(word / 64).is_some_and(|w| w >> (word % 64) & 1 != 0)
        } else {
            self.other.contains(&address)
        }
    }

    /// Instructions that ran.
    pub fn count(&self) -> usize {
        self.count
    }

    /// Their addresses, ascending.
    pub fn addresses(&self) -> impl Iterator<Item = u32> + '_ {
        let ram = self.ram.iter().enumerate().flat_map(|(slot, &bits)| {
            (0..64).filter(move |b| bits >> b & 1 != 0).map(move |b| ((slot * 64 + b) * 4) as u32)
        });
        ram.chain(self.other.iter().copied())
    }

    /// Runs of consecutive instructions, as (start, bytes), ascending; with
    /// `without`, only what did not run there.
    pub fn ranges(&self, without: Option<&Self>) -> Vec<(u32, u32)> {
        let mut ranges: Vec<(u32, u32)> = Vec::new();
        for address in self.addresses().filter(|&a| without.is_none_or(|w| !w.contains(a))) {
            match ranges.last_mut() {
                Some((start, len)) if *start + *len == address => *len += 4,
                _ => ranges.push((address, 4)),
            }
        }
        ranges
    }
}

/// A call or jump waiting for its delay slot, after which its target is
/// where the EE is.
#[derive(Clone, Copy, Debug)]
struct Pending {
    from: u32,
    kind: Kind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Call { indirect: bool },
    Return,
    Branch { indirect: bool },
}

/// A trace: what it was asked for and what it saw.
#[derive(Clone, Debug)]
pub struct Trace {
    spec: TraceSpec,
    records: Vec<Record>,
    /// Records past the limit, not kept.
    dropped: u64,
    coverage: Coverage,
    instructions: u64,
    pending: Option<Pending>,
}

impl Trace {
    /// A trace recording what `spec` asks for.
    pub fn new(mut spec: TraceSpec) -> Self {
        spec.limit = match spec.limit {
            0 => DEFAULT_RECORDS,
            n => n.min(MAX_RECORDS),
        };
        Self {
            spec,
            records: Vec::new(),
            dropped: 0,
            coverage: Coverage::default(),
            instructions: 0,
            pending: None,
        }
    }

    /// What it records.
    pub fn spec(&self) -> &TraceSpec {
        &self.spec
    }

    /// What it recorded, in order.
    pub fn records(&self) -> &[Record] {
        &self.records
    }

    /// Records past the limit.
    pub fn dropped(&self) -> u64 {
        self.dropped
    }

    /// The instructions that ran.
    pub fn coverage(&self) -> &Coverage {
        &self.coverage
    }

    /// Instructions run while it was armed.
    pub fn instructions(&self) -> u64 {
        self.instructions
    }

    /// Whether it needs to see bus accesses.
    pub(crate) fn watches_accesses(&self) -> bool {
        !self.spec.accesses.is_empty()
    }

    /// Whether it records anything of the EE's, which needs the EE run an
    /// instruction at a time.
    pub(crate) fn needs_ee_steps(&self) -> bool {
        let s = &self.spec;
        s.coverage || s.calls || s.branches || s.instructions || !s.accesses.is_empty()
    }

    /// IOP accesses the bus logged (for every trace's ranges), and how many
    /// it could not keep: this trace keeps those in its own ranges.
    pub(crate) fn iop_accesses(&mut self, accesses: &[IopAccess], lost: u64) {
        if self.spec.iop_accesses.is_empty() {
            return;
        }
        self.dropped += lost;
        for a in accesses {
            let end = a.address.saturating_add(u32::from(a.size));
            let wanted = self.spec.iop_accesses.iter().any(|r| {
                a.address < r.range.end
                    && r.range.start < end
                    && if a.write { r.writes } else { r.reads }
            });
            if wanted {
                self.push(Record::IopAccess {
                    pc: a.pc,
                    address: a.address,
                    size: a.size,
                    write: a.write,
                    value: a.value,
                });
            }
        }
    }

    fn push(&mut self, record: Record) {
        if self.records.len() < self.spec.limit {
            self.records.push(record);
        } else {
            self.dropped += 1;
        }
    }

    /// Before the instruction `word` at `pc` (physical `key`) runs.
    pub(crate) fn before(&mut self, pc: u32, key: u32) {
        self.instructions += 1;
        if self.spec.coverage {
            self.coverage.insert(key);
        }
        if self.spec.instructions {
            self.push(Record::Instruction { pc });
        }
    }

    /// After it ran: `taken` when it was a branch or jump that is taken
    /// (its delay slot is next), `now` the PC, `gpr` the registers.
    pub(crate) fn after(
        &mut self,
        pc: u32,
        word: u32,
        taken: bool,
        now: u32,
        gpr: impl Fn(usize) -> u32,
    ) {
        // The delay slot of a pending call or jump just ran: the EE is at
        // its target.
        if let Some(p) = self.pending.take()
            && pc == p.from.wrapping_add(4)
        {
            let record = match p.kind {
                Kind::Call { indirect } => Record::Call {
                    from: p.from,
                    to: now,
                    sp: gpr(29),
                    args: [gpr(4), gpr(5), gpr(6), gpr(7)],
                    indirect,
                },
                Kind::Return => Record::Return { from: p.from, to: now },
                Kind::Branch { indirect } => Record::Branch { from: p.from, to: now, indirect },
            };
            let wanted = match record {
                Record::Branch { .. } => self.spec.branches,
                _ => self.spec.calls,
            };
            if wanted {
                self.push(record);
            }
        }
        if !taken {
            return;
        }
        let op = word >> 26;
        let register_jump = op == 0 && matches!(word & 0x3f, 0x08 | 0x09);
        let kind = match usage(word).flow {
            Flow::Call => Kind::Call { indirect: register_jump },
            Flow::Jump if register_jump && (word >> 21) & 0x1f == 31 => Kind::Return,
            _ => Kind::Branch { indirect: register_jump },
        };
        if self.spec.calls || self.spec.branches {
            self.pending = Some(Pending { from: pc, kind });
        }
    }

    /// An access by the instruction at `pc`.
    pub(crate) fn access(&mut self, pc: u32, address: u32, size: u8, write: bool, value: u128) {
        let end = address.saturating_add(u32::from(size));
        let logged = self.spec.accesses.iter().any(|a| {
            address < a.range.end && a.range.start < end && if write { a.writes } else { a.reads }
        });
        if logged {
            self.push(Record::Access { pc, address, size, write, value });
        }
    }
}

/// Reports bus accesses to the traces that log them, skipping the
/// instruction's own fetch.
pub(crate) struct TraceObserver<'a, O> {
    pub(crate) traces: Vec<&'a mut Trace>,
    pub(crate) pc: u32,
    /// The instruction's physical address; its first read there is the
    /// fetch.
    pub(crate) fetch: Option<u32>,
    /// Watchpoints, which see every access.
    pub(crate) inner: O,
}

impl<O: AccessObserver> AccessObserver for TraceObserver<'_, O> {
    fn read(&mut self, addr: u32, size: u8, value: u128) {
        self.inner.read(addr, size, value);
        if self.fetch == Some(addr) && size == 4 {
            self.fetch = None;
            return;
        }
        for trace in self.traces.iter_mut() {
            trace.access(self.pc, addr, size, false, value);
        }
    }

    fn write(&mut self, addr: u32, size: u8, value: u128) {
        self.inner.write(addr, size, value);
        for trace in self.traces.iter_mut() {
            trace.access(self.pc, addr, size, true, value);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coverage_merges_runs_and_diffs() {
        let mut a = Coverage::default();
        for address in [0x100, 0x104, 0x108, 0x200, 0x1fc0_0000] {
            a.insert(address);
        }
        a.insert(0x104);
        assert_eq!(a.count(), 5);
        assert_eq!(a.ranges(None), [(0x100, 12), (0x200, 4), (0x1fc0_0000, 4)]);
        let mut b = Coverage::default();
        b.insert(0x104);
        b.insert(0x1fc0_0000);
        assert_eq!(a.ranges(Some(&b)), [(0x100, 4), (0x108, 4), (0x200, 4)]);
    }

    #[test]
    fn records_stop_at_the_limit_and_are_counted() {
        let mut trace =
            Trace::new(TraceSpec { instructions: true, limit: 2, ..TraceSpec::default() });
        for pc in [0, 4, 8] {
            trace.before(pc, pc);
        }
        assert_eq!(trace.records().len(), 2);
        assert_eq!((trace.dropped(), trace.instructions()), (1, 3));
    }
}
