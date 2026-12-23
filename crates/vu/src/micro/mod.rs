//! VU micro mode: the reference interpreter for microprograms.
//!
//! Each 64-bit instruction holds an upper (FMAC) and a lower (integer,
//! load/store, branch, FDIV, EFU) operation that execute together. Pair
//! semantics follow PCSX2 (`VU1microInterp.cpp`): the lower operation reads
//! registers as they were before the pair, the upper result wins when both
//! write the same VF register (or both write the clip flag) and the lower
//! operation is then discarded; with the I bit the lower word is loaded
//! into `I` after the upper operation. Branches have one delay slot and
//! the E bit ends the program after the following pair.
//!
//! Flags, `Q` and `P` become visible with the hardware's latencies and
//! register hazards stall (see `pipeline`); VF and VI results themselves
//! are written at once, which is equivalent because a reader stalls until
//! they are due. An `XGKICK` packet is handed over after the pair that
//! follows it, which may still store into it (PCSX2's microVU does the
//! same); [`Vu::run`] returns there so the caller can read the packet
//! before the program reuses its buffer. Arithmetic rounds like the host
//! rather than the VU's round-toward-zero.
//!
//! Microprograms run in blocks whose timing is decided at compile time
//! (`block`), as native code where every pair of the block is supported
//! (`native`); the handlers here stay the reference both are tested
//! against.

mod block;
mod lower;
mod macro_mode;
mod native;
mod pipeline;
mod upper;

pub use macro_mode::{Vu1Request, control};

use crate::{VuMemory, float};

/// Instruction pairs a microprogram may run per start before it is
/// abandoned (a runaway program must not hang the emulator).
pub const MICRO_BUDGET: u64 = 1 << 24;

/// `1.0` in VF0.w.
const ONE: u32 = 0x3f80_0000;
/// Status flag bits.
mod status {
    /// Invalid (0/0, negative square root) and divide-by-zero, from FDIV.
    pub(super) const INVALID: u16 = 1 << 4;
    pub(super) const DIVIDE: u16 = 1 << 5;
}

/// Something a microprogram asks the system to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VuOutput {
    /// `XGKICK`: send the GIF packet at this data memory quadword (PATH1)
    /// now, before the program runs on.
    Kick(u32),
}

/// One vector unit's registers and execution state.
#[derive(Debug, Clone)]
pub struct Vu {
    /// Floating-point registers (VF0 reads `0, 0, 0, 1`).
    pub vf: [[u32; 4]; 32],
    /// Integer registers (VI0 reads 0).
    pub vi: [u16; 16],
    /// Accumulator.
    pub acc: [u32; 4],
    /// FDIV result.
    pub q: u32,
    /// EFU result (VU1).
    pub p: u32,
    /// Immediate register (loaded by the I bit).
    pub i: u32,
    /// Random number register.
    pub r: u32,
    /// MAC flags: zero (bits 0..4), sign, underflow, overflow; x is the
    /// highest bit of each group. Like `status`, `clip`, `q` and `p` this
    /// is the value programs can read now; newer results may still be in
    /// the pipeline.
    pub mac: u16,
    /// Status flags (12 bits).
    pub status: u16,
    /// Clip flags: four judgements of six bits.
    pub clip: u32,
    /// Program counter (byte address in micro memory).
    pub pc: u32,
    /// `TOP`/`ITOP` latched by the VIF (`XTOP`/`XITOP`).
    pub top: u32,
    /// See `top`.
    pub itop: u32,
    /// `CMSAR0`: start address for `VCALLMSR` (VU0, instruction units).
    pub cmsar0: u16,
    /// `FBRST`: the DE/TE enable bits that are kept (VU0 register).
    pub fbrst: u32,
    running: bool,
    /// Target of a branch taken by the previous pair.
    delayed_branch: Option<u32>,
    /// The previous pair had the E bit: this pair is the last.
    ending: bool,
    /// An `XGKICK` issued by the previous pair, delivered after this one.
    kick: Option<u32>,
    /// Pairs executed (diagnostics).
    pub cycles: u64,
    /// Results not yet visible and the stalls they cause.
    pipeline: pipeline::Pipeline,
    /// Timing information of the instruction pairs executed so far.
    decoded: DecodeCache,
    /// Compiled blocks (see `block`).
    blocks: block::Blocks,
    /// Their native code (see `native`); lent to [`Vu::run`] while it runs.
    native: Option<Box<native::Native>>,
}

