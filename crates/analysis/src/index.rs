//! The code index: [`CodeIndex::build`] scans a memory image once and
//! answers "who refers to X", "which function holds X" and "is X data".

use std::collections::{BTreeSet, HashSet};

use crate::{
    address::{self, IOP_RAM},
    usage::{self, Flow},
};

/// Which CPU's code a region holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Cpu {
    /// The EE: main RAM, scratchpad, boot ROM.
    Ee,
    /// The IOP: IOP RAM, indexed at [`address::IOP_RAM`].
    Iop,
}

/// How an instruction or data word refers to an address.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum RefKind {
    /// `jal`, `bal`, `bgezal`, `jalr` through a register holding a known
    /// address.
    Call,
    /// `j`, `b`.
    Jump,
    /// A conditional branch.
    Branch,
    /// `jr` through a register holding a known address.
    RegisterJump,
    /// An address built in a register (`lui` + `addiu`/`ori`/`daddiu`).
    Address,
    /// A load from an address built in a register.
    Load,
    /// A store to an address built in a register.
    Store,
    /// A data word that looks like an address.
    Pointer,
    /// A switch table entry.
    Case,
}

impl RefKind {
    /// Whether this is a reference from code rather than from data.
    pub const fn from_code(self) -> bool {
        !matches!(self, Self::Pointer | Self::Case)
    }
}

/// `from` refers to `target` (both normalized, see [`address`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ref {
    /// The address referred to.
    pub target: u32,
    /// The instruction or data word that refers to it.
    pub from: u32,
    /// How.
    pub kind: RefKind,
}

/// What a [`Table`] holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TableKind {
    /// Switch-table entries (code addresses a `jr` jumps through).
    Jump,
    /// Pointers.
    Pointer,
    /// Floats.
    Float,
}

/// A run of 4-byte entries that is data, not code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Table {
    /// First entry.
    pub start: u32,
    /// Entries.
    pub count: u32,
    /// What they hold.
    pub kind: TableKind,
}

impl Table {
    /// Just past the last entry.
    pub const fn end(&self) -> u32 {
        self.start + self.count * 4
    }
}

/// A function: `start` to `end`, the address of its last instruction
/// (inclusive; trailing padding excluded).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Function {
    /// Entry point.
    pub start: u32,
    /// Last instruction.
    pub end: u32,
}

/// The index of one region of memory.
#[derive(Clone, Debug)]
pub struct CodeIndex {
    base: u32,
    cpu: Cpu,
    image: Vec<u8>,
    /// Sorted by target, then by `from`.
    refs: Vec<Ref>,
    /// Sorted by start, not overlapping.
    functions: Vec<Function>,
    /// Sorted by start, not overlapping.
    tables: Vec<Table>,
}

/// `jr ra`.
const JR_RA: u32 = 0x03e0_0008;
/// Most entries a table is read to.
const MAX_TABLE_ENTRIES: u32 = 1024;
/// Fewest pointer words in a row that make a pointer table.
const MIN_POINTER_RUN: u32 = 4;
/// Most entries a float table is read to.
const MAX_FLOAT_ENTRIES: u32 = 256;
/// How far before its `jr` a `sltiu` bounds a switch table.
const SLTIU_REACH: u32 = 0x40;
/// How far from its `jr` a switch table's targets may be.
const CASE_REACH: u32 = 0x2_0000;

/// A `jr` through a register loaded from a table: `table`, found at `jr`,
/// with `bound` entries when an `sltiu` before it says so (0: unknown).
struct SwitchJump {
    table: u32,
    jr: u32,
    bound: u32,
}

const fn is_memory_op(op: u32) -> bool {
    matches!(op, 0x1a | 0x1b | 0x1e | 0x1f | 0x20..=0x2e | 0x31 | 0x36 | 0x37 | 0x39 | 0x3e | 0x3f)
}

