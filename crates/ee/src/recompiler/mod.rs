//! Recompiler: runs straight-line stretches of guest code as native code.
//!
//! A *block* starts at an instruction and runs up to (and including) the
//! delay slot of the first branch, stopping earlier before an instruction
//! it does not compile, at the end of the 4 KiB page or after
//! [`MAX_BLOCK`] instructions. [`lower`] decides what compiles: integer
//! arithmetic (the trapping `ADD`, `ADDI` and `SUB` leave before an
//! overflow), branches and jumps, loads and stores, multiplies, divides
//! and HI/LO moves, the MMI operations that map onto a few host vector
//! instructions, and the FPU (in `f64` like the interpreter, rounded with
//! integer operations). Everything else (COP0, COP2, the rest of MMI,
//! unaligned loads and stores, traps, system calls) is left to the
//! interpreter, which stays the reference: a block must leave exactly the
//! state stepping its instructions would.
//!
//! Between blocks, [`Recompiler::run`] interprets *self-contained*
//! instructions itself ([`Ee::step_self_contained`]): those only registers,
//! VU0, RAM and the scratchpad can tell ran. The host has nothing to do
//! before or after them, so the run goes on; anything else (COP0, device
//! registers, exceptions) ends it.
//!
//! An exit that continues at a known address is *linked* to the block
//! there once both exist: it jumps straight into that block instead of
//! returning. A jump to a register (`JR`, `JALR`: function returns, jump
//! tables) looks its target up in the arena's dispatch table, which holds
//! the blocks of the lookup by virtual address ([`Recompiler::find`]). A
//! run of blocks ends at an exit with no link (an unknown target, a
//! register target not in the table, a side exit, a delay slot left to the
//! interpreter) or at a block that does not fit the cycle budget.
//!
//! Three rules keep that true:
//!
//! - **Memory.** Blocks access main RAM and the scratchpad directly. An
//!   access anywhere else (I/O, the kernel window), a misaligned one, or a
//!   store to a line compiled code was built from leaves the block
//!   *before* the instruction (a side exit), and the interpreter performs
//!   it.
//! - **Time.** Blocks run while each fits the cycle budget: the cycles
//!   left before the next scheduler deadline and COP0 event (see
//!   [`Ee::step_compiled`]), which each block checks on entry. Nothing a
//!   block executes can move either deadline, so the interpreter's
//!   per-instruction checks would all have passed.
//! - **Code changes.** The bus reports the first write to each line of
//!   [`CODE_LINE_SIZE`] bytes blocks were built from
//!   ([`Bus::watch_code_line`]). Before anything runs, the blocks over the
//!   written lines are compared with memory, and those whose code changed
//!   are dropped and unlinked. Compiled stores never write such a line
//!   (they exit instead), so no code changes while blocks run. Lines are
//!   short so that data next to code (as in the kernel's pages) does not
//!   count as code.

mod lower;

use ps2_jit::{Arena, BlockId, Layout, LinkId};

use crate::{
    Bus, Ee, EeError,
    cpu::{ARCH_SLOTS, STATE_SLOTS},
    memory::Target,
};

/// Bytes per code page: blocks never cross one.
pub const CODE_PAGE_SIZE: usize = 4096;
/// Bytes per code line: the unit in which the bus reports writes to code.
pub const CODE_LINE_SIZE: usize = 128;
/// Instructions per code page.
const PAGE_WORDS: usize = CODE_PAGE_SIZE / 4;
/// Largest main RAM blocks can use: one bit per line in
/// [`CODE_LINE_SLOTS`].
const MAX_RAM: usize = 32 << 20;
/// First slot of the bitmap of RAM lines that blocks were built from.
const CODE_LINES: usize = ARCH_SLOTS;
/// Slots of that bitmap.
const CODE_LINE_SLOTS: usize = MAX_RAM / CODE_LINE_SIZE / 64;
/// Slot holding the branch target of a block that leaves before its delay
/// slot, or jumps to a register. (The slot before it is unused; it keeps
/// save states' layout.)
const BRANCH_TARGET: usize = CODE_LINES + CODE_LINE_SLOTS + 1;
/// Slot holding the cycles blocks may still run.
const BUDGET: usize = BRANCH_TARGET + 1;
/// Slot holding whether COP1 is usable (non-zero), set before blocks run:
/// only interpreted instructions change `Status`.
const COP1_USABLE: usize = BUDGET + 1;
/// Slots of [`Ee`] state after the registers that blocks use.
pub(crate) const EXTRA_SLOTS: usize = CODE_LINE_SLOTS + 4;
/// Longest block, in instructions.
const MAX_BLOCK: usize = 64;
/// Native code kept before every block is dropped to make room.
const ARENA_SIZE: usize = 32 << 20;
/// Entries of the lookup from virtual address to page entry: as many as
/// the arena's dispatch table has, which mirrors the lookup's blocks.
const LOOKUP_SIZE: usize = ps2_jit::DISPATCH_ENTRIES;