// Decoded pairs and compiled code are caches, checked against micro
// memory (whose generation a load moves).
ps2_state::fields!(Vu {
    vf,
    vi,
    acc,
    q,
    p,
    i,
    r,
    mac,
    status,
    clip,
    pc,
    top,
    itop,
    cmsar0,
    fbrst,
    running,
    delayed_branch,
    ending,
    kick,
    cycles,
    pipeline,
});

/// What the interpreter derives from each micro memory instruction pair:
/// everything that depends only on its two words, so executing it decides
/// nothing that was decided before.
#[derive(Debug, Clone, Copy)]
struct Decoded {
    lower_word: u32,
    upper_word: u32,
    /// Executes the upper operation.
    upper_handler: upper::Handler,
    /// Executes the lower operation, with its fields.
    lower_handler: lower::Handler,
    lower_fields: lower::Fields,
    /// The lower operation runs: there is no I bit (which makes the lower
    /// word an immediate) and it does not write what the upper operation
    /// writes (the upper result wins and the lower operation is dropped).
    runs_lower: bool,
    /// The I bit.
    immediate: bool,
    /// The E bit: the next pair is the program's last.
    ends: bool,
    upper: pipeline::OpInfo,
    lower: pipeline::OpInfo,
    /// The VF fields the pair reads, and those its FMAC operations write
    /// (for the stalls).
    reads: pipeline::FieldSet,
    writes: pipeline::FieldSet,
}

impl Decoded {
    fn new(lower: u32, upper: u32) -> Self {
        let immediate = upper & (1 << 31) != 0;
        let upper_info = pipeline::upper_info(upper);
        let mut lower_info =
            if immediate { pipeline::OpInfo::default() } else { pipeline::lower_info(lower) };
        // The upper operation's VF destination is known from its encoding
        // (register 0 never conflicts: the lower one never targets it).
        let upper_vf = upper_info.vf_write.0;
        let conflict = lower::vf_destination(lower).is_some_and(|t| t == usize::from(upper_vf))
            || (upper_info.writes_clip && lower::writes_clip(lower));
        if conflict {
            // (LQI and LQD: the operation is dropped, its VI write too.)
            lower_info.vi_late = 0;
        }
        Self {
            lower_word: lower,
            upper_word: upper,
            upper_handler: upper::handler(upper),
            lower_handler: lower::handler(lower),
            lower_fields: lower::Fields::decode(lower),
            runs_lower: !immediate && !conflict,
            immediate,
            ends: upper & (1 << 30) != 0,
            upper: upper_info,
            lower: lower_info,
            reads: pipeline::reads(&upper_info, &lower_info),
            writes: pipeline::writes(&upper_info, &lower_info),
        }
    }

    /// The lower operation is a branch or jump: the pair after it (its
    /// delay slot) ends a straight run.
    fn branches(&self) -> bool {
        !self.immediate && (0x20..=0x2f).contains(&(self.lower_word >> 25))
    }
}

/// The decoded pairs of micro memory, one slot per pair.
///
/// A slot records the memory generation it was last checked in
/// ([`VuMemory::micro_generation`]). While memory is not written, a slot
/// of the current generation is used without looking at memory at all;
/// after a write, a slot is checked against its words once (and decoded
/// again only if they changed). Writes therefore need no invalidation and
/// the run loop never reads micro memory.
#[derive(Clone, Default)]
struct DecodeCache(Vec<Slot>);

