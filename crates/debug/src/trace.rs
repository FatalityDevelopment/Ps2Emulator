//! Traces: what the EE does while it runs, recorded inside the run loop,
//! and the IOP's device register accesses.
//!
//! A [`Trace`] keeps, as asked: which instructions ran (coverage), calls
//! with their arguments, returns, taken branches and jumps, every
//! instruction, loads and stores to chosen ranges ("who writes this"), and
//! the IOP's loads and stores to device registers in chosen ranges ("every
//! instruction touching the CDVD S-command registers"). Records are
//! bounded; coverage is not (a bit per RAM word, and a counter where asked). While a trace records
//! anything of the EE's the debugger runs the interpreter one instruction
//! at a time, as it does for breakpoints, so traces cost nothing otherwise;
//! IOP accesses are recorded by the bus at full speed (see
//! [`ps2_system::iop_access`]).

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;

use ps2_analysis::usage::{Flow, usage};
use ps2_system::{AccessObserver, bus::RAM_SIZE, iop_access::IopAccess};

use crate::os::Module;

/// Identifies a trace.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TraceId(pub u32);

/// Records a trace keeps by default, and at most.
pub const DEFAULT_RECORDS: usize = 1 << 16;
/// Records a trace keeps at most.
pub const MAX_RECORDS: usize = 1 << 22;
/// IOP RAM's 2 MiB: IOP code addresses are compared within it.
const IOP_RAM_MASK: u32 = 0x001f_ffff;

/// An IOP module a trace's records were made in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TracedModule {
    /// Its name, as it registered.
    pub name: String,
    /// Where its code started, as the module list gives it.
    pub text: u32,
    /// Its code's size.
    pub text_size: u32,
}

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
    /// How often each instruction runs ([`Trace::counts`]).
    pub counts: bool,
    /// Physical code addresses `coverage`, `counts` and `instructions` are
    /// kept for (empty: all).
    pub code: Vec<Range<u32>>,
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
        /// The instruction at `pc` when it ran.
        code: u32,
        /// The module whose code it was, an index into [`Trace::modules`]:
        /// `None` outside every module, and where that is not certain.
        module: Option<u16>,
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

/// Instructions per page of [`Counts`].
const COUNT_PAGE: usize = 1024;

/// How often instructions ran, by physical address.
#[derive(Clone, Debug, Default)]
pub struct Counts {
    /// Main RAM's words, a page at a time as code runs in it.
    ram: Vec<Option<Box<[u64; COUNT_PAGE]>>>,
    /// Everything else (the boot ROM, the scratchpad).
    other: BTreeMap<u32, u64>,
}

impl Counts {
    fn add(&mut self, address: u32) {
        if (address as usize) < RAM_SIZE {
            if self.ram.is_empty() {
                self.ram = vec![None; RAM_SIZE / 4 / COUNT_PAGE];
            }
            let word = address as usize / 4;
            let page = self.ram[word / COUNT_PAGE].get_or_insert_with(|| Box::new([0; COUNT_PAGE]));
            page[word % COUNT_PAGE] += 1;
        } else {
            *self.other.entry(address).or_default() += 1;
        }
    }

    /// The addresses that ran and how often, ascending.
    pub fn iter(&self) -> impl Iterator<Item = (u32, u64)> + '_ {
        let ram = self.ram.iter().enumerate().filter_map(|(k, page)| Some((k, page.as_ref()?)));
        let ram = ram.flat_map(|(k, page)| {
            page.iter()
                .enumerate()
                .map(move |(n, &count)| (((k * COUNT_PAGE + n) * 4) as u32, count))
        });
        ram.filter(|&(_, count)| count > 0).chain(self.other.iter().map(|(&a, &n)| (a, n)))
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
    /// The IOP modules records were made in, each once.
    modules: Vec<TracedModule>,
    /// Records past the limit, not kept.
    dropped: u64,
    coverage: Coverage,
    counts: Counts,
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
            modules: Vec::new(),
            dropped: 0,
            coverage: Coverage::default(),
            counts: Counts::default(),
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

    /// The IOP modules [`Record::IopAccess`] records name: the code that was
    /// loaded when they ran, which may since have been unloaded.
    pub fn modules(&self) -> &[TracedModule] {
        &self.modules
    }

    /// The module an IOP access record ran in, and its `pc`'s offset into
    /// the module's text.
    pub fn module_of(&self, record: &Record) -> Option<(&TracedModule, u32)> {
        let Record::IopAccess { pc, module: Some(i), .. } = *record else { return None };
        let m = self.modules.get(usize::from(i))?;
        Some((m, (pc & IOP_RAM_MASK).wrapping_sub(m.text & IOP_RAM_MASK)))
    }

    /// Records past the limit.
    pub fn dropped(&self) -> u64 {
        self.dropped
    }

    /// The instructions that ran.
    pub fn coverage(&self) -> &Coverage {
        &self.coverage
    }

    /// How often each instruction ran.
    pub fn counts(&self) -> &Counts {
        &self.counts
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
        s.coverage || s.counts || s.calls || s.branches || s.instructions || !s.accesses.is_empty()
    }