/// Set in a block's result when the next instruction is a delay slot: bits
/// 0-31 are then the slot's address and the branch target is in
/// [`BRANCH_TARGET`]. Otherwise bits 0-31 are the address to continue at,
/// and bits 32-62 may name the unlinked exit taken
/// ([`Arena::returned_link`]).
const DELAY_SLOT: u64 = 1 << 63;

/// Page entry: not looked at yet.
const UNKNOWN: u32 = 0;
/// Page entry: no block starts here; step the interpreter.
const INTERPRET: u32 = 1;
/// Page entries from here on are `blocks` indices plus this.
const FIRST_BLOCK: u32 = 2;

/// Compiled blocks of EE code, by physical address.
pub struct Recompiler {
    /// `None` if the host has no backend or refused executable memory.
    arena: Option<Arena>,
    /// Per code page (as numbered by [`Bus::code_page`]), lazily created:
    /// per instruction, [`UNKNOWN`], [`INTERPRET`] or a block.
    pages: Vec<Option<Box<[u32; PAGE_WORDS]>>>,
    /// Recently used page entries by virtual address, direct-mapped: the
    /// fast path past address translation and the page tables. Virtual
    /// addresses translate the same way forever (`Ee::translate` has no
    /// TLB), so an entry only goes stale when its page entry does.
    lookup: Box<[Lookup; LOOKUP_SIZE]>,
    blocks: Vec<Compiled>,
    /// Bumped whenever every block is dropped.
    clears: u64,
    /// Instructions executed by blocks.
    executed: u64,
    /// Calls into native code (each runs one block or a chain of linked
    /// ones).
    entries: u64,
    /// The interpreter is finishing a block that did not fit before a
    /// deadline: until control flow leaves the straight run it is in, no
    /// blocks are compiled (see [`Recompiler::find`]).
    tail: bool,
    /// The address after the instruction the interpreter last stepped, or
    /// [`NOT_STEPPED`] if blocks ran since.
    stepped_to: u32,
}

/// [`Recompiler::stepped_to`] when blocks ran since the last interpreted
/// instruction (no instruction address is odd).
const NOT_STEPPED: u32 = 1;

/// A [`Recompiler::lookup`] entry.
#[derive(Debug, Clone, Copy)]
struct Lookup {
    /// Virtual address, or [`Lookup::EMPTY`].
    pc: u32,
    /// Its page entry: [`INTERPRET`] or a block.
    entry: u32,
}

impl Lookup {
    /// Matches no instruction (they are word-aligned).
    const EMPTY: Self = Self { pc: 1, entry: INTERPRET };
}

#[derive(Debug)]
struct Compiled {
    id: BlockId,
    /// Most instructions the block executes.
    len: u32,
    /// The instructions it was compiled from.
    words: Box<[u32]>,
    /// Exits of blocks linked to it.
    incoming: Vec<LinkId>,
    /// The block is an idle loop ([`is_idle_loop`]): it is never run,
    /// [`Recompiler::run`] moves time on to the deadline instead.
    idle: bool,
}

/// `BEQ zero, zero` (`B`) with its offset cleared.
const BRANCH_ALWAYS: u32 = 0x1000_0000;

/// Whether `words`, a block's instructions, are an idle loop: `NOP`s and a
/// `B` back to the first one with a `NOP` in its slot, such as the
/// kernel's idle thread (`0x81fc0`). Stepping it changes nothing but the
/// cycle count and `pc` until an interrupt comes, which only happens at a
/// deadline.
fn is_idle_loop(words: &[u32]) -> bool {
    let [body @ .., branch, 0] = words else { return false };
    // The branch's offset counts from its slot back to the first word.
    let back = (body.len() + 1) as u32;
    body.iter().all(|&word| word == 0) && *branch == BRANCH_ALWAYS | (back.wrapping_neg() & 0xffff)
}

impl Default for Recompiler {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for Recompiler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Recompiler")
            .field("enabled", &self.arena.is_some())
            .field("blocks", &self.blocks.len())
            .field("executed", &self.executed)
            .field("code_bytes", &self.arena.as_ref().map_or(0, Arena::used))
            .finish_non_exhaustive()
    }
}

