//! Native code for blocks (recompiler stage 3).
//!
//! A block whose pairs are all supported ([`supported`]) is compiled to
//! `ps2_jit` operations that do, pair by pair, exactly what
//! [`Vu::execute`](super::Vu) does with the block's timing decisions
//! ([`PairTiming`]): write back the flags, `Q` and `P` that are due, compute
//! the upper result, run the lower operation, commit the upper result and
//! put the pair into the pipelines.
//!
//! The code works on a state of `u64` slots ([`slot`]) and the unit's data
//! memory. While native code runs, the unit's registers and the values in
//! flight live in the slots: [`Native::enter`] copies them in, and
//! [`Native::leave`] copies them back before anything else looks at the
//! unit. The pipeline's *shape* (what is in flight and when it is due) never
//! lives in slots: it depends only on the instructions, so each exit of a
//! block keeps the pipeline the compiler's simulation ended with there, and
//! leaving rebuilds the pipeline from it with the values from the slots.
//!
//! The FMAC pipeline's four entries are kept oldest first from ring slot 0
//! on entry and exit; inside a block the compiler tracks where each entry
//! is.
//!
//! Inside a block some slots may lag behind, as long as the compiler knows
//! how to bring them up to date before anything reads them, and every exit
//! does: operands the block computed itself are not clamped again
//! (`Builder::clean`); an FMAC result's status bits are not computed, as
//! they follow from its MAC flags; and the status register takes retiring
//! results' flags as an OR of their MAC flags, its Z/S/U/O and sticky bits
//! worked out once when read (`Builder::status_lazy`).
//!
//! Not supported (their blocks keep running through the interpreter's
//! handlers): the EFU's operations, whose transcendental functions come
//! from the host's maths library, and the random number operations.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use ps2_jit::{Arena, BlockId, LaneShiftKind, Lanes, Layout, LinkId, Op, Region, Temp, Vector};

use std::collections::HashMap;

use super::pipeline::{OpInfo, PairTiming, Pipe, Pipeline, TimingKey};
use super::{Decoded, Vu, field_mask};
use crate::VuMemory;

/// State slots of native code.
pub(super) mod slot {
    /// `VF0`..`VF31`, two slots each (x, y in the first).
    pub(crate) const VF: usize = 0;
    pub(crate) const ACC: usize = 64;
    /// `VI0`..`VI15`, one slot each.
    pub(crate) const VI: usize = 66;
    pub(crate) const Q: usize = 82;
    pub(crate) const P: usize = 83;
    pub(crate) const I: usize = 84;
    pub(crate) const MAC: usize = 85;
    pub(crate) const STATUS: usize = 86;
    pub(crate) const CLIP: usize = 87;
    pub(crate) const TOP: usize = 88;
    pub(crate) const ITOP: usize = 89;
    /// The pipeline's cycle.
    pub(crate) const CYCLE: usize = 90;
    pub(crate) const PENDING_MAC: usize = 91;
    pub(crate) const PENDING_STATUS: usize = 92;
    pub(crate) const PENDING_CLIP: usize = 93;
    pub(crate) const PENDING_Q: usize = 94;
    pub(crate) const PENDING_P: usize = 95;
    /// The FMAC pipeline's entries.
    const RING: usize = 96;
    /// Slots per entry, and their order.
    pub(crate) const RING_ENTRY: usize = 5;
    pub(crate) const RING_MAC: usize = 0;
    pub(crate) const RING_STATUS: usize = 1;
    pub(crate) const RING_CLIP: usize = 2;
    pub(crate) const RING_WRITES_CLIP: usize = 3;
    pub(crate) const RING_WRITES_STATUS: usize = 4;
    pub(crate) const FDIV_VALUE: usize = RING + 4 * RING_ENTRY;
    pub(crate) const FDIV_STATUS: usize = FDIV_VALUE + 1;
    pub(crate) const EFU_VALUE: usize = FDIV_VALUE + 2;
    /// The VI register a branch still sees the old value of
    /// ([`NO_REGISTER`] for none), that value, and the cycles left.
    pub(crate) const BACKUP_REGISTER: usize = FDIV_VALUE + 3;
    pub(crate) const BACKUP_VALUE: usize = FDIV_VALUE + 4;
    pub(crate) const BACKUP_CYCLES: usize = FDIV_VALUE + 5;
    /// Matches no VI register.
    pub(crate) const NO_REGISTER: u64 = 16;
    /// Where the program goes on after a block ending in a branch.
    pub(crate) const NEXT_PC: usize = FDIV_VALUE + 6;
    /// `XGKICK` addresses plus one (zero: none): delivered at the exit,
    /// and issued by the last pair, to be delivered after the next one.
    pub(crate) const KICK_OUT: usize = FDIV_VALUE + 7;
    pub(crate) const KICK_PENDING: usize = FDIV_VALUE + 8;
    /// An upper result's MAC flags, committed after the lower operation.
    pub(super) const UPPER_MAC: usize = FDIV_VALUE + 9;
    // (FDIV_VALUE + 10 is free: an upper result's status follows from its
    // MAC flags.)
    pub(super) const UPPER_CLIP: usize = FDIV_VALUE + 11;
    /// A branch's target, kept across its delay slot.
    pub(super) const TARGET: usize = FDIV_VALUE + 12;
    /// Room to put the FMAC entries back in order.
    pub(super) const SPARE_RING: usize = FDIV_VALUE + 13;
    /// Pairs blocks may still run: each takes its length on entry (or
    /// returns at once if it does not fit) and gives back what an early
    /// exit leaves unrun.
    pub(crate) const BUDGET: usize = SPARE_RING + 4 * RING_ENTRY;
    /// The exit native code last left a block through: `(block << 8 |
    /// exit) + 1`, zero before any.
    pub(crate) const LAST_EXIT: usize = BUDGET + 1;
    /// The MAC flags of the FMAC results retired since the status went
    /// lazy (`Builder::status_lazy`), ORed together.
    pub(super) const STICKY_MAC: usize = LAST_EXIT + 1;
    pub(crate) const COUNT: usize = STICKY_MAC + 1;

    /// First slot of FMAC entry `n`.
    pub(crate) const fn ring(n: usize) -> usize {
        RING + n * RING_ENTRY
    }
}

/// Timing keys [`Native::dispatch_key`] numbers: the number goes above
/// the program counter in a dispatch key below 2^32 (higher keys would
/// read as a link exit's when a dispatch misses and returns its key).
const MAX_TIMINGS: u32 = 1 << 18;
/// Bits of a micro memory byte address (16 KiB at most).
const PC_BITS: u32 = 14;

/// Native code kept per unit before all of it is dropped.
const ARENA_SIZE: usize = 8 << 20;

/// Distinguishes arenas, so a block never runs code from another unit's
/// arena (or one that was emptied) after the unit is cloned.
static ARENAS: AtomicU64 = AtomicU64::new(1);

/// A unit's native code and the slots it runs on.
pub(super) struct Native {
    /// `None` until a block compiles (and after, without a backend).
    arena: Option<Arena>,
    /// Mapping an arena failed: never try again.
    no_backend: bool,
    /// Bytes of native code the arena keeps ([`ARENA_SIZE`]).
    arena_size: usize,
    /// Names the arena's current contents.
    generation: u64,
    pub(super) state: Box<[u64; slot::COUNT]>,
    /// The pipeline shape native code left, while its state is in the
    /// slots rather than the unit.
    live: Option<Arc<Pipeline>>,
    /// Exits linked to other blocks, and the micro memory generation they
    /// were linked in: a successor reached through a link is not checked
    /// against micro memory, so every link goes when it changes.
    linked: Vec<LinkId>,
    linked_generation: u64,
    /// Numbers for the timing keys blocks were compiled for, so a jump to
    /// a register can find the block for its target and the pipeline it
    /// leaves in the arena's dispatch table ([`Native::dispatch_key`]).
    timings: HashMap<TimingKey, u32>,
}

/// What [`Native::run`] did.
pub(super) struct Ran {
    /// Pairs executed, by the block entered and those it linked to.
    pub(super) pairs: u64,
    /// The block (index in `Blocks`) and exit native code left through.
    pub(super) last: (usize, usize),
    /// The unlinked exit it left through, to link to the block run next.
    pub(super) link: Option<LinkId>,
}

impl Default for Native {
    /// No arena yet: it is mapped when the first block compiles.
    fn default() -> Self {
        Self {
            arena: None,
            no_backend: false,
            arena_size: ARENA_SIZE,
            generation: ARENAS.fetch_add(1, Ordering::Relaxed),
            state: Box::new([0; slot::COUNT]),
            live: None,
            linked: Vec::new(),
            linked_generation: 0,
            timings: HashMap::new(),
        }
    }
}

impl Clone for Native {
    /// A clone starts without native code: its blocks compile again.
    fn clone(&self) -> Self {
        let mut native = Self::default();
        native.state.copy_from_slice(&self.state[..]);
        native.live = self.live.clone();
        native
    }
}

impl std::fmt::Debug for Native {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let used = self.arena.as_ref().map_or(0, Arena::used);
        write!(f, "Native({used} bytes, live: {})", self.live.is_some())
    }
}

/// A block's native code, or why it has none.
#[derive(Debug, Clone, Default)]
pub(super) enum Code {
    /// Not compiled yet.
    #[default]
    Untried,
    /// A pair is not supported, or the block ends in a way blocks do not.
    Unsupported,
    Compiled(Compiled),
}

