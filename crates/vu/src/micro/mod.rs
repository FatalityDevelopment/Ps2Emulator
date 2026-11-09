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
//! Timing is not modelled: every result, flag and `Q`/`P` value is visible
//! to the next instruction (programs that wait with `WAITQ`/`WAITP` or
//! stalls behave the same; programs reading stale `Q` or delayed flags on
//! purpose do not). Arithmetic rounds like the host rather than the VU's
//! round-toward-zero.

mod lower;
mod macro_mode;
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
    /// Z, S, U, O from the last FMAC operation.
    pub(super) const FMAC: u16 = 0x00f;
    /// Invalid (0/0, negative square root) and divide-by-zero, from FDIV.
    pub(super) const INVALID: u16 = 1 << 4;
    pub(super) const DIVIDE: u16 = 1 << 5;
    /// Sticky copies of the six bits above.
    pub(super) const STICKY_SHIFT: u32 = 6;
}

/// Something a microprogram asks the system to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VuOutput {
    /// `XGKICK`: send the GIF packet at this data memory quadword (PATH1).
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
    /// highest bit of each group.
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
    /// Pairs executed (diagnostics).
    pub cycles: u64,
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
            cycles: 0,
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

    /// Runs up to `budget` instruction pairs. Returns the number executed;
    /// the program has ended when [`Vu::running`] turns false.
    pub fn run(&mut self, memory: &mut VuMemory, budget: u64, out: &mut Vec<VuOutput>) -> u64 {
        let mut executed = 0;
        while self.running && executed < budget {
            self.step(memory, out);
            executed += 1;
        }
        self.cycles += executed;
        executed
    }

    /// Executes one instruction pair.
    fn step(&mut self, memory: &mut VuMemory, out: &mut Vec<VuOutput>) {
        let pc = self.pc & (memory.micro.len() as u32 - 1);
        let word = |at: u32| {
            let at = at as usize;
            u32::from_le_bytes(memory.micro[at..at + 4].try_into().expect("4 bytes"))
        };
        let (lower, upper) = (word(pc), word(pc + 4));
        let last = self.ending;
        self.ending = upper & (1 << 30) != 0;
        self.pc = self.delayed_branch.take().unwrap_or(pc + 8);

        let result = self.upper(upper);
        if upper & (1 << 31) != 0 {
            self.commit(result);
            self.i = lower;
        } else {
            let conflict = match (result.vf, lower::vf_destination(lower)) {
                (Some((upper_reg, ..)), Some(lower_reg)) => upper_reg == lower_reg,
                _ => false,
            } || (result.clip.is_some() && lower::writes_clip(lower));
            if !conflict {
                self.lower(lower, pc, memory, out);
            }
            self.commit(result);
        }
        self.vf[0] = [0, 0, 0, ONE];
        self.vi[0] = 0;
        if last {
            self.running = false;
        }
    }

    fn commit(&mut self, result: UpperResult) {
        if let Some((reg, mask, value)) = result.vf {
            write_masked(&mut self.vf[reg], mask, value);
        }
        if let Some((mask, value)) = result.acc {
            write_masked(&mut self.acc, mask, value);
        }
        if let Some(mac) = result.mac {
            self.mac = mac;
            let group = |shift: u32| u16::from((mac >> shift) & 0xf != 0);
            let fmac = group(0) | (group(4) << 1) | (group(8) << 2) | (group(12) << 3);
            self.status = (self.status & !status::FMAC) | fmac | (fmac << status::STICKY_SHIFT);
        }
        if let Some(clip) = result.clip {
            self.clip = clip;
        }
    }

    /// Sets the FDIV status bits (clearing the previous ones).
    fn set_fdiv_flags(&mut self, invalid: bool, divide: bool) {
        let bits = (u16::from(invalid) * status::INVALID) | (u16::from(divide) * status::DIVIDE);
        let current = status::INVALID | status::DIVIDE;
        self.status = (self.status & !current) | bits | (bits << status::STICKY_SHIFT);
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