const fn is_store(op: u32) -> bool {
    matches!(op, 0x1f | 0x28..=0x2e | 0x39 | 0x3e | 0x3f)
}

/// Whether register `r` is in the set `regs`.
const fn has(regs: u32, r: usize) -> bool {
    regs & (1 << r) != 0
}

/// Zero, or a finite float between about 1e-10 and 1e10 in magnitude.
const fn is_sane_float(bits: u32) -> bool {
    if bits & 0x7fff_ffff == 0 {
        return true;
    }
    let exponent = (bits >> 23) & 0xff;
    exponent >= 0x5e && exponent <= 0x9f
}

impl CodeIndex {
    /// Indexes `image`, the bytes of memory at the normalized address
    /// `base` (0 for main RAM, [`address::IOP_RAM`] for IOP RAM), holding
    /// `cpu`'s code.
    pub fn build(base: u32, image: Vec<u8>, cpu: Cpu) -> Self {
        let mut index =
            Self { base, cpu, image, refs: Vec::new(), functions: Vec::new(), tables: Vec::new() };
        let (switches, float_loads) = index.scan();
        index.add_jump_tables(&switches);
        index.refs.sort_unstable_by_key(|r| (r.target, r.from));
        index.find_functions();
        index.add_data_tables(&float_loads);
        index.tables.sort_unstable_by_key(|t| t.start);
        index
    }

    /// Where the image starts.
    pub fn base(&self) -> u32 {
        self.base
    }

    /// Just past the image.
    pub fn end(&self) -> u32 {
        self.base.wrapping_add(self.image.len() as u32)
    }

    /// Whose code the region holds.
    pub fn cpu(&self) -> Cpu {
        self.cpu
    }

    /// The instruction or data word at normalized `address`, as indexed.
    pub fn word(&self, address: u32) -> Option<u32> {
        let at = address.checked_sub(self.base)? as usize;
        let bytes = self.image.get(at..at.checked_add(4)?)?;
        Some(u32::from_le_bytes(bytes.try_into().ok()?))
    }

    /// Every reference, by target then source.
    pub fn refs(&self) -> &[Ref] {
        &self.refs
    }

    /// References to `address` (any alias), by source.
    pub fn refs_to(&self, address: u32) -> &[Ref] {
        let target = self.fold(address);
        let lo = self.refs.partition_point(|r| r.target < target);
        let hi = self.refs.partition_point(|r| r.target <= target);
        &self.refs[lo..hi]
    }

    /// References to `address` from code and from data.
    pub fn count_to(&self, address: u32) -> (usize, usize) {
        let refs = self.refs_to(address);
        let code = refs.iter().filter(|r| r.kind.from_code()).count();
        (code, refs.len() - code)
    }

    /// Every function found, by address.
    pub fn functions(&self) -> &[Function] {
        &self.functions
    }

    /// The function holding `address`.
    pub fn function_at(&self, address: u32) -> Option<Function> {
        let at = self.fold(address);
        let i = self.functions.partition_point(|f| f.start <= at).checked_sub(1)?;
        let function = self.functions[i];
        (at <= function.end).then_some(function)
    }

    /// Every data table found, by address.
    pub fn tables(&self) -> &[Table] {
        &self.tables
    }

    /// The table holding `address`, with the entry's index.
    pub fn table_at(&self, address: u32) -> Option<(Table, u32)> {
        let at = self.fold(address);
        let i = self.tables.partition_point(|t| t.start <= at).checked_sub(1)?;
        let table = self.tables[i];
        (at < table.end() && (at - table.start) % 4 == 0).then(|| (table, (at - table.start) / 4))
    }

    /// Whether normalized `address` is inside the image.
    pub fn contains(&self, address: u32) -> bool {
        address >= self.base && address < self.end()
    }

    /// An address as the index stores it. IOP addresses are folded only
    /// for an IOP index, so EE code's small addresses stay EE addresses.
    fn fold(&self, address: u32) -> u32 {
        address::normalize(address, self.cpu == Cpu::Iop)
    }

