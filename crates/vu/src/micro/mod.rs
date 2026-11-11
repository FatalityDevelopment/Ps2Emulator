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

mod lower;
mod macro_mode;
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
}

/// What the interpreter derives from each micro memory instruction pair,
/// remembered with the words it was derived from: a pair rewritten since
/// (by `MPG` or the EE) no longer matches and is decoded again, so writes
/// need no invalidation.
#[derive(Clone, Default)]
struct DecodeCache(Vec<Decoded>);

#[derive(Debug, Clone, Copy)]
struct Decoded {
    words: Option<(u32, u32)>,
    /// Executes the upper operation.
    upper_handler: upper::Handler,
    upper: pipeline::OpInfo,
    lower: pipeline::OpInfo,
    /// The VF fields the pair reads, and those its FMAC operations write
    /// (for the stalls).
    reads: pipeline::FieldSet,
    writes: pipeline::FieldSet,
    /// The VF register the lower operation writes, and whether it writes
    /// the clip flags (for the pair conflict check).
    lower_vf: Option<usize>,
    lower_clip: bool,
}

impl Decoded {
    fn new(lower: u32, upper: u32) -> Self {
        let immediate = upper & (1 << 31) != 0;
        let upper_info = pipeline::upper_info(upper);
        let lower_info =
            if immediate { pipeline::OpInfo::default() } else { pipeline::lower_info(lower) };
        Self {
            words: Some((lower, upper)),
            upper_handler: upper::handler(upper),
            upper: upper_info,
            lower: lower_info,
            reads: pipeline::reads(&upper_info, &lower_info),
            writes: pipeline::writes(&upper_info, &lower_info),
            lower_vf: lower::vf_destination(lower),
            lower_clip: lower::writes_clip(lower),
        }
    }

    /// A slot nothing has been decoded into yet (it matches no pair).
    fn empty() -> Self {
        Self { words: None, ..Self::new(0, 0) }
    }
}

impl std::fmt::Debug for DecodeCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "DecodeCache({} pairs)", self.0.len())
    }
}

impl DecodeCache {
    /// The decoded pair `(lower, upper)` at byte address `pc` of a micro
    /// memory of `size` bytes.
    #[inline]
    fn get(&mut self, pc: u32, size: usize, lower: u32, upper: u32) -> &Decoded {
        if self.0.len() != size / 8 {
            self.0 = vec![Decoded::empty(); size / 8];
        }
        let entry = &mut self.0[(pc / 8) as usize % (size / 8)];
        if entry.words != Some((lower, upper)) {
            *entry = Decoded::new(lower, upper);
        }
        entry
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
    pub fn run(&mut self, memory: &mut VuMemory, budget: u64, out: &mut Vec<VuOutput>) -> u64 {
        // The cache is lent to the loop so a decoded pair can be used in
        // place while the rest of the unit is modified.
        let mut cache = std::mem::take(&mut self.decoded);
        let mut executed = 0;
        while self.running && executed < budget && out.is_empty() {
            self.step(memory, &mut cache, out);
            executed += 1;
        }
        self.decoded = cache;
        self.cycles += executed;
        executed
    }

    /// Executes one instruction pair.
    fn step(&mut self, memory: &mut VuMemory, cache: &mut DecodeCache, out: &mut Vec<VuOutput>) {
        let pc = self.pc & (memory.micro.len() as u32 - 1);
        let word = |at: u32| {
            let at = at as usize;
            u32::from_le_bytes(memory.micro[at..at + 4].try_into().expect("4 bytes"))
        };
        let (lower, upper) = (word(pc), word(pc + 4));
        let last = self.ending;
        let kick = self.kick.take();
        self.ending = upper & (1 << 30) != 0;
        self.pc = self.delayed_branch.take().unwrap_or(pc + 8);

        let immediate = upper & (1 << 31) != 0;
        let decoded = cache.get(pc, memory.micro.len(), lower, upper);
        let (upper_info, lower_info) = (&decoded.upper, &decoded.lower);
        self.pipeline.begin(decoded.reads, lower_info);
        self.write_back(false);

        let result = (decoded.upper_handler)(self, upper);
        if immediate {
            self.commit(result);
            self.i = lower;
        } else {
            let conflict = match (result.vf, decoded.lower_vf) {
                (Some((upper_reg, ..)), Some(lower_reg)) => upper_reg == lower_reg,
                _ => false,
            } || (result.clip.is_some() && decoded.lower_clip);
            if !conflict {
                self.lower(lower, pc, memory);
            }
            self.commit(result);
        }
        self.pipeline.enter(decoded.writes, upper_info, lower_info);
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
    for (k, slot) in target.iter_mut().enumerate() {
        if mask & (8 >> k) != 0 {
            *slot = value[k];
        }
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