#[derive(Clone, Copy)]
struct Slot {
    /// The memory generation the slot was last checked in, `None` before
    /// anything was decoded into it.
    generation: Option<u64>,
    decoded: Decoded,
}

impl std::fmt::Debug for DecodeCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "DecodeCache({} pairs)", self.0.len())
    }
}

impl DecodeCache {
    /// The decoded pair at byte address `pc` (already wrapped to memory).
    #[inline]
    fn get(&mut self, pc: u32, memory: &VuMemory) -> &Decoded {
        let pairs = memory.micro().len() / 8;
        if self.0.len() != pairs {
            let empty = Slot { generation: None, decoded: Decoded::new(0, 0) };
            self.0 = vec![empty; pairs];
        }
        let index = (pc / 8) as usize & (pairs - 1);
        let generation = memory.micro_generation();
        if self.0[index].generation != Some(generation) {
            self.check(index, memory);
        }
        &self.0[index].decoded
    }

    /// Brings slot `index` up to date with memory.
    #[cold]
    #[inline(never)]
    fn check(&mut self, index: usize, memory: &VuMemory) {
        let (lower, upper) = memory.micro_pair(index);
        let slot = &mut self.0[index];
        let same = slot.decoded.lower_word == lower && slot.decoded.upper_word == upper;
        if slot.generation.is_none() || !same {
            slot.decoded = Decoded::new(lower, upper);
        }
        slot.generation = Some(memory.micro_generation());
    }
}

impl Default for Vu {
    fn default() -> Self {
        let mut vf = [[0; 4]; 32];
        vf[0][3] = ONE;
        Self {
            vf,
            vi: [0; 16],
            acc: [0; 4],
            q: 0,
            p: 0,
            i: 0,
            r: ONE,
            mac: 0,
            status: 0,
            clip: 0,
            pc: 0,
            top: 0,
            itop: 0,
            cmsar0: 0,
            fbrst: 0,
            running: false,
            delayed_branch: None,
            ending: false,
            kick: None,
            cycles: 0,
            pipeline: pipeline::Pipeline::default(),
            decoded: DecodeCache::default(),
            blocks: block::Blocks::default(),
            native: Some(Box::default()),
        }
    }
}

/// An upper operation's result, committed after the lower operation ran.
#[derive(Debug, Clone, Copy, Default)]
struct UpperResult {
    /// VF register, field mask (x = bit 3) and value.
    vf: Option<(usize, u8, [u32; 4])>,
    /// Accumulator field mask and value.
    acc: Option<(u8, [u32; 4])>,
    /// New MAC flags (updates the status flag too).
    mac: Option<u16>,
    /// New clip flags.
    clip: Option<u32>,
}

impl Vu {
    /// Turns native code for blocks on (the default) or off: off, every
    /// pair runs through the interpreter's handlers (the reference).
    pub fn set_native(&mut self, enabled: bool) {
        if !enabled {
            if let Some(mut native) = self.native.take() {
                native.leave(self);
            }
        } else if self.native.is_none() {
            self.native = Some(Box::default());
        }
    }

    /// Whether a microprogram is running.
    pub fn running(&self) -> bool {
        self.running
    }

    /// Starts a microprogram at `pc` (in 64-bit instruction units), or
    /// continues at the current PC (`MSCNT`).
    pub fn start(&mut self, pc: Option<u32>) {
        if let Some(pc) = pc {
            self.pc = pc * 8;
        }
        self.running = true;
        self.delayed_branch = None;
        self.ending = false;
    }

    /// Runs up to `budget` instruction pairs, stopping early when the
    /// program produces output: handle it and call again while
    /// [`Vu::running`] is true. Returns the number of pairs executed.
    ///
    /// Pairs run in compiled blocks (see `block`), each exactly as
    /// [`Vu::step`] would run it, as native code where the block has it
    /// (see `native`).
    pub fn run(&mut self, memory: &mut VuMemory, budget: u64, out: &mut Vec<VuOutput>) -> u64 {
        self.run_until(memory, budget, out, |_, out| out.is_empty())
    }