    fn iop(&self) -> bool {
        self.cpu == Cpu::Iop
    }

    fn add(&mut self, target: u32, from: u32, kind: RefKind) {
        let target = address::normalize(target, self.iop());
        if address::plausible(target, kind == RefKind::Pointer) {
            self.refs.push(Ref { target, from, kind });
        }
    }

    /// The address the CPU executes `at` from: IOP code runs at its own
    /// addresses, not where the EE sees IOP RAM.
    fn cpu_pc(&self, at: u32) -> u32 {
        if self.iop() { at.wrapping_sub(IOP_RAM) } else { at }
    }

    /// The linear scan: static control flow, addresses built in registers
    /// and the accesses through them, pointers, and the raw material for
    /// switch and float tables.
    fn scan(&mut self) -> (Vec<SwitchJump>, BTreeSet<u32>) {
        // Registers holding known values (zero always does).
        let mut known = 1u32;
        let mut values = [0u32; 32];
        // Switch tables: `lui rB, hi` + `addu rB, rB, rIndex` leaves rB =
        // table base plus an unknown index (`lui_part`); `lw rT, lo(rB)`
        // loads an entry (`table_load`); `jr rT` jumps through it.
        // `sltiu at, rIndex, N` before it bounds the table.
        let mut lui_part = [None::<u32>; 32];
        let mut table_load = [None::<u32>; 32];
        let mut sltiu = None::<(u32, u32)>;
        let mut reset_after_slot = false;
        let mut switches = Vec::new();
        let mut float_loads = BTreeSet::new();

        let words = self.image.len() / 4;
        for i in 0..words {
            let w = u32::from_le_bytes(self.image[4 * i..4 * i + 4].try_into().unwrap_or_default());
            let at = self.base.wrapping_add(4 * i as u32);
            let pc = self.cpu_pc(at);

            if w & 3 == 0 && w != 0 {
                self.add(w, at, RefKind::Pointer);
            }

            let op = w >> 26;
            let rs = ((w >> 21) & 0x1f) as usize;
            let rt = ((w >> 16) & 0x1f) as usize;
            let rd = ((w >> 11) & 0x1f) as usize;
            let funct = w & 0x3f;
            let used = usage::usage(w);

            if op == 0x02 || op == 0x03 {
                let kind = if op == 0x03 { RefKind::Call } else { RefKind::Jump };
                self.add(usage::jump_target(pc, w), at, kind);
            } else if op != 0x00 && used.flow != Flow::None {
                let kind = match used.flow {
                    Flow::Call => RefKind::Call,
                    Flow::Jump => RefKind::Jump,
                    _ => RefKind::Branch,
                };
                self.add(usage::branch_target(pc, w), at, kind);
            } else if op == 0x00 && matches!(funct, 0x08 | 0x09) && has(known, rs) {
                let kind = if funct == 0x09 { RefKind::Call } else { RefKind::RegisterJump };
                self.add(values[rs], at, kind);
            }

            // Addresses built in registers.
            let mut tracked = false;
            match op {
                0x0f if rt != 0 => {
                    // lui
                    values[rt] = (w & 0xffff) << 16;
                    known |= 1 << rt;
                    tracked = true;
                }
                0x0f => tracked = true,
                0x09 | 0x19 | 0x0d if rt != 0 && rs != 0 && has(known, rs) => {
                    // addiu, daddiu, ori
                    let value = if op == 0x0d {
                        values[rs] | (w & 0xffff)
                    } else {
                        values[rs].wrapping_add(w as u16 as i16 as u32)
                    };
                    self.add(value, at, RefKind::Address);
                    values[rt] = value;
                    known |= 1 << rt;
                    tracked = true;
                }
                _ => {}
            }

            if is_memory_op(op) && rs != 0 && has(known, rs) {
                let ea = values[rs].wrapping_add(w as u16 as i16 as u32);
                let kind = if is_store(op) { RefKind::Store } else { RefKind::Load };
                self.add(ea, at, kind);
                if matches!(op, 0x31 | 0x36) {
                    // lwc1, lqc2 read floats
                    float_loads.insert(address::normalize(ea, self.iop()));
                }
            }

            // Switch-table tracking.
            let mut table_reg = None;
            let (mut new_lui_part, mut new_table_load) = (None, None);
            if op == 0x00 && matches!(funct, 0x21 | 0x2d) {
                // addu, daddu
                table_reg = Some(rd);
                if rs != 0 && has(known, rs) && !has(known, rt) {
                    new_lui_part = Some(values[rs]);
                } else if rt != 0 && has(known, rt) && !has(known, rs) {
                    new_lui_part = Some(values[rt]);
                }
            } else if op == 0x23 {
                // lw rt, lo(rB)
                if let Some(part) = lui_part[rs] {
                    table_reg = Some(rt);
                    new_table_load = Some(part.wrapping_add(w as u16 as i16 as u32));
                }
            } else if op == 0x00 && funct == 0x08 && rs != 31 {
                if let Some(table) = table_load[rs] {
                    let bound = match sltiu {
                        Some((sltiu_at, n)) if at - sltiu_at <= SLTIU_REACH => n,
                        _ => 0,
                    };
                    switches.push(SwitchJump { table, jr: at, bound });
                }
            } else if op == 0x0b {
                sltiu = Some((at, w & 0xffff));
            }

            for r in 1..32 {
                if used.writes & (1 << r) == 0 {
                    continue;
                }
                if !tracked {
                    known &= !(1 << r);
                }
                lui_part[r] = None;
                table_load[r] = None;
            }
            if let Some(r) = table_reg.filter(|&r| r != 0) {
                lui_part[r] = new_lui_part;
                table_load[r] = new_table_load;
            }

            // Registers do not carry over the end of a function (`jr ra`,
            // `j`): forget them after the delay slot.
            if reset_after_slot {
                known = 1;
                lui_part = [None; 32];
                table_load = [None; 32];
                sltiu = None;
                reset_after_slot = false;
            }
            if used.flow == Flow::Jump {
                reset_after_slot = true;
            }
        }
        (switches, float_loads)
    }