impl Recompiler {
    /// An empty cache. Without a native backend (or executable memory)
    /// it compiles nothing and the interpreter runs everything.
    pub fn new() -> Self {
        Self::with_capacity(ARENA_SIZE)
    }

    /// An empty cache keeping up to `bytes` of native code.
    fn with_capacity(bytes: usize) -> Self {
        Self { arena: Arena::new(bytes).ok(), ..Self::disabled() }
    }

    /// A cache that never compiles: everything is interpreted.
    pub fn disabled() -> Self {
        Self {
            arena: None,
            pages: Vec::new(),
            lookup: Box::new([Lookup::EMPTY; LOOKUP_SIZE]),
            blocks: Vec::new(),
            clears: 0,
            executed: 0,
            entries: 0,
            tail: false,
            stepped_to: NOT_STEPPED,
        }
    }

    /// Whether blocks are compiled.
    pub fn is_enabled(&self) -> bool {
        self.arena.is_some()
    }

    /// Instructions executed by blocks so far.
    pub fn executed(&self) -> u64 {
        self.executed
    }

    /// Number of blocks compiled since the arena was last emptied.
    pub fn blocks(&self) -> usize {
        self.blocks.len()
    }

    /// Runs blocks from the EE's `pc` while there is one and it ends by
    /// cycle `stop`, which is after the current cycle. Returns whether
    /// anything was executed.
    ///
    /// Running blocks back to back is the same as returning between them:
    /// a block, or a self-contained instruction interpreted between them,
    /// moves no deadline and leaves interrupts as they were. The run stops
    /// at a delay slot a block leaves pending unless that is
    /// self-contained too.
    fn run<B: Bus>(&mut self, ee: &mut Ee, bus: &mut B, stop: u64) -> bool {
        while let Some(line) = bus.take_written_code_line() {
            self.check_line(bus, line);
        }
        if ee.pc != self.stepped_to {
            // A jump, branch or exception: the tail is behind us.
            self.tail = false;
        }
        let budget = stop - ee.cop0.cycle;
        // Instructions of the budget that were interpreted here.
        let mut interpreted = 0;
        ee.state[BUDGET] = budget;
        ee.state[COP1_USABLE] = u64::from(ee.cop0.coprocessor_usable(1));
        // The unlinked exit the last block left through, if any.
        let mut exit: Option<LinkId> = None;
        loop {
            let pc = ee.pc;
            let lookup = self.lookup[(pc / 4) as usize % LOOKUP_SIZE];
            let clears = self.clears;
            let entry = if lookup.pc == pc { lookup.entry } else { self.find(ee, bus, pc) };
            let Some(index) = entry.checked_sub(FIRST_BLOCK) else {
                // In a tail the interpreter must be seen stepping on.
                if self.tail || !self.interpret(ee, bus, &mut interpreted) {
                    break;
                }
                exit = None;
                continue;
            };
            let (Some(arena), Some(ram)) = (&mut self.arena, bus.ram()) else { break };
            let block = &mut self.blocks[index as usize];
            if ee.state[BUDGET] < u64::from(block.len) {
                // The block would return at once. The interpreter runs it
                // up to the deadline and on to its end.
                self.tail = true;
                break;
            }
            if block.idle {
                // Step the loop up to the deadline in one go: whole trips
                // round it, then the rest of the budget into its body
                // (where the interpreter would stand, possibly in the
                // branch's delay slot). Its exits are never linked to it, so
                // native code never runs it either.
                let len = u64::from(block.len);
                let into = (ee.state[BUDGET] % len) as u32;
                ee.state[BUDGET] = 0;
                ee.pc = pc.wrapping_add(4 * into);
                ee.next_pc = ee.pc.wrapping_add(4);
                if into == block.len - 1 {
                    ee.next_pc = pc;
                    ee.branch_pending = true;
                }
                break;
            }
            // Compiling may have dropped the exit's block.
            if let Some(exit) = exit.filter(|_| self.clears == clears) {
                arena.link(exit, block.id);
                block.incoming.push(exit);
            }
            let before = ee.state[BUDGET];
            self.entries += 1;
            let result = arena.run(block.id, &mut ee.state[..], ram, &mut ee.scratchpad[..]);
            if result & DELAY_SLOT != 0 {
                ee.pc = result as u32;
                ee.next_pc = ee.state[BRANCH_TARGET] as u32;
                ee.branch_pending = true;
                if !self.interpret(ee, bus, &mut interpreted) {
                    break;
                }
                exit = None;
                continue;
            }
            ee.pc = result as u32;
            ee.next_pc = ee.pc.wrapping_add(4);
            if ee.state[BUDGET] == before {
                // Nothing ran, though there was room: a side exit at once.
                if !self.interpret(ee, bus, &mut interpreted) {
                    break;
                }
                exit = None;
                continue;
            }
            exit = arena.returned_link(result);
        }
        let executed = budget - ee.state[BUDGET];
        ee.cop0.cycle += executed;
        self.executed += executed - interpreted;
        if executed != 0 {
            self.stepped_to = NOT_STEPPED;
            self.tail = false;
        }
        executed != 0
    }