    /// Runs up to `budget` instruction pairs like [`Vu::run`], but hands
    /// each `XGKICK` to `kick` (with data memory as the program left it)
    /// when it is due and runs on. The unit stays where native code keeps
    /// it from one kick to the next, so this is the faster way to run a
    /// program that kicks often. Returns the number of pairs executed.
    pub fn run_kicking(
        &mut self,
        memory: &mut VuMemory,
        budget: u64,
        out: &mut Vec<VuOutput>,
        mut kick: impl FnMut(&VuMemory, u32),
    ) -> u64 {
        let mut deliver = |memory: &mut VuMemory, out: &mut Vec<VuOutput>| {
            for VuOutput::Kick(address) in out.drain(..) {
                kick(memory, address);
            }
            true
        };
        let executed = self.run_until(memory, budget, out, &mut deliver);
        deliver(memory, out);
        executed
    }

    /// The loop of [`Vu::run`]: before each block, `deliver` handles the
    /// output so far and says whether to go on.
    #[inline(always)]
    fn run_until(
        &mut self,
        memory: &mut VuMemory,
        budget: u64,
        out: &mut Vec<VuOutput>,
        mut deliver: impl FnMut(&mut VuMemory, &mut Vec<VuOutput>) -> bool,
    ) -> u64 {
        // The caches are lent to the loop so a decoded pair can be used in
        // place while the rest of the unit is modified.
        let mut cache = std::mem::take(&mut self.decoded);
        let mut blocks = std::mem::take(&mut self.blocks);
        let mut native = self.native.take();
        let mask = memory.micro().len() as u32 - 1;
        let mut executed = 0;
        // The block just run to its end: the next one follows it.
        let mut after: Option<usize> = None;
        // The exit native code last left through unlinked, if the next
        // block runs natively right after it.
        let mut link = None;
        if let Some(code) = native.as_deref_mut() {
            code.check_links(memory.micro_generation());
        }
        let mut epoch = blocks.epoch();
        while self.running && executed < budget && deliver(memory, out) {
            let pc = self.pc & mask;
            let pipeline = match &native {
                Some(native) => native.pipeline(&self.pipeline),
                None => &self.pipeline,
            };
            let index = match after.take() {
                Some(from) => blocks.successor(from, pc, pipeline, memory, &mut cache),
                None => blocks.find(pc, pipeline, memory, &mut cache),
            };
            if blocks.epoch() != epoch {
                // Native code may still name blocks by their old indices.
                epoch = blocks.epoch();
                if let Some(code) = native.as_deref_mut() {
                    code.drop_links();
                }
            }
            if let (Some(index), Some(code)) = (index, native.as_deref_mut()) {
                let block = blocks.get_mut(index);
                let left = budget - executed;
                if left >= block.pairs.len() as u64 && native::Native::can_enter(self) {
                    let pc = block.pc;
                    let from = link.take();
                    let ran = code.run(
                        &mut block.native,
                        &block.pairs,
                        pc,
                        index,
                        self,
                        memory,
                        left,
                        from,
                    );
                    if let Some(ran) = ran {
                        executed += ran.pairs;
                        let (last, exit) = ran.last;
                        let last_block = blocks.get(last);
                        let exits = last_block.native.exits().expect("native code ran");
                        let exit = &exits[exit];
                        code.left_through(exit);
                        link = ran.link;
                        (self.pc, self.delayed_branch) = code.next_pc(exit);
                        self.ending = exit.ending;
                        let (now, pending) = code.take_kicks();
                        out.extend(now.map(VuOutput::Kick));
                        self.kick = pending;
                        if exit.ends_program {
                            code.leave(self);
                            self.write_back(true);
                            self.running = false;
                            out.extend(self.kick.take().map(VuOutput::Kick));
                        }
                        after = (exit.pairs == last_block.pairs.len()).then_some(last);
                        continue;
                    }
                }
            }
            // The interpreter's handlers work on the unit itself, and a
            // block run by them is no successor to link to.
            link = None;
            if let Some(code) = native.as_deref_mut() {
                code.leave(self);
            }
            let Some(index) = index else {
                self.step(memory, &mut cache, out);
                executed += 1;
                continue;
            };
            let block = blocks.get(index);
            let last = block.pairs.len() - 1;
            for (n, (decoded, timing)) in block.pairs.iter().enumerate() {
                let at = block.pc + 8 * n as u32;
                self.execute(decoded, at, memory, out, |pipeline, visible| {
                    // The decisions made at compile time are those the
                    // interpreter would make now.
                    #[cfg(debug_assertions)]
                    debug_assert_eq!(
                        pipeline.clone().schedule(
                            decoded.reads,
                            decoded.writes,
                            &decoded.upper,
                            &decoded.lower
                        ),
                        *timing,
                        "pair timing at {at:#x}"
                    );
                    pipeline.replay(timing, visible);
                });
                executed += 1;
                if n == last {
                    // (Unless the program ended, which empties the pipeline.)
                    #[cfg(debug_assertions)]
                    debug_assert!(!self.running || self.pipeline.key() == block.exit());
                    after = Some(index);
                } else if !self.running
                    || executed >= budget
                    || !out.is_empty()
                    || self.pc != at + 8
                {
                    break;
                }
            }
        }
        if let Some(code) = native.as_deref_mut() {
            code.leave(self);
        }
        self.decoded = cache;
        self.blocks = blocks;
        self.native = native;
        self.cycles += executed;
        executed
    }