    /// Reads each switch table: entries run while they are code addresses
    /// near the `jr` (or up to the `sltiu` bound). Each entry is also a
    /// [`RefKind::Case`] reference to its target.
    fn add_jump_tables(&mut self, switches: &[SwitchJump]) {
        let mut seen = HashSet::new();
        for switch in switches {
            let table = address::normalize(switch.table, self.iop());
            if table % 4 != 0 || !self.contains(table) || !self.contains(table + 3) {
                continue;
            }
            if !seen.insert(table) {
                continue;
            }
            let limit = if switch.bound > 0 {
                switch.bound.min(MAX_TABLE_ENTRIES)
            } else {
                MAX_TABLE_ENTRIES
            };
            let mut count = 0;
            while count < limit {
                let at = table + 4 * count;
                let Some(entry) = self.word(at) else { break };
                let target = address::normalize(entry, self.iop());
                let valid = target % 4 == 0
                    && self.contains(target)
                    && target.abs_diff(switch.jr) < CASE_REACH;
                if !valid {
                    break;
                }
                self.refs.push(Ref { target, from: at, kind: RefKind::Case });
                count += 1;
            }
            if count >= 2 {
                self.tables.push(Table { start: table, count, kind: TableKind::Jump });
            }
        }
    }

    /// Function boundaries:
    /// - every call target is a start;
    /// - so is the first instruction after a `jr ra` and its delay slot
    ///   (skipping zero padding) when it opens a stack frame (`addiu sp,
    ///   sp, -N`) or a data pointer points at it (functions only called
    ///   through tables).
    ///
    /// A function ends at the last non-padding word before the next start.
    fn find_functions(&mut self) {
        let in_region = |index: &Self, a: u32| a % 4 == 0 && index.contains(a);
        let mut starts = BTreeSet::new();
        let mut pointed = HashSet::new();
        for r in &self.refs {
            if !in_region(self, r.target) {
                continue;
            }
            match r.kind {
                RefKind::Call => {
                    starts.insert(r.target);
                }
                RefKind::Pointer => {
                    pointed.insert(r.target);
                }
                _ => {}
            }
        }
        let end = self.end();
        let mut a = self.base;
        while a.checked_add(12).is_some_and(|e| e <= end) {
            if self.word(a) == Some(JR_RA) {
                let mut next = a + 8;
                while self.word(next) == Some(0) {
                    next += 4;
                }
                let Some(w) = self.word(next) else { break };
                let opens_frame = w & 0xffff_0000 == 0x27bd_0000 && (w as u16 as i16) < 0;
                if opens_frame || pointed.contains(&next) {
                    starts.insert(next);
                }
            }
            a += 4;
        }
        let starts: Vec<u32> = starts.into_iter().collect();
        self.functions = starts
            .iter()
            .enumerate()
            .map(|(i, &start)| {
                let limit = starts.get(i + 1).copied().unwrap_or(end);
                let mut last = limit - 4;
                // Trailing alignment padding belongs to no function.
                while last > start
                    && self.word(last) == Some(0)
                    && self.word(last - 4) != Some(JR_RA)
                {
                    last -= 4;
                }
                Function { start, end: last }
            })
            .collect();
    }

