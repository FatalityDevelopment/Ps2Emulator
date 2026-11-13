//! Recompiler: runs straight-line stretches of guest code as native code.
//!
//! A *block* starts at an instruction and runs up to (and including) the
//! delay slot of the first branch, stopping earlier before an instruction
//! it does not compile, at the end of the 4 KiB page or after
//! [`MAX_BLOCK`] instructions. [`lower`] decides what compiles: integer
//! arithmetic, branches and jumps, and loads and stores. Everything else
//! (coprocessors, HI/LO, MMI, traps, system calls) is left to the
//! interpreter, which stays the reference: a block must leave exactly the
//! state stepping its instructions would.
//!
//! Three rules keep that true:
//!
//! - **Memory.** Blocks access main RAM directly. An access anywhere else
//!   (scratchpad, I/O, the kernel window), a misaligned one, or a store to
//!   a page compiled code was built from leaves the block *before* the
//!   instruction (a side exit), and the interpreter performs it.
//! - **Time.** A block only starts when all of it fits before the next
//!   scheduler deadline and COP0 event (see [`Ee::step_compiled`]). Nothing
//!   a block executes can move either, so the interpreter's per-instruction
//!   checks would all have passed.
//! - **Code changes.** The bus counts writes to each code page
//!   ([`Bus::code_page`]). When a page's count moved since a block was
//!   last checked, the block's instructions are compared with memory and
//!   it is compiled again if they changed. Compiled stores never write a
//!   page blocks were built from (they exit instead), so every write that
//!   matters is counted.

mod lower;

use ps2_jit::{Arena, BlockId, Layout};

use crate::{
    Bus, Ee, EeError,
    cpu::{GPR_SLOTS, STATE_SLOTS},
    memory::Target,
};

/// Bytes per code page: the unit in which the bus counts writes.
pub const CODE_PAGE_SIZE: usize = 4096;
/// Instructions per code page.
const PAGE_WORDS: usize = CODE_PAGE_SIZE / 4;
/// Largest main RAM blocks can use: one bit per page in
/// [`CODE_PAGE_SLOTS`].
const MAX_RAM: usize = 32 << 20;
/// First slot of the bitmap of RAM pages that blocks were built from.
const CODE_PAGES: usize = GPR_SLOTS;
/// Slots of that bitmap.
const CODE_PAGE_SLOTS: usize = MAX_RAM / CODE_PAGE_SIZE / 64;
/// Slot holding whether the branch of the block is taken (non-zero),
/// kept across its delay slot.
const BRANCH_TAKEN: usize = CODE_PAGES + CODE_PAGE_SLOTS;
/// Slot holding the branch target, kept across the delay slot.
const BRANCH_TARGET: usize = BRANCH_TAKEN + 1;
/// Slots of [`Ee`] state after the GPRs that blocks use.
pub(crate) const EXTRA_SLOTS: usize = CODE_PAGE_SLOTS + 2;
/// Longest block, in instructions.
const MAX_BLOCK: usize = 64;
/// Native code kept before every block is dropped to make room.
const ARENA_SIZE: usize = 32 << 20;

/// A block's result: the address to continue at in bits 0-31 and the
/// instructions executed in bits 32-47.
const COUNT_SHIFT: u32 = 32;
/// Set in a block's result when the next instruction is a delay slot: the
/// address in bits 0-31 is then the branch target and the slot is the
/// instruction after the last one executed.
const DELAY_SLOT: u64 = 1 << 48;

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
    blocks: Vec<Compiled>,
    /// Instructions executed by blocks.
    executed: u64,
}