    /// Executes one instruction pair, deciding its timing as it goes (the
    /// reference for blocks).
    #[inline]
    fn step(&mut self, memory: &mut VuMemory, cache: &mut DecodeCache, out: &mut Vec<VuOutput>) {
        let pc = self.pc & (memory.micro().len() as u32 - 1);
        let decoded = cache.get(pc, memory);
        self.execute(decoded, pc, memory, out, |pipeline, visible| {
            pipeline.begin(decoded.reads, &decoded.lower);
            pipeline.write_back(visible);
        });
    }

    /// Executes `decoded`, the pair at byte address `pc`. `timing` starts
    /// its cycle and writes back the results due (see `pipeline`).
    #[inline(always)]
    fn execute(
        &mut self,
        decoded: &Decoded,
        pc: u32,
        memory: &mut VuMemory,
        out: &mut Vec<VuOutput>,
        timing: impl FnOnce(&mut pipeline::Pipeline, &mut pipeline::Visible<'_>),
    ) {
        let last = self.ending;
        let kick = self.kick.take();
        self.ending = decoded.ends;
        self.pc = self.delayed_branch.take().unwrap_or(pc + 8);

        let mut visible = pipeline::Visible {
            mac: &mut self.mac,
            status: &mut self.status,
            clip: &mut self.clip,
            q: &mut self.q,
            p: &mut self.p,
        };
        timing(&mut self.pipeline, &mut visible);

        let result = (decoded.upper_handler)(self, decoded.upper_word);
        if decoded.runs_lower {
            (decoded.lower_handler)(self, &decoded.lower_fields, pc, memory);
        }
        self.commit(result);
        if decoded.immediate {
            self.i = decoded.lower_word;
        }
        self.pipeline.enter(decoded.writes, &decoded.upper, &decoded.lower);
        self.vf[0] = [0, 0, 0, ONE];
        self.vi[0] = 0;
        out.extend(kick.map(VuOutput::Kick));
        if last {
            self.write_back(true);
            self.running = false;
            out.extend(self.kick.take().map(VuOutput::Kick));
        }
    }

    /// Writes back the pipeline results that are due, or all of them
    /// (`everything`: the program ended, or macro mode, where each
    /// operation completes before the next).
    fn write_back(&mut self, everything: bool) {
        let mut visible = pipeline::Visible {
            mac: &mut self.mac,
            status: &mut self.status,
            clip: &mut self.clip,
            q: &mut self.q,
            p: &mut self.p,
        };
        if everything {
            self.pipeline.finish(&mut visible);
        } else {
            self.pipeline.write_back(&mut visible);
        }
    }

    /// Completes a macro-mode operation (`upper`, or a lower one in its
    /// micro-mode encoding): its flags and `Q` are visible to the EE at
    /// once.
    fn settle_macro(&mut self, op: u32, upper: bool) {
        if upper && self.pipeline.is_empty() {
            let mut visible = pipeline::Visible {
                mac: &mut self.mac,
                status: &mut self.status,
                clip: &mut self.clip,
                q: &mut self.q,
                p: &mut self.p,
            };
            self.pipeline.complete_upper(op, &mut visible);
            return;
        }
        let none = pipeline::OpInfo::default();
        // Nothing stays in flight between macro operations, so the fields
        // written need not be tracked.
        if upper {
            self.pipeline.enter(0, &pipeline::upper_info(op), &none);
        } else {
            self.pipeline.enter(0, &none, &pipeline::lower_info(op));
        }
        self.write_back(true);
    }

    /// Sets the registers a program reads and the pipeline's idea of them
    /// (control register writes).
    fn set_flags(&mut self, status: u16, clip: u32, q: u32) {
        (self.status, self.clip, self.q) = (status, clip, q);
        let pending = &mut self.pipeline.pending;
        (pending.status, pending.clip, pending.q) = (status, clip, q);
    }

    /// Writes a VI register that a branch in the next instruction must
    /// still see unchanged.
    fn set_vi_late(&mut self, reg: usize, value: u16) {
        let reg = reg & 0xf;
        if reg != 0 {
            self.pipeline.backup_vi(reg, self.vi[reg]);
            self.vi[reg] = value;
        }
    }

    /// A VI register as a conditional branch sees it.
    fn branch_vi(&self, reg: usize) -> u16 {
        let reg = reg & 0xf;
        self.pipeline.branch_vi(reg).unwrap_or(self.vi[reg])
    }

    fn commit(&mut self, result: UpperResult) {
        if let Some((reg, mask, value)) = result.vf {
            write_masked(&mut self.vf[reg], mask, value);
        }
        if let Some((mask, value)) = result.acc {
            write_masked(&mut self.acc, mask, value);
        }
        // Flags go through the FMAC pipeline (see `pipeline`).
        let pending = &mut self.pipeline.pending;
        if let Some(mac) = result.mac {
            pending.mac = mac;
            let group = |shift: u32| u16::from((mac >> shift) & 0xf != 0);
            // As in PCSX2, a new FMAC result replaces the pending status.
            pending.status = group(0) | (group(4) << 1) | (group(8) << 2) | (group(12) << 3);
        }
        if let Some(clip) = result.clip {
            pending.clip = clip;
        }
    }

    /// Sets the pending FDIV status bits (clearing the previous ones).
    fn set_fdiv_flags(&mut self, invalid: bool, divide: bool) {
        let bits = (u16::from(invalid) * status::INVALID) | (u16::from(divide) * status::DIVIDE);
        let pending = &mut self.pipeline.pending;
        pending.status = (pending.status & !(status::INVALID | status::DIVIDE)) | bits;
    }
}

/// Writes the fields of `value` selected by `mask` (x = bit 3).
fn write_masked(target: &mut [u32; 4], mask: u8, value: [u32; 4]) {
    // Without branches: which fields a program writes is unpredictable.
    for (k, slot) in target.iter_mut().enumerate() {
        let chosen = 0u32.wrapping_sub(u32::from(mask >> (3 - k)) & 1);
        *slot = (*slot & !chosen) | (value[k] & chosen);
    }
}

/// The destination field mask of an instruction (bits 21..25, x highest).
fn field_mask(op: u32) -> u8 {
    ((op >> 21) & 0xf) as u8
}

/// `operand` as an f32 (shorthand).
fn f(bits: u32) -> f32 {
    float::operand(bits)
}

#[cfg(test)]
mod tests;