    /// Interprets the next instruction (and its delay slot, if it is a
    /// taken branch) if it is self-contained and the budget has a cycle for
    /// it, counting in `interpreted`. Returns whether the run can go on
    /// after it: not if it did not run, if a delay slot is left pending, or
    /// if it raised an exception that changed `Status`, which decides when
    /// interrupts are taken.
    #[inline]
    fn interpret<B: Bus>(&mut self, ee: &mut Ee, bus: &mut B, interpreted: &mut u64) -> bool {
        let status = ee.cop0.status();
        loop {
            if ee.state[BUDGET] == 0 || !ee.step_self_contained(bus) {
                return false;
            }
            ee.state[BUDGET] -= 1;
            *interpreted += 1;
            // It may have stored to code.
            while let Some(line) = bus.take_written_code_line() {
                self.check_line(bus, line);
            }
            if ee.cop0.status() != status {
                return false;
            }
            if !ee.branch_pending {
                return true;
            }
        }
    }

    /// The page entry for virtual `pc`, compiling a block there if it was
    /// not looked at yet, and remembered in the lookup.
    ///
    /// In a [`Recompiler::tail`] nothing is compiled: the interpreter is
    /// stepping through the middle of a block that did not fit before a
    /// deadline, and deadlines fall on any instruction. Compiling there
    /// would, over time, give hot code a block at every instruction (each
    /// up to [`MAX_BLOCK`] long), filling the arena and forcing everything
    /// to be compiled again.
    #[inline(never)]
    fn find<B: Bus>(&mut self, ee: &mut Ee, bus: &mut B, pc: u32) -> u32 {
        if pc % 4 != 0 || self.arena.is_none() {
            return INTERPRET;
        }
        let Target::Physical(addr) = ee.translate(pc) else { return INTERPRET };
        let Some(page) = bus.code_page(addr) else { return INTERPRET };
        let word = addr as usize % CODE_PAGE_SIZE / 4;
        let mut entry = self.entries(page)[word];
        if entry == UNKNOWN && self.tail {
            // Not remembered: reached another way, it is compiled.
            return INTERPRET;
        }
        if entry == UNKNOWN {
            entry = self.compile(ee, bus, pc, addr);
            // Compiling may have emptied the cache (and this page).
            self.entries(page)[word] = entry;
        }
        self.lookup[(pc / 4) as usize % LOOKUP_SIZE] = Lookup { pc, entry };
        // Register jumps (`JR`, `JALR`) find the block in native code.
        if let Some(arena) = &mut self.arena {
            let block = entry.checked_sub(FIRST_BLOCK).map(|index| self.blocks[index as usize].id);
            arena.set_dispatch(u64::from(pc), block);
        }
        entry
    }

    /// Code line `line` was written: drops (and unlinks) the blocks over it
    /// whose code changed, so they are compiled again when reached, and
    /// keeps watching it if any are left.
    #[cold]
    #[inline(never)]
    fn check_line<B: Bus>(&mut self, bus: &mut B, line: usize) {
        let start = line * CODE_LINE_SIZE;
        let page = start / CODE_PAGE_SIZE;
        let Some(Some(entries)) = self.pages.get_mut(page) else { return };
        // Blocks over the line start at most MAX_BLOCK - 1 words before it.
        let first = start % CODE_PAGE_SIZE / 4;
        let end = first + CODE_LINE_SIZE / 4;
        let (mut kept, mut dropped) = (false, false);
        for word in first.saturating_sub(MAX_BLOCK - 1)..end {
            let Some(index) = entries[word].checked_sub(FIRST_BLOCK) else { continue };
            let block = &mut self.blocks[index as usize];
            if word + block.words.len() <= first {
                continue;
            }
            let addr = (page * CODE_PAGE_SIZE + 4 * word) as u32;
            let at = (addr..).step_by(4);
            if at.zip(&block.words).all(|(at, &word)| bus.read32(at) == word) {
                kept = true;
                continue;
            }
            entries[word] = UNKNOWN;
            dropped = true;
            if let Some(arena) = &mut self.arena {
                for exit in block.incoming.drain(..) {
                    arena.unlink(exit);
                }
            }
        }
        if dropped {
            // The lookup and the dispatch table may hold the dropped
            // blocks under any address.
            self.lookup.fill(Lookup::EMPTY);
            if let Some(arena) = &mut self.arena {
                arena.clear_dispatch();
            }
        }
        if kept {
            bus.watch_code_line(line);
        }
    }