    /// Whether it needs to see where instructions lead ([`Trace::after`]).
    pub(crate) fn follows_flow(&self) -> bool {
        self.spec.calls || self.spec.branches
    }

    /// IOP accesses the bus logged (for every trace's ranges), and how many
    /// it could not keep: this trace keeps those in its own ranges.
    /// Takes the accesses the IOP bus logged that are in this trace's
    /// ranges. `owners` holds, for each access, the module the kernel's list
    /// placed its instruction in (to be confirmed by
    /// [`Trace::confirm_modules`]).
    pub(crate) fn iop_accesses(
        &mut self,
        accesses: &[IopAccess],
        lost: u64,
        owners: &[Option<&Module>],
    ) {
        if self.spec.iop_accesses.is_empty() {
            return;
        }
        self.dropped += lost;
        for (k, a) in accesses.iter().enumerate() {
            let end = a.address.saturating_add(u32::from(a.size));
            let wanted = self.spec.iop_accesses.iter().any(|r| {
                a.address < r.range.end
                    && r.range.start < end
                    && if a.write { r.writes } else { r.reads }
            });
            if wanted {
                let module = owners.get(k).copied().flatten().and_then(|m| self.module_index(m));
                self.push(Record::IopAccess {
                    pc: a.pc,
                    address: a.address,
                    size: a.size,
                    write: a.write,
                    value: a.value,
                    code: a.code,
                    module,
                });
            }
        }
    }

    /// Keeps each IOP record's module only where `confirms(module, pc,
    /// code)` says the instruction was that module's.
    pub(crate) fn confirm_modules(&mut self, confirms: impl Fn(&TracedModule, u32, u32) -> bool) {
        for record in &mut self.records {
            if let Record::IopAccess { pc, code, module: module @ Some(_), .. } = record {
                let m = module.and_then(|i| self.modules.get(usize::from(i)));
                if !m.is_some_and(|m| confirms(m, *pc, *code)) {
                    *module = None;
                }
            }
        }
    }

    /// A module's index in [`Trace::modules`], added the first time.
    fn module_index(&mut self, m: &Module) -> Option<u16> {
        let known = self.modules.iter().position(|t| t.text == m.text && t.name == m.name);
        let index = match known {
            Some(i) => i,
            None if self.modules.len() < usize::from(u16::MAX) => {
                self.modules.push(TracedModule {
                    name: m.name.clone(),
                    text: m.text,
                    text_size: m.text_size,
                });
                self.modules.len() - 1
            }
            None => return None,
        };
        u16::try_from(index).ok()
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
        if !self.spec.code.is_empty() && !self.spec.code.iter().any(|r| r.contains(&key)) {
            return;
        }
        if self.spec.coverage {
            self.coverage.insert(key);
        }
        if self.spec.counts {
            self.counts.add(key);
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
    fn iop_records_keep_the_module_they_ran_in() {
        let module = |name: &str, text: u32| Module {
            name: name.into(),
            version: 0x101,
            entry: text,
            gp: 0,
            text,
            text_size: 0x1000,
            data_size: 0,
            bss_size: 0,
        };
        let access = |pc: u32| IopAccess {
            pc,
            address: 0x1f40_2016,
            size: 1,
            write: true,
            value: 1,
            code: pc,
        };
        let mut trace = Trace::new(TraceSpec {
            iop_accesses: vec![AccessRange {
                range: 0x1f40_2000..0x1f40_2040,
                reads: true,
                writes: true,
            }],
            ..TraceSpec::default()
        });
        // Before the IOP reboots: cdvdman at 0x20000, and code outside it.
        let boot = module("cdvdman", 0x2_0000);
        trace.iop_accesses(&[access(0x8002_0010), access(0x9_0000)], 0, &[Some(&boot), None]);
        // After: another module at the same address, and cdvdman elsewhere.
        let (fsv, man) = (module("cdvdfsv", 0x2_0000), module("cdvdman", 0x3_0000));
        trace.iop_accesses(
            &[access(0x2_0020), access(0x3_0040), access(0x2_0030)],
            0,
            &[Some(&fsv), Some(&man), Some(&fsv)],
        );

        let named: Vec<_> = trace
            .records()
            .iter()
            .map(|r| trace.module_of(r).map(|(m, offset)| (m.name.as_str(), m.text, offset)))
            .collect();
        assert_eq!(
            named,
            [
                Some(("cdvdman", 0x2_0000, 0x10)),
                None,
                Some(("cdvdfsv", 0x2_0000, 0x20)),
                Some(("cdvdman", 0x3_0000, 0x40)),
                Some(("cdvdfsv", 0x2_0000, 0x30)),
            ]
        );
        assert_eq!(trace.modules().len(), 3, "each module once");

        // When it stops: cdvdfsv's code at 0x20030 was not what ran there.
        trace.confirm_modules(|m, pc, code| !(m.name == "cdvdfsv" && code == pc && pc == 0x2_0030));
        let kept: Vec<_> = trace.records().iter().map(|r| trace.module_of(r).is_some()).collect();
        assert_eq!(kept, [true, false, true, true, false]);
    }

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