#[derive(Debug)]
struct Compiled {
    id: BlockId,
    /// Most instructions the block executes.
    len: u32,
    /// Physical address of the first instruction.
    addr: u32,
    /// The write count of its page when the block was last checked.
    writes: u32,
    /// The instructions it was compiled from.
    words: Box<[u32]>,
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
        Self { arena: Arena::new(bytes).ok(), pages: Vec::new(), blocks: Vec::new(), executed: 0 }
    }

    /// A cache that never compiles: everything is interpreted.
    pub fn disabled() -> Self {
        Self { arena: None, pages: Vec::new(), blocks: Vec::new(), executed: 0 }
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

    /// Runs the block at the EE's `pc` if there is one and it ends by
    /// cycle `stop`. Returns whether anything was executed.
    fn run<B: Bus>(&mut self, ee: &mut Ee, bus: &mut B, stop: u64) -> bool {
        let pc = ee.pc;
        if pc % 4 != 0 || self.arena.is_none() {
            return false;
        }
        let Target::Physical(addr) = ee.translate(pc) else { return false };
        let Some((page, writes)) = bus.code_page(addr) else { return false };
        let word = addr as usize % CODE_PAGE_SIZE / 4;
        let mut entry = self.entries(page)[word];
        if let Some(index) = entry.checked_sub(FIRST_BLOCK) {
            let block = &mut self.blocks[index as usize];
            if block.writes != writes {
                // Something wrote to the page: is the code still the same?
                let same = (block.addr..).step_by(4).zip(&block.words);
                if same.into_iter().all(|(at, &word)| bus.read32(at) == word) {
                    block.writes = writes;
                } else {
                    entry = UNKNOWN;
                }
            }
        }
        if entry == UNKNOWN {
            entry = self.compile(ee, bus, pc, addr, page, writes);
            // Compiling may have emptied the cache (and this page).
            self.entries(page)[word] = entry;
        }
        let Some(block) = entry.checked_sub(FIRST_BLOCK).map(|n| &self.blocks[n as usize]) else {
            return false;
        };
        if ee.cop0.cycle + u64::from(block.len) > stop {
            return false;
        }
        let id = block.id;
        let (Some(arena), Some(ram)) = (&self.arena, bus.ram()) else { return false };
        let result = arena.run(id, &mut ee.state[..], ram);

        let executed = (result >> COUNT_SHIFT) as u16;
        let address = result as u32;
        if result & DELAY_SLOT != 0 {
            ee.pc = pc.wrapping_add(4 * u32::from(executed));
            ee.next_pc = address;
            ee.branch_pending = true;
        } else {
            ee.pc = address;
            ee.next_pc = address.wrapping_add(4);
        }
        ee.cop0.cycle += u64::from(executed);
        self.executed += u64::from(executed);
        executed != 0
    }

    /// The entries of code page `page`.
    #[inline]
    fn entries(&mut self, page: usize) -> &mut [u32; PAGE_WORDS] {
        if page >= self.pages.len() {
            self.pages.resize_with(page + 1, || None);
        }
        self.pages[page].get_or_insert_with(|| Box::new([UNKNOWN; PAGE_WORDS]))
    }

    /// Compiles the block at virtual `pc` (physical `addr`, in code page
    /// `page`, written `writes` times) and returns its page entry.
    #[cold]
    #[inline(never)]
    fn compile<B: Bus>(
        &mut self,
        ee: &mut Ee,
        bus: &mut B,
        pc: u32,
        addr: u32,
        page: usize,
        writes: u32,
    ) -> u32 {
        let Some(ram) = bus.ram().map(|ram| ram.len()) else { return INTERPRET };
        if !(ram.is_power_of_two() && (CODE_PAGE_SIZE..=MAX_RAM).contains(&ram)) {
            return INTERPRET;
        }
        // Code pages hold RAM or ROM, which read without side effects.
        let left = (CODE_PAGE_SIZE - addr as usize % CODE_PAGE_SIZE) / 4;
        let words: Vec<u32> =
            (0..left.min(MAX_BLOCK) as u32).map(|n| bus.read32(addr + 4 * n)).collect();
        let Some(lowered) = lower::block(&words, pc, ram) else { return INTERPRET };
        let layout = Layout { slots: STATE_SLOTS, memory: ram };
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
        if page < ram / CODE_PAGE_SIZE {
            mark_code_page(ee, page);
        }
        let words = words[..lowered.len as usize].into();
        self.blocks.push(Compiled { id, len: lowered.len, addr, writes, words });
        FIRST_BLOCK + (self.blocks.len() - 1) as u32
    }

    /// Drops every block.
    fn clear(&mut self, ee: &mut Ee) {
        if let Some(arena) = &mut self.arena {
            arena.clear();
        }
        self.blocks.clear();
        self.pages.clear();
        ee.state[CODE_PAGES..CODE_PAGES + CODE_PAGE_SLOTS].fill(0);
    }
}

/// Marks RAM page `page` in the bitmap compiled stores check.
fn mark_code_page(ee: &mut Ee, page: usize) {
    if page < MAX_RAM / CODE_PAGE_SIZE {
        ee.state[CODE_PAGES + page / 64] |= 1 << (page % 64);
    }
}

impl Ee {
    /// Executes the next instruction, or the compiled block starting there
    /// when all of it fits before cycle `stop` (the host's next deadline)
    /// and the next COP0 event. The result is exactly that of stepping
    /// the same instructions with [`Ee::step`] while nothing else happens.
    pub fn step_compiled<B: Bus>(
        &mut self,
        bus: &mut B,
        recompiler: &mut Recompiler,
        stop: u64,
    ) -> Result<(), EeError> {
        let stop = stop.min(self.cop0.next_event);
        if !self.branch_pending && self.cop0.cycle < stop && recompiler.run(self, bus, stop) {
            return Ok(());
        }
        self.step(bus)
    }
}

#[cfg(test)]
mod tests;