    /// Pointer tables (runs of 4+ pointer words outside any function, whose
    /// start something outside the run refers to) and float tables (what
    /// `lwc1`/`lqc2` load from, while the words are sane floats).
    fn add_data_tables(&mut self, float_loads: &BTreeSet<u32>) {
        let mut covered: HashSet<u32> =
            self.tables.iter().flat_map(|t| (0..t.count).map(move |k| t.start + 4 * k)).collect();
        let is_pointer = |w: u32| {
            w % 4 == 0
                && w != 0
                && address::plausible(address::normalize(w, self.cpu == Cpu::Iop), true)
        };
        let referenced_from_outside = |index: &Self, at: u32, run_end: u32| {
            index.refs_to(at).iter().any(|r| r.from < at || r.from >= run_end)
        };

        let mut found = Vec::new();
        let mut run_start = 0;
        let mut run = 0u32;
        let mut flush = |run_start: u32, run: u32, covered: &HashSet<u32>| {
            if run >= MIN_POINTER_RUN
                && self.function_at(run_start).is_none()
                && !covered.contains(&run_start)
                && referenced_from_outside(self, run_start, run_start + 4 * run)
            {
                found.push(Table {
                    start: run_start,
                    count: run.min(MAX_TABLE_ENTRIES),
                    kind: TableKind::Pointer,
                });
            }
        };
        let mut a = self.base;
        while let Some(w) = self.word(a) {
            if is_pointer(w) {
                if run == 0 {
                    run_start = a;
                }
                run += 1;
            } else {
                flush(run_start, run, &covered);
                run = 0;
            }
            a += 4;
        }
        flush(run_start, run, &covered);
        for table in &found {
            covered.extend((0..table.count).map(|k| table.start + 4 * k));
        }

        for &start in float_loads {
            if start % 4 != 0
                || !self.contains(start)
                || self.function_at(start).is_some()
                || covered.contains(&start)
            {
                continue;
            }
            let mut count = 0;
            while count < MAX_FLOAT_ENTRIES {
                let at = start + 4 * count;
                match self.word(at) {
                    Some(w) if is_sane_float(w) && !covered.contains(&at) => count += 1,
                    _ => break,
                }
            }
            if count > 0 {
                covered.extend((0..count).map(|k| start + 4 * k));
                found.push(Table { start, count, kind: TableKind::Float });
            }
        }
        self.tables.extend(found);
    }
}