    /// The entries of code page `page`.
    #[inline]
    fn entries(&mut self, page: usize) -> &mut [u32; PAGE_WORDS] {
        if page >= self.pages.len() {
            self.pages.resize_with(page + 1, || None);
        }
        self.pages[page].get_or_insert_with(|| Box::new([UNKNOWN; PAGE_WORDS]))
    }

    /// Compiles the block at virtual `pc` (physical `addr`) and returns
    /// its page entry.
    #[cold]
    #[inline(never)]
    fn compile<B: Bus>(&mut self, ee: &mut Ee, bus: &mut B, pc: u32, addr: u32) -> u32 {
        let Some(ram) = bus.ram().map(|ram| ram.len()) else { return INTERPRET };
        if !(ram.is_power_of_two() && (CODE_PAGE_SIZE..=MAX_RAM).contains(&ram)) {
            return INTERPRET;
        }
        // Code pages hold RAM or ROM, which read without side effects.
        let left = (CODE_PAGE_SIZE - addr as usize % CODE_PAGE_SIZE) / 4;
        let words: Vec<u32> =
            (0..left.min(MAX_BLOCK) as u32).map(|n| bus.read32(addr + 4 * n)).collect();
        let Some(lowered) = lower::block(&words, pc, ram) else { return INTERPRET };
        let layout = Layout { slots: STATE_SLOTS, memory: ram, second: crate::SCRATCHPAD_SIZE };
        let Some(arena) = &mut self.arena else { return INTERPRET };
        let id = match arena.add(&lowered.ops, layout) {
            Ok(id) => id,
            Err(ps2_jit::Error::Full) => {
                self.clear(ee);
                let Some(arena) = &mut self.arena else { return INTERPRET };
                match arena.add(&lowered.ops, layout) {
                    Ok(id) => id,
                    Err(_) => return INTERPRET,
                }
            }
            Err(_) => return INTERPRET,
        };
        let end = addr + 4 * lowered.len;
        for line in addr as usize / CODE_LINE_SIZE..(end as usize).div_ceil(CODE_LINE_SIZE) {
            if line < ram / CODE_LINE_SIZE {
                ee.state[CODE_LINES + line / 64] |= 1 << (line % 64);
            }
            bus.watch_code_line(line);
        }
        let words: Box<[u32]> = words[..lowered.len as usize].into();
        let idle = is_idle_loop(&words);
        self.blocks.push(Compiled { id, len: lowered.len, words, incoming: Vec::new(), idle });
        FIRST_BLOCK + (self.blocks.len() - 1) as u32
    }

    /// Drops every compiled block: for a host that changed code in RAM
    /// behind the bus (fast boot loading the game).
    pub fn flush(&mut self, ee: &mut Ee) {
        self.clear(ee);
    }

    /// Drops every block.
    fn clear(&mut self, ee: &mut Ee) {
        if let Some(arena) = &mut self.arena {
            arena.clear();
        }
        self.blocks.clear();
        self.pages.clear();
        self.lookup.fill(Lookup::EMPTY);
        self.clears += 1;
        ee.state[CODE_LINES..CODE_LINES + CODE_LINE_SLOTS].fill(0);
    }
}

impl Ee {
    /// Executes the next instruction, or the compiled blocks starting
    /// there while each fits before cycle `stop` (the host's next deadline)
    /// and the next COP0 event. The result is exactly that of stepping
    /// the same instructions with [`Ee::step`] while nothing else happens.
    pub fn step_compiled<B: Bus>(
        &mut self,
        bus: &mut B,
        recompiler: &mut Recompiler,
        stop: u64,
    ) -> Result<(), EeError> {
        // A due check that takes no interrupt changes nothing blocks see;
        // left to `step`, it would cost an interpreted instruction.
        let interrupted = self.cop0.settle();
        let stop = if interrupted { 0 } else { stop.min(self.cop0.next_event) };
        if !self.branch_pending && self.cop0.cycle < stop && recompiler.run(self, bus, stop) {
            return Ok(());
        }
        recompiler.stepped_to = self.pc.wrapping_add(4);
        self.step(bus)
    }
}

#[cfg(test)]
mod tests;