impl Code {
    /// The block's exits, if it is compiled.
    pub(super) fn exits(&self) -> Option<&Arc<[Exit]>> {
        match self {
            Self::Compiled(compiled) => Some(&compiled.exits),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub(super) struct Compiled {
    id: BlockId,
    /// The [`Native::generation`] it was compiled in.
    generation: u64,
    exits: Arc<[Exit]>,
}

/// Where native code can leave a block.
#[derive(Debug)]
pub(super) struct Exit {
    /// Pairs executed.
    pub(super) pairs: usize,
    /// The program counter after them, if the code does not set it
    /// ([`slot::NEXT_PC`]).
    next_pc: Option<u32>,
    /// The last pair executed has the E bit: the next one ends the program.
    pub(super) ending: bool,
    /// The last pair executed is a branch (its target is in
    /// [`slot::TARGET`]): its delay slot runs next.
    pub(super) branch_pending: bool,
    /// The last pair executed ends the program.
    pub(super) ends_program: bool,
    /// The pipeline's shape after them.
    shape: Arc<Pipeline>,
}

impl Native {
    /// No arena yet, and one of `bytes` once a block compiles: a small one
    /// fills (and empties) after a few blocks.
    #[cfg(test)]
    pub(super) fn with_arena_size(bytes: usize) -> Self {
        Self { arena_size: bytes, ..Self::default() }
    }

    /// The unit's pipeline: as native code left it while the unit's
    /// registers are in the slots (its shape is what timing depends on),
    /// else `pipeline`, the unit's own.
    pub(super) fn pipeline<'a>(&'a self, pipeline: &'a Pipeline) -> &'a Pipeline {
        self.live.as_deref().unwrap_or(pipeline)
    }

    /// Copies the unit into the slots (unless they hold it already).
    pub(super) fn enter(&mut self, vu: &Vu) {
        if self.live.is_some() {
            return;
        }
        let state = &mut self.state;
        for (r, vf) in vu.vf.iter().enumerate() {
            state[slot::VF + 2 * r] = pack(vf[0], vf[1]);
            state[slot::VF + 2 * r + 1] = pack(vf[2], vf[3]);
        }
        state[slot::ACC] = pack(vu.acc[0], vu.acc[1]);
        state[slot::ACC + 1] = pack(vu.acc[2], vu.acc[3]);
        for (r, &vi) in vu.vi.iter().enumerate() {
            state[slot::VI + r] = u64::from(vi);
        }
        state[slot::Q] = u64::from(vu.q);
        state[slot::P] = u64::from(vu.p);
        state[slot::I] = u64::from(vu.i);
        state[slot::MAC] = u64::from(vu.mac);
        state[slot::STATUS] = u64::from(vu.status);
        state[slot::CLIP] = u64::from(vu.clip);
        state[slot::TOP] = u64::from(vu.top);
        state[slot::ITOP] = u64::from(vu.itop);
        state[slot::KICK_OUT] = 0;
        state[slot::KICK_PENDING] = 0;
        vu.pipeline.to_slots(&mut state[..]);
        self.live = Some(Arc::new(vu.pipeline.clone()));
    }

    /// Copies the slots back into the unit, if they hold it.
    pub(super) fn leave(&mut self, vu: &mut Vu) {
        let Some(shape) = self.live.take() else { return };
        let state = &self.state;
        for (r, vf) in vu.vf.iter_mut().enumerate() {
            *vf = unpack(state[slot::VF + 2 * r], state[slot::VF + 2 * r + 1]);
        }
        vu.acc = unpack(state[slot::ACC], state[slot::ACC + 1]);
        for (r, vi) in vu.vi.iter_mut().enumerate() {
            *vi = state[slot::VI + r] as u16;
        }
        vu.q = state[slot::Q] as u32;
        vu.p = state[slot::P] as u32;
        vu.i = state[slot::I] as u32;
        vu.mac = state[slot::MAC] as u16;
        vu.status = state[slot::STATUS] as u16;
        vu.clip = state[slot::CLIP] as u32;
        vu.pipeline = Pipeline::from_slots(&shape, &state[..]);
    }

    /// Drops every link (and the dispatch table) if micro memory changed
    /// since they were made.
    pub(super) fn check_links(&mut self, generation: u64) {
        if generation != self.linked_generation {
            self.drop_links();
            self.linked_generation = generation;
        }
    }

    /// Drops every link and the dispatch table: the blocks they lead to
    /// may be stale, or their indices void ([`Blocks`](super::block)
    /// emptied its list).
    pub(super) fn drop_links(&mut self) {
        if let Some(arena) = &mut self.arena {
            for link in self.linked.drain(..) {
                arena.unlink(link);
            }
            arena.clear_dispatch();
        }
    }

    /// The dispatch table key of the block at byte address `pc` entered
    /// with a pipeline of timing `key` (numbering the key if it is new),
    /// or `None` if there are too many keys to number: the number above
    /// the address, and mixed into the address bits the table's index
    /// takes, so blocks at one address with different timings rarely
    /// share an entry.
    fn dispatch_key(timings: &mut HashMap<TimingKey, u32>, pc: u32, key: TimingKey) -> Option<u64> {
        let number = Self::timing_number(timings, key)?;
        (pc < 1 << PC_BITS).then(|| dispatch_bits(number) ^ u64::from(pc))
    }

    /// The number of timing `key` (numbering it if it is new), or `None`
    /// if there are too many to number.
    fn timing_number(timings: &mut HashMap<TimingKey, u32>, key: TimingKey) -> Option<u32> {
        let next = timings.len() as u32;
        let number = *timings.entry(key).or_insert(next);
        (number < MAX_TIMINGS).then_some(number)
    }

    /// Runs block `code` (block `index` of `Blocks`, compiling it first if
    /// needed) and the blocks it links to, with up to `budget` pairs (at
    /// least the block's length): the unit's registers move into the slots
    /// if they are not there. `link`, the exit the previous native run left
    /// through unlinked, is linked to it first. Returns `None` if the block
    /// has no native code (the unit is then as it was).
    #[allow(clippy::too_many_arguments)]
    pub(super) fn run(
        &mut self,
        code: &mut Code,
        pairs: &[(Decoded, PairTiming)],
        pc: u32,
        index: usize,
        vu: &Vu,
        memory: &mut VuMemory,
        budget: u64,
        link: Option<LinkId>,
    ) -> Option<Ran> {
        // `link` is of the arena's contents of now: compiling may empty it.
        let generation = self.generation;
        let fresh = matches!(code, Code::Compiled(c) if c.generation == self.generation);
        if !fresh {
            if matches!(code, Code::Unsupported) {
                return None;
            }
            // The block was compiled for the key of the pipeline the unit
            // has now: the simulation starts from it.
            let pipeline = self.pipeline(&vu.pipeline).clone();
            *code = self.compile(pairs, pc, index, &pipeline, memory.data.len());
        }
        let Code::Compiled(compiled) = code else { return None };
        if self.live.is_none() {
            self.enter(vu);
        }
        let arena = self.arena.as_mut()?;
        // A link from before the arena was emptied is stale, and so is a
        // block from before then, which is compiled again above.
        if let Some(link) = link.filter(|_| self.generation == generation) {
            arena.link(link, compiled.id);
            self.linked.push(link);
        }
        self.state[slot::BUDGET] = budget;
        self.state[slot::LAST_EXIT] = 0;
        let result = arena.run(compiled.id, &mut self.state[..], &mut memory.data, &mut []);
        let last = self.state[slot::LAST_EXIT].checked_sub(1).expect("the block fits its budget");
        Some(Ran {
            pairs: budget - self.state[slot::BUDGET],
            last: ((last >> 8) as usize, (last & 0xff) as usize),
            link: arena.returned_link(result),
        })
    }

    /// Ends a native run that left through `exit`: the pipeline's shape
    /// is the one the exit leaves.
    pub(super) fn left_through(&mut self, exit: &Exit) {
        self.live = Some(Arc::clone(&exit.shape));
    }

    /// The pairs a block can run natively need these flags clear: no kick
    /// or branch pending and no program ending.
    pub(super) fn can_enter(vu: &Vu) -> bool {
        vu.kick.is_none() && vu.delayed_branch.is_none() && !vu.ending
    }

    /// Takes the kicks native code left: the one to deliver now and the one
    /// still pending (delivered after the next pair).
    pub(super) fn take_kicks(&mut self) -> (Option<u32>, Option<u32>) {
        let take = |slot: &mut u64| std::mem::take(slot).checked_sub(1).map(|a| a as u32);
        let out = take(&mut self.state[slot::KICK_OUT]);
        let pending = take(&mut self.state[slot::KICK_PENDING]);
        (out, pending)
    }

    /// Where the program goes on after exit `exit`, and the branch target
    /// pending if it left right after a branch.
    pub(super) fn next_pc(&self, exit: &Exit) -> (u32, Option<u32>) {
        let pc = exit.next_pc.unwrap_or(self.state[slot::NEXT_PC] as u32);
        (pc, exit.branch_pending.then_some(self.state[slot::TARGET] as u32))
    }

    /// Compiles a block, emptying the arena first if it is full.
    fn compile(
        &mut self,
        pairs: &[(Decoded, PairTiming)],
        pc: u32,
        index: usize,
        pipeline: &Pipeline,
        data: usize,
    ) -> Code {
        let dispatch =
            pipeline.key().and_then(|key| Self::dispatch_key(&mut self.timings, pc, key));
        let Some((ops, exits)) = lower(pairs, pc, index, pipeline, &mut self.timings) else {
            if let (Some(arena), Some(dispatch)) = (&mut self.arena, dispatch) {
                arena.set_dispatch(dispatch, None);
            }
            return Code::Unsupported;
        };
        if self.arena.is_none() && !self.no_backend {
            self.arena = Arena::new(self.arena_size).ok();
            self.no_backend = self.arena.is_none();
        }
        let Some(arena) = &mut self.arena else { return Code::Unsupported };
        let layout = Layout { slots: slot::COUNT, memory: data, second: 0 };
        let id = match arena.add(&ops, layout) {
            Ok(id) => id,
            Err(ps2_jit::Error::Full) => {
                arena.clear();
                // Their ids are void with the arena's contents.
                self.linked.clear();
                self.generation = ARENAS.fetch_add(1, Ordering::Relaxed);
                match arena.add(&ops, layout) {
                    Ok(id) => id,
                    Err(_) => return Code::Unsupported,
                }
            }
            Err(_) => return Code::Unsupported,
        };
        // Jumps to a register find it.
        if let Some(dispatch) = dispatch {
            arena.set_dispatch(dispatch, Some(id));
        }
        Code::Compiled(Compiled { id, generation: self.generation, exits: exits.into() })
    }
}

/// What a dispatch key adds to a byte address for timing number `number`
/// ([`Native::dispatch_key`]): the number above the address bits, and its
/// low bits over the address's (whose low three are always clear).
fn dispatch_bits(number: u32) -> u64 {
    let number = u64::from(number);
    number << PC_BITS | (number << 3 & ((1 << PC_BITS) - 1))
}

fn pack(low: u32, high: u32) -> u64 {
    u64::from(low) | u64::from(high) << 32
}

fn unpack(low: u64, high: u64) -> [u32; 4] {
    [low as u32, (low >> 32) as u32, high as u32, (high >> 32) as u32]
}

/// Whether native code does what `decoded` does.
fn supported(decoded: &Decoded) -> bool {
    if !decoded.runs_lower {
        return true;
    }
    let op = decoded.lower_word;
    match op >> 25 {
        0x40 if op & 0x3c == 0x3c => {
            let function = ((op >> 4) & 0x7c) | (op & 3);
            // RNEXT, RGET, RINIT, RXOR and the EFU's operations (not WAITP).
            !matches!(function, 0x40..=0x43 | 0x70..=0x7a | 0x7c..=0x7e)
        }
        _ => true,
    }
}

// Temporaries.
const A: Temp = Temp(0);
const B: Temp = Temp(1);
const C: Temp = Temp(2);
const D: Temp = Temp(3);
const E: Temp = Temp(4);
const F: Temp = Temp(5);

// Vectors: scratch, the upper result and three constants.
const V0: Vector = Vector(0);
const V1: Vector = Vector(1);
const V2: Vector = Vector(2);
const V3: Vector = Vector(3);
const V4: Vector = Vector(4);
const FS: Vector = Vector(5);
const SECOND: Vector = Vector(6);
const ACC: Vector = Vector(7);
const WORK: Vector = Vector(8);
const LOWER: Vector = Vector(9);
const RESULT: Vector = Vector(10);
const MAX: Vector = Vector(11);
const SIGN: Vector = Vector(12);
const EXPONENT: Vector = Vector(13);

/// The lanes (lane 0 = x) a field mask (x = bit 3) selects.
fn lanes(mask: u8) -> u8 {
    ((mask >> 3) & 1) | ((mask >> 1) & 2) | ((mask << 1) & 4) | ((mask << 3) & 8)
}

/// `vf[register]` lane `field`: its slot and whether it is the high half.
fn field_slot(register: usize, field: usize) -> (usize, bool) {
    (slot::VF + 2 * register + field / 2, field % 2 == 1)
}

/// What the compiler knows of an FMAC pipeline entry.
#[derive(Clone, Copy)]
enum Entry {
    /// Entered before the block: its clip/status bits are in its slots.
    Before,
    /// Entered by a pair of the block.
    Known {
        writes_clip: bool,
        writes_status: bool,
        /// Its status's Z/S/U/O bits are those of its MAC flags
        /// (`Builder::pending_consistent` when it entered).
        consistent: bool,
        /// Its status slot is not written: the status is its MAC flags'
        /// Z/S/U/O bits (`Builder::pending_lazy` when it entered).
        lazy: bool,
    },
}

struct Builder {
    ops: Vec<Op>,
    labels: u16,
    /// The FMAC pipeline: entries by ring slot, its oldest, and its length.
    ring: [Entry; 4],
    head: usize,
    len: usize,
    /// Cycles pairs took that are not in the cycle slot yet: only exits
    /// read it.
    cycles_due: u64,
    /// Cycles not yet taken off the VI backup's (saturating, so taking
    /// them off together is the same): only VI writes and branches read
    /// it.
    backup_due: u64,
    /// Per VF register and the accumulator ([`CLEAN_ACC`]), the lanes
    /// (lane 0 = x) known to hold a value the VU reads as it is: no
    /// exponent of 0 with a mantissa, no exponent of 255 but in the largest
    /// magnitude ([`Builder::clamp`] leaves them alone). Nothing is known
    /// on entry; results the block computes are, so operands it computed
    /// itself need no clamp.
    clean: [u8; 33],
    /// The status slot is behind: the status is the slot with its Z/S/U/O
    /// bits those of the MAC slot, and the sticky ones also those of
    /// [`slot::STICKY_MAC`] ([`Builder::settle_status`]). FMAC results
    /// retire into it cheaply while nothing reads the status.
    status_lazy: bool,
    /// The pending status slot is behind: the pending status is the
    /// Z/S/U/O bits of the pending MAC flags, nothing else
    /// ([`Builder::settle_pending`]).
    pending_lazy: bool,
    /// The pending status's Z/S/U/O bits are those of the pending MAC
    /// flags: an upper operation set both in this block. (On entry they
    /// come from wherever the unit's did.)
    pending_consistent: bool,
}

/// The accumulator's entry in [`Builder::clean`].
const CLEAN_ACC: usize = 32;
/// All four lanes.
const ALL_LANES: u8 = 0xf;

/// Lowers block `index` (of `Blocks`), entered with `pipeline`, to native
/// code and its exits.
///
/// An exit after which the next block can run at once (the block ended
/// normally: no kick pending or handed over, no branch pending, no E bit)
/// is a link exit ([`Op::Link`], one per possible successor), which
/// [`Native::run`] links to the block run after it. The successor checks
/// the budget on entry, so a chain stops where the interpreter's loop
/// would.
fn lower(
    pairs: &[(Decoded, PairTiming)],
    pc: u32,
    index: usize,
    pipeline: &Pipeline,
    timings: &mut HashMap<TimingKey, u32>,
) -> Option<(Vec<Op>, Vec<Exit>)> {
    let last = pairs.last()?;
    if !pairs.iter().all(|(decoded, _)| supported(decoded)) || last.0.branches() {
        // (A branch whose delay slot is outside the block leaves it with
        // a branch pending, which blocks do not.)
        return None;
    }
    let mut b = Builder {
        ops: Vec::new(),
        labels: 0,
        ring: [Entry::Before; 4],
        head: 0,
        len: 0,
        cycles_due: 0,
        backup_due: 0,
        clean: [0; 33],
        status_lazy: false,
        pending_lazy: false,
        pending_consistent: false,
    };
    b.len = pipeline.fmac_len();
    let mut simulation = pipeline.clone();
    let mut exits = Vec::new();
    // Taking the budget: return at once if the block does not fit.
    let fits = b.label();
    let length = pairs.len() as u64;
    b.ops.extend([
        Op::Load(A, slot::BUDGET),
        Op::Const(B, length),
        Op::Move(C, A),
        Op::SetLessUnsigned(C, B),
        Op::JumpIfZero(C, fits),
        Op::Const(A, 0),
        Op::Return(A),
        Op::Label(fits),
        Op::Sub(A, B),
        Op::Store(slot::BUDGET, A),
    ]);
    // Constants.
    b.splat(EXPONENT, 0x7f80_0000);
    b.splat(SIGN, 0x8000_0000);
    b.splat(MAX, crate::float::MAX);
    let mut kicked = false;
    let mut ending = false;
    let mut branch = false;
    // The static target of the last pair's branch, if it has one.
    let mut target = None;
    for (n, (decoded, timing)) in pairs.iter().enumerate() {
        let at = pc + 8 * n as u32;
        let last = ending;
        // The kick issued by the previous pair goes out after this one.
        let delivers = kicked;
        if delivers {
            b.copy(slot::KICK_PENDING, slot::KICK_OUT);
            b.constant_to(slot::KICK_PENDING, 0);
        }
        b.pair(decoded, timing, at);
        let replayed =
            simulation.schedule(decoded.reads, decoded.writes, &decoded.upper, &decoded.lower);
        debug_assert_eq!(replayed, *timing, "native timing at {at:#x}");
        kicked = decoded.runs_lower
            && decoded.lower_word >> 25 == 0x40
            && special(decoded) == Some(0x6c);
        let delay_slot = branch;
        let branch_target = target;
        branch = decoded.runs_lower && decoded.branches();
        target = branch.then(|| static_target(decoded.lower_word, at)).flatten();
        ending = decoded.ends;
        let end = n + 1 == pairs.len();
        if delivers || last || end {
            // Leave: the kick goes out now, or the program ends, or the
            // block does.
            let next_pc = if delay_slot { None } else { Some(at + 8) };
            b.settle_cycles();
            b.settle_backup();
            b.settle_flags();
            b.normalize_ring();
            if n + 1 < pairs.len() {
                // Pairs taken from the budget that did not run.
                let unrun = (pairs.len() - n - 1) as u64;
                b.ops.extend([Op::Load(A, slot::BUDGET), Op::Const(B, unrun), Op::Add(A, B)]);
                b.ops.push(Op::Store(slot::BUDGET, A));
            }
            exits.push(Exit {
                pairs: n + 1,
                next_pc,
                ending,
                branch_pending: branch,
                ends_program: last,
                shape: Arc::new(simulation.clone()),
            });
            let id = (((index as u64) << 8) | (exits.len() as u64 - 1)) + 1;
            b.constant_to(slot::LAST_EXIT, id);
            if !(delivers || last || branch || ending) {
                // On to the next block, unless a kick is pending.
                let leave = b.label();
                b.ops.extend([Op::Load(A, slot::KICK_PENDING), Op::JumpIfNotZero(A, leave)]);
                match (next_pc, branch_target) {
                    (Some(next), _) => b.ops.push(Op::Link(next)),
                    (None, Some(taken)) => {
                        // After a branch's delay slot: taken or not.
                        let other = b.label();
                        b.ops.extend([
                            Op::Load(A, slot::NEXT_PC),
                            Op::Const(B, u64::from(taken)),
                            Op::Xor(A, B),
                            Op::JumpIfNotZero(A, other),
                            Op::Link(taken),
                            Op::Label(other),
                            Op::Link(at + 8),
                        ]);
                    }
                    // A jump to a register: the block for its target and
                    // the pipeline left here, if the dispatch table has
                    // it (else this returns with the key, no link).
                    (None, None) => {
                        if let Some(number) =
                            simulation.key().and_then(|key| Native::timing_number(timings, key))
                        {
                            // (Micro memory sizes divide 2^PC_BITS: the
                            // interpreter wraps the target the same way.)
                            b.ops.extend([
                                Op::Load(A, slot::NEXT_PC),
                                Op::Const(B, (1 << PC_BITS) - 1),
                                Op::And(A, B),
                                Op::Const(B, dispatch_bits(number)),
                                Op::Xor(A, B),
                                Op::Dispatch(A),
                            ]);
                        }
                    }
                }
                b.ops.push(Op::Label(leave));
            }
            b.ops.extend([Op::Const(A, 0), Op::Return(A)]);
            if last || delivers {
                break;
            }
        }
    }
    Some((b.ops, exits))
}

/// The target of branch `op` at `pc`, unless it jumps to a register.
fn static_target(op: u32, pc: u32) -> Option<u32> {
    let imm11 = i64::from(((op & 0x7ff) as i32) << 21 >> 21);
    match op >> 25 {
        0x24 | 0x25 => None,
        _ => Some((i64::from(pc) + 8 + imm11 * 8) as u32),
    }
}

/// Whether lower operation `op` reads or writes the VI backup: the
/// conditional branches and the operations writing VI late
/// ([`Builder::set_vi_late`]).
fn uses_backup(op: u32) -> bool {
    match op >> 25 {
        0x08 | 0x09 | 0x28 | 0x29 | 0x2c..=0x2f => true,
        // IADD, ISUB, IADDI, IAND, IOR.
        0x40 if op & 0x3c != 0x3c => true,
        // LQI, SQI, LQD, SQD, MTIR.
        0x40 => matches!(((op >> 4) & 0x7c) | (op & 3), 0x34..=0x37 | 0x3c),
        _ => false,
    }
}

/// The special function of a lower operation, if it is one.
fn special(decoded: &Decoded) -> Option<u32> {
    let op = decoded.lower_word;
    (op >> 25 == 0x40 && op & 0x3c == 0x3c).then_some(((op >> 4) & 0x7c) | (op & 3))
}

impl Builder {
    fn label(&mut self) -> ps2_jit::Label {
        self.labels += 1;
        ps2_jit::Label(self.labels)
    }

    fn splat(&mut self, vector: Vector, value: u32) {
        self.ops.extend([Op::Const(A, u64::from(value)), Op::Splat(vector, A)]);
    }

    fn copy(&mut self, from: usize, to: usize) {
        self.ops.extend([Op::Load(A, from), Op::Store(to, A)]);
    }

    fn constant_to(&mut self, to: usize, value: u64) {
        self.ops.extend([Op::Const(A, value), Op::Store(to, A)]);
    }

    /// `temp &= mask`.
    fn and(&mut self, temp: Temp, mask: u64, scratch: Temp) {
        self.ops.extend([Op::Const(scratch, mask), Op::And(temp, scratch)]);
    }

    /// `temp = vf[register][field]`.
    fn load_field(&mut self, temp: Temp, register: usize, field: usize) {
        let (at, high) = field_slot(register, field);
        self.ops.push(Op::Load(temp, at));
        if high {
            self.ops.push(Op::ShiftRight(temp, 32));
        } else {
            self.ops.push(Op::ZeroExtend32(temp));
        }
    }

    fn load_vf(&mut self, vector: Vector, register: usize) {
        self.ops.push(Op::LoadVector(vector, slot::VF + 2 * register));
    }

    /// Writes the fields of `vector` that `mask` selects to the vector at
    /// `at` (VF0 is never written: it is constant). `clean` are the lanes
    /// of `vector` known to be clean ([`Builder::clean`]).
    fn store_masked(&mut self, at: usize, vector: Vector, mask: u8, clean: u8) {
        if mask == 0 || at == slot::VF {
            return;
        }
        let index = if at == slot::ACC { CLEAN_ACC } else { (at - slot::VF) / 2 };
        let written = lanes(mask);
        self.clean[index] = (self.clean[index] & !written) | (clean & written);
        if mask == 0xf {
            self.ops.push(Op::StoreVector(at, vector));
        } else {
            self.ops.extend([
                Op::LoadVector(V0, at),
                Op::Blend(V0, vector, lanes(mask)),
                Op::StoreVector(at, V0),
            ]);
        }
    }

    /// [`Builder::clamp`]s `x`, loaded from a register with clean lanes
    /// `clean`, unless all its lanes are clean already.
    fn clamp_unless_clean(&mut self, x: Vector, clean: u8) {
        if clean != ALL_LANES {
            self.clamp(x);
        }
    }

    /// Replaces `x` (not `V0`..`V3`) with the VU's reading of it: exponent
    /// 0 is a signed zero and exponent 255 the largest value of its sign.
    /// The same as rounding a result without its flags.
    fn clamp(&mut self, x: Vector) {
        self.ops.extend([
            Op::MoveVector(V0, x),
            Op::Lanes(Lanes::And, V0, EXPONENT),
            Op::Lanes(Lanes::Xor, V1, V1),
            Op::Lanes(Lanes::Equal, V1, V0),
            Op::Lanes(Lanes::Equal, V0, EXPONENT),
        ]);
        self.special_values(x);
    }

    /// The end of [`Builder::clamp`]: with the lanes of `x` whose exponent
    /// is 0 in `V1` and 255 in `V0`, `x` becomes their sign (and the
    /// largest magnitude for 255). Uses `V0`..`V3`.
    fn special_values(&mut self, x: Vector) {
        self.ops.extend([
            Op::MoveVector(V2, x),
            Op::Lanes(Lanes::And, V2, SIGN),
            Op::Lanes(Lanes::Or, V1, V0),
            Op::MoveVector(V3, V1),
            Op::Lanes(Lanes::AndNot, V3, x),
            Op::Lanes(Lanes::And, V2, V1),
            Op::Lanes(Lanes::Or, V3, V2),
            Op::Lanes(Lanes::And, V0, MAX),
            Op::Lanes(Lanes::Or, V3, V0),
            Op::MoveVector(x, V3),
        ]);
    }

    /// `temp` = bit `3 - k` for each lane `k` of `mask` that is all ones
    /// (the MAC flag layout, x highest). Uses `V4`.
    fn mask_bits(&mut self, temp: Temp, mask: Vector) {
        self.ops.extend([Op::Shuffle(V4, mask, 0x1b), Op::SignMask(temp, V4)]);
    }

    /// Rounds the exact results in `x` (not `V0`..`V4`) to VU format and
    /// leaves their MAC flags, for the fields `mask` selects, in `A`.
    fn round(&mut self, x: Vector, mask: u16) {
        self.ops.extend([
            Op::MoveVector(V0, x),
            Op::Lanes(Lanes::And, V0, EXPONENT),
            Op::Lanes(Lanes::Xor, V1, V1),
            Op::Lanes(Lanes::Equal, V1, V0),
            Op::Lanes(Lanes::Equal, V0, EXPONENT),
        ]);
        // Zero (exponent 0), sign, underflow (exponent 0, not a zero) and
        // overflow (exponent 255).
        self.mask_bits(A, V1);
        self.ops.push(Op::MoveVector(V2, x));
        self.mask_bits(B, V2);
        self.ops.extend([
            Op::ShiftLeft(B, 4),
            Op::Or(A, B),
            Op::MoveVector(V2, SIGN),
            Op::Lanes(Lanes::AndNot, V2, x),
            Op::Lanes(Lanes::Xor, V3, V3),
            Op::Lanes(Lanes::Equal, V3, V2),
            Op::Lanes(Lanes::AndNot, V3, V1),
        ]);
        self.mask_bits(B, V3);
        self.ops.extend([Op::ShiftLeft(B, 8), Op::Or(A, B)]);
        self.mask_bits(B, V0);
        self.ops.extend([Op::ShiftLeft(B, 12), Op::Or(A, B)]);
        self.and(A, u64::from(mask), B);
        self.special_values(x);
    }

    /// `D` = the status bits Z/S/U/O of MAC flags `A` (any of each group).
    fn status_of_mac(&mut self) {
        // Each group's bits are folded into its lowest; multiplying the
        // four by 0x1248 moves group g's to bit 12 + g, without carries
        // (the partial products land on 16 different bits).
        self.ops.extend([
            Op::Move(D, A),
            Op::ShiftRight(D, 1),
            Op::Or(D, A),
            Op::Move(B, D),
            Op::ShiftRight(B, 2),
            Op::Or(D, B),
        ]);
        self.and(D, 0x1111, C);
        self.ops.extend([Op::Const(C, 0x1248), Op::Mul(D, C), Op::ShiftRight(D, 12)]);
        self.and(D, 0xf, C);
    }

    /// `D` = the Z/S/U/O bits of the MAC flags in slot `from`. Uses `A`..`C`.
    fn status_of_slot(&mut self, from: usize) {
        self.ops.push(Op::Load(A, from));
        self.status_of_mac();
    }

    /// Writes the status slot out ([`Builder::status_lazy`]). Uses `A`..`F`.
    fn settle_status(&mut self) {
        if !std::mem::take(&mut self.status_lazy) {
            return;
        }
        self.status_of_slot(slot::MAC);
        self.ops.push(Op::Move(E, D));
        self.status_of_slot(slot::STICKY_MAC);
        self.ops.extend([Op::ShiftLeft(D, 6), Op::Or(D, E), Op::Load(F, slot::STATUS)]);
        self.and(F, 0x0ff0, A);
        self.ops.extend([Op::Or(F, D), Op::Store(slot::STATUS, F)]);
    }

    /// Writes the pending status slot out ([`Builder::pending_lazy`]).
    /// Uses `A`..`D`.
    fn settle_pending(&mut self) {
        if std::mem::take(&mut self.pending_lazy) {
            self.status_of_slot(slot::PENDING_MAC);
            self.ops.push(Op::Store(slot::PENDING_STATUS, D));
        }
    }

    /// Writes the status slot of ring entry `at` out if it is lazy.
    fn settle_entry(&mut self, at: usize) {
        if let Entry::Known { lazy: lazy @ true, .. } = &mut self.ring[at] {
            *lazy = false;
            let base = slot::ring(at);
            self.status_of_slot(base + slot::RING_MAC);
            self.ops.push(Op::Store(base + slot::RING_STATUS, D));
        }
    }

    /// Brings every flag slot up to date, for an exit, including the
    /// slots saying which flags the FMAC entries the block made write.
    fn settle_flags(&mut self) {
        self.settle_status();
        self.settle_pending();
        for n in 0..self.len {
            let at = (self.head + n) % 4;
            self.settle_entry(at);
            if let Entry::Known { writes_clip, writes_status, .. } = self.ring[at] {
                let base = slot::ring(at);
                self.constant_to(base + slot::RING_WRITES_CLIP, u64::from(writes_clip));
                self.constant_to(base + slot::RING_WRITES_STATUS, u64::from(writes_status));
            }
        }
    }

    /// One instruction pair.
    fn pair(&mut self, decoded: &Decoded, timing: &PairTiming, pc: u32) {
        self.replay(timing);
        if decoded.runs_lower && uses_backup(decoded.lower_word) {
            self.settle_backup();
        }
        let upper = self.upper(decoded.upper_word);
        if decoded.runs_lower {
            self.lower(decoded, pc);
        }
        self.commit(upper);
        if decoded.immediate {
            self.constant_to(slot::I, u64::from(decoded.lower_word));
        }
        self.enter(&decoded.upper, &decoded.lower);
    }

    /// Carries out the pair's timing decisions ([`Pipeline::replay`]).
    fn replay(&mut self, timing: &PairTiming) {
        let elapsed = u64::from(timing.elapsed);
        self.cycles_due += elapsed;
        self.backup_due += elapsed.min(255);
        self.retire(timing);
    }

    /// Adds the cycles due to the cycle slot.
    fn settle_cycles(&mut self) {
        if self.cycles_due != 0 {
            let due = std::mem::take(&mut self.cycles_due);
            self.ops.extend([Op::Load(A, slot::CYCLE), Op::Const(B, due), Op::Add(A, B)]);
            self.ops.push(Op::Store(slot::CYCLE, A));
        }
    }

    /// Takes the cycles due off the VI backup's, saturating at zero.
    fn settle_backup(&mut self) {
        if self.backup_due == 0 {
            return;
        }
        let due = std::mem::take(&mut self.backup_due);
        let zero = self.label();
        let done = self.label();
        self.ops.extend([
            Op::Load(A, slot::BACKUP_CYCLES),
            Op::Const(B, due),
            Op::Move(C, A),
            Op::SetLessUnsigned(C, B),
            Op::JumpIfNotZero(C, zero),
            Op::Sub(A, B),
            Op::Store(slot::BACKUP_CYCLES, A),
            Op::Jump(done),
            Op::Label(zero),
            Op::Const(A, 0),
            Op::Store(slot::BACKUP_CYCLES, A),
            Op::Label(done),
        ]);
    }

    /// Writes back the results due ([`Pipeline::replay`]).
    fn retire(&mut self, timing: &PairTiming) {
        for _ in 0..timing.fmac_retired {
            self.apply_flags(self.head);
            self.head = (self.head + 1) % 4;
            self.len -= 1;
        }
        if timing.fdiv_retired {
            self.copy(slot::FDIV_VALUE, slot::Q);
            // status = (status & !0x30) | bits | bits << 6.
            self.ops.extend([Op::Load(A, slot::FDIV_STATUS)]);
            self.and(A, 0x30, B);
            self.ops.extend([Op::Move(B, A), Op::ShiftLeft(B, 6), Op::Or(A, B)]);
            self.ops.push(Op::Load(C, slot::STATUS));
            self.and(C, !0x30 & 0xffff, B);
            self.ops.extend([Op::Or(C, A), Op::Store(slot::STATUS, C)]);
        }
        if timing.efu_retired {
            self.copy(slot::EFU_VALUE, slot::P);
        }
    }

    /// FMAC write-back of ring entry `at`.
    fn apply_flags(&mut self, at: usize) {
        let base = slot::ring(at);
        let entry = self.ring[at];
        // Clip.
        match entry {
            Entry::Known { writes_clip: true, .. } => {
                self.copy(base + slot::RING_CLIP, slot::CLIP);
            }
            Entry::Known { writes_clip: false, .. } => {}
            Entry::Before => {
                let skip = self.label();
                self.ops
                    .extend([Op::Load(A, base + slot::RING_WRITES_CLIP), Op::JumpIfZero(A, skip)]);
                self.copy(base + slot::RING_CLIP, slot::CLIP);
                self.ops.push(Op::Label(skip));
            }
        }
        if let Entry::Known { writes_status: false, consistent: true, .. } = entry {
            // The status's Z/S/U/O bits follow the MAC flags: only those
            // need writing (see `status_lazy`).
            self.ops.push(Op::Load(A, base + slot::RING_MAC));
            if self.status_lazy {
                self.ops.extend([Op::Load(B, slot::STICKY_MAC), Op::Or(B, A)]);
                self.ops.push(Op::Store(slot::STICKY_MAC, B));
            } else {
                self.ops.push(Op::Store(slot::STICKY_MAC, A));
                self.status_lazy = true;
            }
            self.ops.push(Op::Store(slot::MAC, A));
            return;
        }
        self.settle_status();
        self.settle_entry(at);
        // Status: fmac = flags.status & 0xf.
        self.ops.push(Op::Load(D, base + slot::RING_STATUS));
        self.ops.push(Op::Move(E, D));
        self.and(E, 0xf, A);
        self.ops.push(Op::Load(F, slot::STATUS));
        let sticky = |b: &mut Builder| {
            // (status & 0x30) | (flags.status & 0xfc0) | fmac
            b.and(F, 0x30, A);
            b.and(D, 0xfc0, A);
            b.ops.extend([Op::Or(F, D), Op::Or(F, E)]);
        };
        let plain = |b: &mut Builder| {
            // (status & 0xff0) | fmac | fmac << 6
            b.and(F, 0xff0, A);
            b.ops.extend([Op::Or(F, E), Op::Move(A, E), Op::ShiftLeft(A, 6), Op::Or(F, A)]);
        };
        match entry {
            Entry::Known { writes_status: true, .. } => sticky(self),
            Entry::Known { writes_status: false, .. } => plain(self),
            Entry::Before => {
                let other = self.label();
                let done = self.label();
                self.ops.extend([
                    Op::Load(A, base + slot::RING_WRITES_STATUS),
                    Op::JumpIfZero(A, other),
                ]);
                sticky(self);
                self.ops.extend([Op::Jump(done), Op::Label(other)]);
                plain(self);
                self.ops.push(Op::Label(done));
            }
        }
        self.ops.push(Op::Store(slot::STATUS, F));
        self.copy(base + slot::RING_MAC, slot::MAC);
    }

    /// Enters the pair into the pipelines ([`Pipeline::enter`]).
    fn enter(&mut self, upper: &OpInfo, lower: &OpInfo) {
        if upper.pipe == Pipe::Fmac || lower.pipe == Pipe::Fmac {
            debug_assert!(self.len < 4, "FMAC pipeline overflow");
            let at = (self.head + self.len) % 4;
            let base = slot::ring(at);
            self.copy(slot::PENDING_MAC, base + slot::RING_MAC);
            if !self.pending_lazy {
                self.copy(slot::PENDING_STATUS, base + slot::RING_STATUS);
            }
            self.copy(slot::PENDING_CLIP, base + slot::RING_CLIP);
            let writes_clip = upper.writes_clip || lower.writes_clip;
            let writes_status = lower.writes_status;
            // (Which flags it writes goes into its slots only at an exit:
            // the block itself knows.)
            self.ring[at] = Entry::Known {
                writes_clip,
                writes_status,
                consistent: self.pending_consistent,
                lazy: self.pending_lazy,
            };
            self.len += 1;
        }
        if lower.starts {
            match lower.pipe {
                Pipe::Fdiv => {
                    self.settle_pending();
                    self.copy(slot::PENDING_Q, slot::FDIV_VALUE);
                    self.copy(slot::PENDING_STATUS, slot::FDIV_STATUS);
                }
                Pipe::Efu => self.copy(slot::PENDING_P, slot::EFU_VALUE),
                _ => {}
            }
        }
    }

    /// Moves the FMAC entries back to ring slot 0 onwards, oldest first.
    fn normalize_ring(&mut self) {
        if self.head == 0 {
            return;
        }
        for n in 0..self.len {
            let from = slot::ring((self.head + n) % 4);
            let to = slot::SPARE_RING + n * slot::RING_ENTRY;
            for k in 0..slot::RING_ENTRY {
                self.copy(from + k, to + k);
            }
        }
        for n in 0..self.len {
            let from = slot::SPARE_RING + n * slot::RING_ENTRY;
            for k in 0..slot::RING_ENTRY {
                self.copy(from + k, slot::ring(n) + k);
            }
        }
        // Later code of the block (after an early exit) still sees the old
        // order: only exits normalise, and nothing follows them.
    }
}

/// What an upper operation leaves to commit after the lower one.
#[derive(Clone, Copy)]
enum Upper {
    Nothing,
    /// `RESULT` goes to the VF register or accumulator (`None`) through the
    /// mask, and maybe flags (in `UPPER_MAC`/`UPPER_STATUS`). `clean`: its
    /// lanes known to be clean ([`Builder::clean`]).
    Vector {
        to: Option<usize>,
        mask: u8,
        flags: bool,
        clean: u8,
    },
    /// `UPPER_CLIP` becomes the pending clip flags.
    Clip,
}

// The arithmetic of an FMAC operation.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Arith {
    Add,
    Sub,
    Mul,
    MulAdd,
    MulSub,
    Max,
    Min,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Second {
    Vector,
    Broadcast,
    Q,
    I,
}

impl Builder {
    /// Computes upper operation `op` (`upper::handler`).
    fn upper(&mut self, op: u32) -> Upper {
        use Arith::{Add, Max, Min, Mul, MulAdd, MulSub, Sub};
        use Second::{Broadcast, I, Q};
        let function = op & 0x3f;
        let fmac = |b: &mut Builder, arith, second, to_acc| b.fmac(op, arith, second, to_acc);
        if function < 0x3c {
            return match function {
                0x00..=0x03 => fmac(self, Add, Broadcast, false),
                0x04..=0x07 => fmac(self, Sub, Broadcast, false),
                0x08..=0x0b => fmac(self, MulAdd, Broadcast, false),
                0x0c..=0x0f => fmac(self, MulSub, Broadcast, false),
                0x10..=0x13 => fmac(self, Max, Broadcast, false),
                0x14..=0x17 => fmac(self, Min, Broadcast, false),
                0x18..=0x1b => fmac(self, Mul, Broadcast, false),
                0x1c => fmac(self, Mul, Q, false),
                0x1d => fmac(self, Max, I, false),
                0x1e => fmac(self, Mul, I, false),
                0x1f => fmac(self, Min, I, false),
                0x20 => fmac(self, Add, Q, false),
                0x21 => fmac(self, MulAdd, Q, false),
                0x22 => fmac(self, Add, I, false),
                0x23 => fmac(self, MulAdd, I, false),
                0x24 => fmac(self, Sub, Q, false),
                0x25 => fmac(self, MulSub, Q, false),
                0x26 => fmac(self, Sub, I, false),
                0x27 => fmac(self, MulSub, I, false),
                0x28 => fmac(self, Add, Second::Vector, false),
                0x29 => fmac(self, MulAdd, Second::Vector, false),
                0x2a => fmac(self, Mul, Second::Vector, false),
                0x2b => fmac(self, Max, Second::Vector, false),
                0x2c => fmac(self, Sub, Second::Vector, false),
                0x2d => fmac(self, MulSub, Second::Vector, false),
                0x2e => self.outer_product(op, false),
                0x2f => fmac(self, Min, Second::Vector, false),
                _ => Upper::Nothing,
            };
        }
        match ((op >> 4) & 0x7c) | (op & 3) {
            0x00..=0x03 => fmac(self, Add, Broadcast, true),
            0x04..=0x07 => fmac(self, Sub, Broadcast, true),
            0x08..=0x0b => fmac(self, MulAdd, Broadcast, true),
            0x0c..=0x0f => fmac(self, MulSub, Broadcast, true),
            index @ 0x10..=0x17 => {
                const FRACTIONS: [u32; 4] = [0, 4, 12, 15];
                self.convert(op, index >= 0x14, FRACTIONS[(index & 3) as usize])
            }
            0x18..=0x1b => fmac(self, Mul, Broadcast, true),
            0x1c => fmac(self, Mul, Q, true),
            0x1d => self.abs(op),
            0x1e => fmac(self, Mul, I, true),
            0x1f => self.clip(op),
            0x20 => fmac(self, Add, Q, true),
            0x21 => fmac(self, MulAdd, Q, true),
            0x22 => fmac(self, Add, I, true),
            0x23 => fmac(self, MulAdd, I, true),
            0x24 => fmac(self, Sub, Q, true),
            0x25 => fmac(self, MulSub, Q, true),
            0x26 => fmac(self, Sub, I, true),
            0x27 => fmac(self, MulSub, I, true),
            0x28 => fmac(self, Add, Second::Vector, true),
            0x29 => fmac(self, MulAdd, Second::Vector, true),
            0x2a => fmac(self, Mul, Second::Vector, true),
            0x2c => fmac(self, Sub, Second::Vector, true),
            0x2d => fmac(self, MulSub, Second::Vector, true),
            0x2e => self.outer_product(op, true),
            _ => Upper::Nothing,
        }
    }

    fn fmac(&mut self, op: u32, arith: Arith, second: Second, to_acc: bool) -> Upper {
        let mask = field_mask(op);
        let fs = ((op >> 11) & 0x1f) as usize;
        let ft = ((op >> 16) & 0x1f) as usize;
        self.load_vf(FS, fs);
        match second {
            Second::Vector => self.load_vf(SECOND, ft),
            Second::Broadcast => {
                self.load_vf(SECOND, ft);
                self.ops.push(Op::Shuffle(SECOND, SECOND, (op & 3) as u8 * 0x55));
            }
            Second::Q | Second::I => {
                let from = if second == Second::Q { slot::Q } else { slot::I };
                self.ops.extend([Op::Load(A, from), Op::Splat(SECOND, A)]);
            }
        }
        let to = (!to_acc).then_some(((op >> 6) & 0x1f) as usize);
        let fs_clean = self.clean[fs];
        let second_clean = match second {
            Second::Vector => self.clean[ft],
            Second::Broadcast if self.clean[ft] & (1 << (op & 3)) != 0 => ALL_LANES,
            _ => 0,
        };
        if matches!(arith, Arith::Max | Arith::Min) {
            // Sign-magnitude order: x ^ ((x >> 31 arithmetic) >> 1).
            for (key, x) in [(ACC, FS), (WORK, SECOND)] {
                self.ops.extend([
                    Op::MoveVector(key, x),
                    Op::LaneShift(LaneShiftKind::RightArithmetic, key, 31),
                    Op::LaneShift(LaneShiftKind::Right, key, 1),
                    Op::Lanes(Lanes::Xor, key, x),
                ]);
            }
            // ACC: fs > second.
            self.ops.push(Op::Lanes(Lanes::Greater, ACC, WORK));
            let (wins, loses) = if arith == Arith::Max { (FS, SECOND) } else { (SECOND, FS) };
            self.ops.extend([
                Op::MoveVector(RESULT, ACC),
                Op::Lanes(Lanes::And, RESULT, wins),
                Op::Lanes(Lanes::AndNot, ACC, loses),
                Op::Lanes(Lanes::Or, RESULT, ACC),
            ]);
            // Each lane is one of the operands'.
            return Upper::Vector { to, mask, flags: false, clean: fs_clean & second_clean };
        }
        self.clamp_unless_clean(FS, fs_clean);
        self.clamp_unless_clean(SECOND, second_clean);
        let operation = match arith {
            Arith::Add => Lanes::FloatAdd,
            Arith::Sub => Lanes::FloatSub,
            _ => Lanes::FloatMul,
        };
        self.ops.extend([Op::MoveVector(RESULT, FS), Op::Lanes(operation, RESULT, SECOND)]);
        if matches!(arith, Arith::MulAdd | Arith::MulSub) {
            self.ops.push(Op::LoadVector(ACC, slot::ACC));
            self.clamp_unless_clean(ACC, self.clean[CLEAN_ACC]);
            let combine = if arith == Arith::MulAdd { Lanes::FloatAdd } else { Lanes::FloatSub };
            self.ops.extend([Op::Lanes(combine, ACC, RESULT), Op::MoveVector(RESULT, ACC)]);
        }
        self.upper_flags(u16::from(mask) * 0x1111);
        // Rounding leaves every lane clean.
        Upper::Vector { to, mask, flags: true, clean: ALL_LANES }
    }

    /// Rounds `RESULT` and keeps its MAC flags (masked by `mask`) for the
    /// commit; its status bits follow from them ([`Builder::pending_lazy`]).
    fn upper_flags(&mut self, mask: u16) {
        self.round(RESULT, mask);
        self.ops.push(Op::Store(slot::UPPER_MAC, A));
    }

    /// `OPMULA` (`to_acc`) and `OPMSUB`.
    fn outer_product(&mut self, op: u32, to_acc: bool) -> Upper {
        let fs = ((op >> 11) & 0x1f) as usize;
        let ft = ((op >> 16) & 0x1f) as usize;
        self.load_vf(FS, fs);
        self.load_vf(SECOND, ft);
        // fs.yzx × ft.zxy (w is not written and its flags are masked).
        self.ops.extend([Op::Shuffle(FS, FS, 0x09), Op::Shuffle(SECOND, SECOND, 0x12)]);
        // (Shuffled, so clean only if all four lanes were.)
        self.clamp_unless_clean(FS, self.clean[fs]);
        self.clamp_unless_clean(SECOND, self.clean[ft]);
        self.ops.extend([Op::MoveVector(RESULT, FS), Op::Lanes(Lanes::FloatMul, RESULT, SECOND)]);
        if !to_acc {
            self.ops.push(Op::LoadVector(ACC, slot::ACC));
            self.clamp_unless_clean(ACC, self.clean[CLEAN_ACC]);
            self.ops.extend([Op::Lanes(Lanes::FloatSub, ACC, RESULT), Op::MoveVector(RESULT, ACC)]);
        }
        self.upper_flags(0xeeee);
        let to = (!to_acc).then_some(((op >> 6) & 0x1f) as usize);
        Upper::Vector { to, mask: 0b1110, flags: true, clean: ALL_LANES }
    }

    /// `FTOIn` (`to_fixed`) and `ITOFn` with `fraction` bits.
    fn convert(&mut self, op: u32, to_fixed: bool, fraction: u32) -> Upper {
        let fs = ((op >> 11) & 0x1f) as usize;
        let ft = ((op >> 16) & 0x1f) as usize;
        self.load_vf(RESULT, fs);
        let scale = |b: &mut Builder, power: i32| {
            if power != 0 {
                b.splat(WORK, (power + 127) as u32 * 0x80_0000);
                b.ops.push(Op::Lanes(Lanes::FloatMul, RESULT, WORK));
            }
        };
        if to_fixed {
            // Exact in f32 (or past i32's range either way); out of range
            // the conversion gives i32::MIN, and positive values from 2^31
            // up must give i32::MAX instead: their bits pass 0x4eff_ffff.
            self.clamp_unless_clean(RESULT, self.clean[fs]);
            scale(self, fraction as i32);
            self.splat(WORK, 0x4eff_ffff);
            self.ops.extend([
                Op::MoveVector(ACC, RESULT),
                Op::Lanes(Lanes::Greater, ACC, WORK),
                Op::Lanes(Lanes::FloatToInt, RESULT, RESULT),
                Op::Lanes(Lanes::Xor, RESULT, ACC),
            ]);
        } else {
            // Rounded once from the integer, then scaled exactly.
            self.ops.push(Op::Lanes(Lanes::IntToFloat, RESULT, RESULT));
            scale(self, -(fraction as i32));
        }
        // Integers are no floats; a converted integer is a normal number
        // or +0 (scaled by at most 2^-15).
        let clean = if to_fixed { 0 } else { ALL_LANES };
        Upper::Vector { to: Some(ft), mask: field_mask(op), flags: false, clean }
    }

    fn abs(&mut self, op: u32) -> Upper {
        let fs = ((op >> 11) & 0x1f) as usize;
        let ft = ((op >> 16) & 0x1f) as usize;
        self.load_vf(FS, fs);
        self.ops.extend([Op::MoveVector(RESULT, SIGN), Op::Lanes(Lanes::AndNot, RESULT, FS)]);
        // The exponent and mantissa stay.
        Upper::Vector { to: Some(ft), mask: field_mask(op), flags: false, clean: self.clean[fs] }
    }

    /// `CLIP`: fs.xyz against ±|ft.w| as sign-magnitude integers.
    fn clip(&mut self, op: u32) -> Upper {
        let fs = ((op >> 11) & 0x1f) as usize;
        let ft = ((op >> 16) & 0x1f) as usize;
        // limit = |w| if w has an exponent, else the largest denormal.
        let denormal = self.label();
        let done = self.label();
        self.load_field(A, ft, 3);
        self.ops.push(Op::Move(B, A));
        self.and(B, 0x7f80_0000, C);
        self.ops.push(Op::JumpIfZero(B, denormal));
        self.and(A, 0x7fff_ffff, C);
        self.ops.extend([Op::Jump(done), Op::Label(denormal), Op::Const(A, 0x7f_ffff)]);
        self.ops.extend([Op::Label(done), Op::Splat(WORK, A)]);
        self.load_vf(FS, fs);
        self.ops.extend([
            // Above: fs > limit; below: (fs ^ sign) > limit.
            Op::MoveVector(ACC, FS),
            Op::Lanes(Lanes::Greater, ACC, WORK),
            Op::SignMask(B, ACC),
            Op::Lanes(Lanes::Xor, FS, SIGN),
            Op::Lanes(Lanes::Greater, FS, WORK),
            Op::SignMask(C, FS),
        ]);
        // judgement: x above/below in bits 0/1, y in 2/3, z in 4/5.
        self.ops.push(Op::Const(D, 0));
        for k in 0..3u8 {
            for (temp, bit) in [(B, 0), (C, 1)] {
                self.ops.extend([Op::Move(E, temp), Op::ShiftRight(E, k)]);
                self.and(E, 1, F);
                self.ops.extend([Op::ShiftLeft(E, 2 * k + bit), Op::Or(D, E)]);
            }
        }
        // ((pending clip << 6) | judgement) & 0xff_ffff
        self.ops.extend([Op::Load(A, slot::PENDING_CLIP), Op::ShiftLeft(A, 6), Op::Or(A, D)]);
        self.and(A, 0xff_ffff, B);
        self.ops.push(Op::Store(slot::UPPER_CLIP, A));
        Upper::Clip
    }

    /// Commits an upper result ([`Vu::commit`](super::Vu)).
    fn commit(&mut self, upper: Upper) {
        match upper {
            Upper::Nothing => {}
            Upper::Vector { to, mask, flags, clean } => {
                let at = to.map_or(slot::ACC, |register| slot::VF + 2 * register);
                self.store_masked(at, RESULT, mask, clean);
                if flags {
                    // Whatever the lower operation did to the pending
                    // status, it becomes the result's.
                    self.copy(slot::UPPER_MAC, slot::PENDING_MAC);
                    self.pending_lazy = true;
                    self.pending_consistent = true;
                }
            }
            Upper::Clip => self.copy(slot::UPPER_CLIP, slot::PENDING_CLIP),
        }
    }
}

impl Builder {
    /// `temp = vi[register]` (VI0 reads 0).
    fn load_vi(&mut self, temp: Temp, register: usize) {
        self.ops.push(Op::Load(temp, slot::VI + (register & 0xf)));
    }

    /// `vi[register] = temp & 0xffff` unless it is VI0. Uses `F`.
    fn set_vi(&mut self, register: usize, temp: Temp) {
        if register & 0xf != 0 {
            self.and(temp, 0xffff, F);
            self.ops.push(Op::Store(slot::VI + (register & 0xf), temp));
        }
    }

    /// As [`Builder::set_vi`], keeping the old value for a branch in the
    /// next pair ([`Pipeline::backup_vi`]). Uses `E` and `F`.
    fn set_vi_late(&mut self, register: usize, temp: Temp) {
        let register = register & 0xf;
        if register == 0 {
            return;
        }
        debug_assert_eq!(self.backup_due, 0, "settled when the pair began");
        // Back-to-back writes of one register keep the first old value.
        let replace = self.label();
        let done = self.label();
        self.ops.extend([
            Op::Load(E, slot::BACKUP_CYCLES),
            Op::JumpIfZero(E, replace),
            Op::Load(E, slot::BACKUP_REGISTER),
            Op::Const(F, register as u64),
            Op::Xor(E, F),
            Op::JumpIfNotZero(E, replace),
            Op::Const(E, u64::from(super::pipeline::VI_BACKUP_CYCLES)),
            Op::Store(slot::BACKUP_CYCLES, E),
            Op::Jump(done),
            Op::Label(replace),
            Op::Const(E, register as u64),
            Op::Store(slot::BACKUP_REGISTER, E),
            Op::Load(E, slot::VI + register),
            Op::Store(slot::BACKUP_VALUE, E),
            Op::Const(E, u64::from(super::pipeline::VI_BACKUP_CYCLES)),
            Op::Store(slot::BACKUP_CYCLES, E),
            Op::Label(done),
        ]);
        self.set_vi(register, temp);
    }

    /// `temp` = VI `register` as a conditional branch sees it. Uses `E`.
    fn branch_vi(&mut self, temp: Temp, register: usize) {
        let register = register & 0xf;
        debug_assert_eq!(self.backup_due, 0, "settled when the pair began");
        let current = self.label();
        let done = self.label();
        self.ops.extend([
            Op::Load(E, slot::BACKUP_CYCLES),
            Op::JumpIfZero(E, current),
            Op::Load(E, slot::BACKUP_REGISTER),
            Op::Const(temp, register as u64),
            Op::Xor(E, temp),
            Op::JumpIfNotZero(E, current),
            Op::Load(temp, slot::BACKUP_VALUE),
            Op::Jump(done),
            Op::Label(current),
            Op::Load(temp, slot::VI + register),
            Op::Label(done),
        ]);
    }

    /// `temp = (base + offset) * 16`: the byte address of a quadword (the
    /// memory access wraps it).
    fn quadword(&mut self, temp: Temp, base: usize, offset: i64) {
        self.load_vi(temp, base);
        if offset != 0 {
            self.ops.extend([Op::Const(F, offset as u64), Op::Add(temp, F)]);
        }
        self.ops.push(Op::ShiftLeft(temp, 4));
    }

    fn load_quadword(&mut self, vector: Vector, address: Temp) {
        self.ops.push(Op::LoadVectorMemory { vector, address, region: Region::Main });
    }

    /// Stores the fields `mask` selects of `vector` at byte `address`.
    fn store_quadword(&mut self, address: Temp, vector: Vector, mask: u8) {
        match mask {
            0 => {}
            0xf => self.ops.push(Op::StoreVectorMemory { address, vector, region: Region::Main }),
            _ => self.ops.extend([
                Op::LoadVectorMemory { vector: V0, address, region: Region::Main },
                Op::Blend(V0, vector, lanes(mask)),
                Op::StoreVectorMemory { address, vector: V0, region: Region::Main },
            ]),
        }
    }

    /// A branch to `target` (in `TARGET`) if `taken` (a temporary that is
    /// zero when not), from the pair at `pc`.
    fn branch_to(&mut self, taken: Option<Temp>, pc: u32) {
        let fall_through = u64::from(pc + 16);
        match taken {
            None => {}
            Some(taken) => {
                let done = self.label();
                self.ops.push(Op::JumpIfNotZero(taken, done));
                self.constant_to(slot::TARGET, fall_through);
                self.ops.push(Op::Label(done));
            }
        }
        self.copy(slot::TARGET, slot::NEXT_PC);
    }

    /// Executes a lower operation ([`lower::handler`](super::lower)).
    fn lower(&mut self, decoded: &Decoded, pc: u32) {
        let op = decoded.lower_word;
        let t = ((op >> 16) & 0x1f) as usize;
        let s = ((op >> 11) & 0x1f) as usize;
        let d = ((op >> 6) & 0x1f) as usize;
        let mask = field_mask(op);
        let imm11 = i64::from(((op & 0x7ff) as i32) << 21 >> 21);
        let imm15 = u64::from((op & 0x7ff) | ((op >> 10) & 0x7800));
        let imm12 = u64::from(((op >> 10) & 0x800) | (op & 0x7ff));
        let imm24 = u64::from(op & 0xff_ffff);
        let target = u64::from((i64::from(pc) + 8 + imm11 * 8) as u32);
        match op >> 25 {
            0x00 => {
                self.quadword(A, s, imm11);
                self.load_quadword(LOWER, A);
                self.store_masked(slot::VF + 2 * t, LOWER, mask, 0);
            }
            0x01 => {
                self.quadword(A, t, imm11);
                self.load_vf(LOWER, s);
                self.store_quadword(A, LOWER, mask);
            }
            0x04 => {
                self.quadword(A, s, imm11);
                self.load_quadword(LOWER, A);
                let field = (0..4).find(|&k| mask & (8 >> k) != 0).unwrap_or(0);
                self.ops.push(Op::Extract(B, LOWER, field as u8));
                self.set_vi(t, B);
            }
            0x05 => {
                self.quadword(A, s, imm11);
                self.load_vi(B, t);
                self.ops.push(Op::Splat(LOWER, B));
                self.store_quadword(A, LOWER, mask);
            }
            0x08 | 0x09 => {
                self.load_vi(A, s);
                self.ops.push(Op::Const(B, imm15));
                self.ops.push(if op >> 25 == 0x08 { Op::Add(A, B) } else { Op::Sub(A, B) });
                self.set_vi_late(t, A);
            }
            0x10 => {
                // FCEQ: vi1 = clip & 0xff_ffff == imm24
                self.ops.push(Op::Load(A, slot::CLIP));
                self.and(A, 0xff_ffff, B);
                self.equals(A, imm24);
                self.set_vi(1, A);
            }
            0x11 => self.constant_to(slot::PENDING_CLIP, imm24),
            0x12 => {
                self.ops.push(Op::Load(A, slot::CLIP));
                self.and(A, imm24, B);
                self.nonzero(A);
                self.set_vi(1, A);
            }
            0x13 => {
                self.ops.extend([Op::Load(A, slot::CLIP), Op::Const(B, imm24), Op::Or(A, B)]);
                self.and(A, 0xff_ffff, B);
                self.equals(A, 0xff_ffff);
                self.set_vi(1, A);
            }
            0x14 => {
                self.settle_status();
                self.ops.push(Op::Load(A, slot::STATUS));
                self.and(A, 0xfff, B);
                self.equals(A, imm12);
                self.set_vi(t, A);
            }
            0x15 => {
                self.settle_pending();
                self.ops.push(Op::Load(A, slot::PENDING_STATUS));
                self.and(A, 0x3f, B);
                self.ops.extend([Op::Const(B, imm12 & 0xfc0), Op::Or(A, B)]);
                self.ops.push(Op::Store(slot::PENDING_STATUS, A));
            }
            0x16 => {
                self.settle_status();
                self.ops.push(Op::Load(A, slot::STATUS));
                self.and(A, imm12, B);
                self.set_vi(t, A);
            }
            0x17 => {
                self.settle_status();
                self.ops.extend([Op::Load(A, slot::STATUS), Op::Const(B, imm12), Op::Or(A, B)]);
                self.and(A, 0xfff, B);
                self.set_vi(t, A);
            }
            0x18 => {
                self.load_vi(B, s);
                self.ops.extend([Op::Load(A, slot::MAC), Op::Xor(A, B)]);
                self.equals(A, 0);
                self.set_vi(t, A);
            }
            0x1a | 0x1b => {
                self.load_vi(B, s);
                self.ops.push(Op::Load(A, slot::MAC));
                self.ops.push(if op >> 25 == 0x1a { Op::And(A, B) } else { Op::Or(A, B) });
                self.set_vi(t, A);
            }
            0x1c => {
                self.ops.push(Op::Load(A, slot::CLIP));
                self.and(A, 0xfff, B);
                self.set_vi(t, A);
            }
            0x20 => {
                self.constant_to(slot::TARGET, target);
                self.branch_to(None, pc);
            }
            0x21 => {
                self.ops.push(Op::Const(A, u64::from((pc + 16) / 8)));
                self.set_vi(t, A);
                self.constant_to(slot::TARGET, target);
                self.branch_to(None, pc);
            }
            0x24 | 0x25 => {
                self.load_vi(A, s);
                self.ops.extend([Op::ShiftLeft(A, 3), Op::Store(slot::TARGET, A)]);
                if op >> 25 == 0x25 {
                    self.ops.push(Op::Const(A, u64::from((pc + 16) / 8)));
                    self.set_vi(t, A);
                }
                self.branch_to(None, pc);
            }
            0x28 | 0x29 => {
                self.branch_vi(A, t);
                self.branch_vi(B, s);
                self.ops.push(Op::Xor(A, B));
                if op >> 25 == 0x28 {
                    self.equals(A, 0);
                }
                self.ops.push(Op::Move(C, A));
                self.constant_to(slot::TARGET, target);
                self.branch_to(Some(C), pc);
            }
            0x2c..=0x2f => {
                self.branch_vi(A, s);
                // As i16, sign-extended.
                self.ops.extend([Op::ShiftLeft(A, 48), Op::ShiftRightArithmetic(A, 48)]);
                self.ops.push(Op::Const(B, 0));
                // A < 0, A > 0, A <= 0, A >= 0.
                match op >> 25 {
                    0x2c => self.ops.push(Op::SetLess(A, B)),
                    0x2d => self.ops.extend([Op::SetLess(B, A), Op::Move(A, B)]),
                    0x2e => {
                        self.ops.extend([Op::SetLess(B, A), Op::Move(A, B)]);
                        self.equals(A, 0);
                    }
                    _ => {
                        self.ops.push(Op::SetLess(A, B));
                        self.equals(A, 0);
                    }
                }
                self.ops.push(Op::Move(C, A));
                self.constant_to(slot::TARGET, target);
                self.branch_to(Some(C), pc);
            }
            0x40 if op & 0x3c != 0x3c => self.integer(op, s, t, d),
            0x40 => self.special(op, s, t, mask),
            _ => {}
        }
    }

    /// `temp = (temp == value)`. Uses `F`.
    fn equals(&mut self, temp: Temp, value: u64) {
        self.ops.extend([Op::Const(F, value), Op::Xor(temp, F)]);
        // temp == 0 <=> !(0 < temp)
        self.ops.extend([Op::Const(F, 0), Op::SetLessUnsigned(F, temp), Op::Const(temp, 1)]);
        self.ops.push(Op::Xor(temp, F));
    }

    /// `temp = (temp != 0)`. Uses `F`.
    fn nonzero(&mut self, temp: Temp) {
        self.ops.extend([Op::Const(F, 0), Op::SetLessUnsigned(F, temp), Op::Move(temp, F)]);
    }

    /// `IADD`, `ISUB`, `IADDI`, `IAND`, `IOR`.
    fn integer(&mut self, op: u32, s: usize, t: usize, d: usize) {
        self.load_vi(A, s);
        let (register, operation) = match op & 0x3f {
            0x30 => (d, Some(Op::Add(A, B))),
            0x31 => (d, Some(Op::Sub(A, B))),
            0x32 => {
                let imm5 = i64::from((((op >> 6) & 0x1f) as i32) << 27 >> 27);
                self.ops.extend([Op::Const(B, imm5 as u64), Op::Add(A, B)]);
                (t, None)
            }
            0x34 => (d, Some(Op::And(A, B))),
            0x35 => (d, Some(Op::Or(A, B))),
            _ => return,
        };
        if let Some(operation) = operation {
            self.load_vi(B, t);
            self.ops.push(operation);
        }
        self.set_vi_late(register, A);
    }

    /// The special lower operations (opcode 0x40, by function).
    fn special(&mut self, op: u32, s: usize, t: usize, mask: u8) {
        let function = ((op >> 4) & 0x7c) | (op & 3);
        let fsf = ((op >> 21) & 3) as usize;
        let ftf = ((op >> 23) & 3) as usize;
        match function {
            0x30 => {
                self.load_vf(LOWER, s);
                self.store_masked(slot::VF + 2 * t, LOWER, mask, self.clean[s]);
            }
            0x31 => {
                self.load_vf(LOWER, s);
                self.ops.push(Op::Shuffle(LOWER, LOWER, 0x39));
                // Lane k takes lane k + 1 (w takes x).
                let clean = self.clean[s];
                let rotated = ((clean >> 1) | (clean << 3)) & ALL_LANES;
                self.store_masked(slot::VF + 2 * t, LOWER, mask, rotated);
            }
            0x34 | 0x36 => {
                // LQI: load, then increment; LQD: decrement, then load.
                let is = s & 0xf;
                if function == 0x36 {
                    self.load_vi(A, is);
                    self.ops.extend([Op::Const(B, 1), Op::Sub(A, B)]);
                    self.set_vi_late(is, A);
                }
                self.quadword(A, is, 0);
                self.load_quadword(LOWER, A);
                self.store_masked(slot::VF + 2 * t, LOWER, mask, 0);
                if function == 0x34 {
                    self.load_vi(A, is);
                    self.ops.extend([Op::Const(B, 1), Op::Add(A, B)]);
                    self.set_vi_late(is, A);
                }
            }
            0x35 | 0x37 => {
                let it = t & 0xf;
                if function == 0x37 {
                    self.load_vi(A, it);
                    self.ops.extend([Op::Const(B, 1), Op::Sub(A, B)]);
                    self.set_vi_late(it, A);
                }
                self.quadword(A, it, 0);
                self.load_vf(LOWER, s);
                self.store_quadword(A, LOWER, mask);
                if function == 0x35 {
                    self.load_vi(A, it);
                    self.ops.extend([Op::Const(B, 1), Op::Add(A, B)]);
                    self.set_vi_late(it, A);
                }
            }
            // (Their flags go into the pending status.)
            0x38 => {
                self.settle_pending();
                self.divide(s, fsf, t, ftf, false);
            }
            0x39 => {
                self.settle_pending();
                self.square_root(t, ftf);
            }
            0x3a => {
                self.settle_pending();
                self.divide(s, fsf, t, ftf, true);
            }
            0x3c => {
                self.load_field(A, s, fsf);
                self.set_vi_late(t & 0xf, A);
            }
            0x3d => {
                // [vi[s] as i16 as i32 as u32; 4]
                self.load_vi(A, s);
                self.ops.extend([Op::ShiftLeft(A, 48), Op::ShiftRightArithmetic(A, 48)]);
                self.ops.push(Op::Splat(LOWER, A));
                self.store_masked(slot::VF + 2 * t, LOWER, mask, 0);
            }
            0x3e => {
                self.quadword(A, s, 0);
                self.load_quadword(LOWER, A);
                let field = (0..4).find(|&k| mask & (8 >> k) != 0).unwrap_or(0);
                self.ops.push(Op::Extract(B, LOWER, field as u8));
                self.set_vi(t & 0xf, B);
            }
            0x3f => {
                self.quadword(A, s, 0);
                self.load_vi(B, t);
                self.ops.push(Op::Splat(LOWER, B));
                self.store_quadword(A, LOWER, mask);
            }
            0x64 => {
                self.ops.extend([Op::Load(A, slot::P), Op::Splat(LOWER, A)]);
                self.store_masked(slot::VF + 2 * t, LOWER, mask, 0);
            }
            0x68 | 0x69 => {
                let from = if function == 0x68 { slot::TOP } else { slot::ITOP };
                self.ops.push(Op::Load(A, from));
                self.and(A, 0x3ff, B);
                self.set_vi(t & 0xf, A);
            }
            0x6c => {
                self.load_vi(A, s);
                self.ops.extend([Op::Const(B, 1), Op::Add(A, B), Op::Store(slot::KICK_PENDING, A)]);
            }
            // WAITQ, WAITP and undefined codes.
            _ => {}
        }
    }

    /// Sets the pending FDIV status bits to `bits` (a temporary).
    fn fdiv_flags(&mut self, bits: Temp) {
        self.ops.push(Op::Load(A, slot::PENDING_STATUS));
        debug_assert!(!self.pending_lazy, "settled before the operation");
        self.and(A, !0x30 & 0xffff, F);
        self.ops.extend([Op::Or(A, bits), Op::Store(slot::PENDING_STATUS, A)]);
    }

    /// `DIV` (`Q = fs / ft`) and `RSQRT` (`Q = fs / sqrt(|ft|)`).
    fn divide(&mut self, s: usize, fsf: usize, t: usize, ftf: usize, root: bool) {
        let nonzero = self.label();
        let done = self.label();
        self.load_field(C, s, fsf);
        self.load_field(D, t, ftf);
        self.ops.push(Op::Move(B, D));
        self.and(B, 0x7f80_0000, F);
        self.ops.push(Op::JumpIfNotZero(B, nonzero));
        // ft is zero: invalid if fs is too, else divide by zero; Q is the
        // largest value with the sign of fs ^ ft.
        self.ops.push(Op::Move(B, C));
        self.and(B, 0x7f80_0000, F);
        self.equals(B, 0);
        // B = 1 (invalid): 0x10, else 0x20.
        self.ops.extend([Op::Const(F, 1), Op::Xor(B, F), Op::ShiftLeft(B, 4), Op::Const(F, 0x10)]);
        self.ops.push(Op::Add(B, F));
        self.fdiv_flags(B);
        self.ops.extend([Op::Move(A, C), Op::Xor(A, D)]);
        self.and(A, 0x8000_0000, F);
        self.ops.extend([Op::Const(F, u64::from(crate::float::MAX)), Op::Or(A, F)]);
        self.ops.extend([Op::Store(slot::PENDING_Q, A), Op::Jump(done), Op::Label(nonzero)]);
        // Invalid for the root of a negative number.
        if root {
            self.ops.extend([Op::Move(B, D), Op::ShiftRight(B, 31), Op::ShiftLeft(B, 4)]);
        } else {
            self.ops.push(Op::Const(B, 0));
        }
        self.fdiv_flags(B);
        self.ops.extend([Op::Splat(FS, C), Op::Splat(SECOND, D)]);
        self.clamp(FS);
        self.clamp(SECOND);
        if root {
            self.ops.extend([
                Op::MoveVector(WORK, SIGN),
                Op::Lanes(Lanes::AndNot, WORK, SECOND),
                Op::Lanes(Lanes::FloatSqrt, SECOND, WORK),
            ]);
        }
        self.ops.push(Op::Lanes(Lanes::FloatDiv, FS, SECOND));
        self.clamp(FS);
        self.ops.extend([Op::Extract(A, FS, 0), Op::Store(slot::PENDING_Q, A), Op::Label(done)]);
    }

    /// `SQRT`: `Q = sqrt(|ft|)`, invalid for a negative `ft`.
    fn square_root(&mut self, t: usize, ftf: usize) {
        self.load_field(D, t, ftf);
        // f(t) < 0: the sign, with an exponent (a zero is not negative).
        self.ops.extend([Op::Move(B, D), Op::ShiftRight(B, 31), Op::Move(C, D)]);
        self.and(C, 0x7f80_0000, F);
        self.nonzero(C);
        self.ops.extend([Op::And(B, C), Op::ShiftLeft(B, 4)]);
        self.fdiv_flags(B);
        self.ops.push(Op::Splat(SECOND, D));
        self.clamp(SECOND);
        self.ops.extend([
            Op::MoveVector(WORK, SIGN),
            Op::Lanes(Lanes::AndNot, WORK, SECOND),
            Op::Lanes(Lanes::FloatSqrt, SECOND, WORK),
        ]);
        self.clamp(SECOND);
        self.ops.extend([Op::Extract(A, SECOND, 0), Op::Store(slot::PENDING_Q, A)]);
    }
}
