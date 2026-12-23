//! VU pipeline timing: when results become visible.
//!
//! Microprograms are written against the hardware's latencies and many
//! depend on them, so the interpreter follows PCSX2's model (`VUops.cpp`,
//! `VU1microInterp.cpp`):
//!
//! - **Flags.** An operation in the FMAC pipeline leaves the MAC, status
//!   and clip flags it computed in [`Pending`]; they reach the registers
//!   that `FMAND`, `FSAND`, `FCAND`, ... read four cycles later. A vertex
//!   loop tests the clip flags of the `CLIP` issued four instructions
//!   earlier, not the latest one.
//! - **`Q` and `P`.** `DIV`/`SQRT` take 7 cycles, `RSQRT` 13 and the EFU
//!   operations 11 to 54. Until then `MULq`, `MFP`, ... still see the old
//!   value: loops start the divide for one vertex and use the quotient of
//!   the previous one.
//! - **Stalls.** Reading a VF field written less than four cycles ago,
//!   starting an FDIV/EFU operation while one runs (or `WAITQ`/`WAITP`),
//!   and branching on a VI register loaded by `ILW`/`ILWR` less than four
//!   cycles ago all wait, which moves every later deadline.
//! - **Integer writes and branches.** A conditional branch right after an
//!   instruction that wrote one of its VI operands still sees the old
//!   value ([`ViBackup`]).
//!
//! Everything pending is applied when a program ends, and at once in
//! macro mode.

use std::collections::VecDeque;

use super::field_mask;

/// Cycles until an FMAC result (register fields and flags) is visible.
const FMAC_LATENCY: u64 = 4;
/// Pairs the FMAC pipeline holds at once.
const FMAC_SLOTS: usize = FMAC_LATENCY as usize;
/// Instructions a VI write stays invisible to branches, counting the
/// writer itself.
pub(super) const VI_BACKUP_CYCLES: u8 = 2;

/// Which pipeline an operation goes through.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum Pipe {
    #[default]
    None,
    Fmac,
    Fdiv,
    Efu,
    Ialu,
    Branch,
}

/// A VF register and the fields of it an operation touches (register 0
/// means none: VF0 is constant and never waited for).
type Fields = (u8, u8);

/// What the timing model needs to know about one operation.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct OpInfo {
    pub(super) pipe: Pipe,
    pub(super) vf_write: Fields,
    vf_read: [Fields; 2],
    /// The operation sets the clip flags (`CLIP`, `FCSET`).
    pub(super) writes_clip: bool,
    /// The operation sets the sticky status flags (`FSSET`).
    pub(super) writes_status: bool,
    /// FDIV/EFU latency, or the delay before a loaded VI register can be
    /// branched on.
    cycles: u8,
    /// FDIV/EFU: starts an operation (`WAITQ`/`WAITP` only wait).
    pub(super) starts: bool,
    /// VI registers written (IALU) or tested (branches), as a bit mask.
    vi: u16,
    /// The VI register the operation writes late, so that a branch in the
    /// next pair still sees its old value ([`Pipeline::backup_vi`]); 0 for
    /// none.
    pub(super) vi_late: u8,
}

impl OpInfo {
    fn fmac(vf_write: Fields, vf_read: [Fields; 2]) -> Self {
        Self { pipe: Pipe::Fmac, vf_write, vf_read, ..Self::default() }
    }
}

/// Timing information for an upper operation.
pub(super) fn upper_info(op: u32) -> OpInfo {
    let mask = field_mask(op);
    let fd = ((op >> 6) & 0x1f) as u8;
    let fs = (((op >> 11) & 0x1f) as u8, mask);
    let ft = ((op >> 16) & 0x1f) as u8;
    let broadcast = (ft, 8 >> (op & 3));
    let none = (0, 0);
    let function = op & 0x3f;
    if function < 0x3c {
        return match function {
            // ADD, SUB, MADD, MSUB, MAX, MINI, MUL with a broadcast field.
            0x00..=0x1b => OpInfo::fmac((fd, mask), [fs, broadcast]),
            // The Q and I forms.
            0x1c..=0x27 => OpInfo::fmac((fd, mask), [fs, none]),
            0x28..=0x2d | 0x2f => OpInfo::fmac((fd, mask), [fs, (ft, mask)]),
            // OPMSUB.
            0x2e => OpInfo::fmac((fd, 0xe), [(fs.0, 0xe), (ft, 0xe)]),
            _ => OpInfo::default(),
        };
    }
    match ((op >> 4) & 0x7c) | (op & 3) {
        // To the accumulator, which is not waited for.
        0x00..=0x0f | 0x18..=0x1b => OpInfo::fmac(none, [fs, broadcast]),
        // ITOF, FTOI, ABS: ft = f(fs).
        0x10..=0x17 | 0x1d => OpInfo::fmac((ft, mask), [fs, none]),
        0x1c | 0x1e | 0x20..=0x27 => OpInfo::fmac(none, [fs, none]),
        0x1f => OpInfo { writes_clip: true, ..OpInfo::fmac(none, [(fs.0, 0xe), (ft, 0x1)]) },
        0x28..=0x2a | 0x2c | 0x2d => OpInfo::fmac(none, [fs, (ft, mask)]),
        // OPMULA.
        0x2e => OpInfo::fmac(none, [(fs.0, 0xe), (ft, 0xe)]),
        // NOP and undefined codes.
        _ => OpInfo::default(),
    }
}

/// Whether upper operation `op` enters the FMAC pipeline, and whether it
/// writes the clip flags: the part of [`upper_info`] macro mode needs.
fn upper_flags(op: u32) -> (bool, bool) {
    let function = op & 0x3f;
    if function < 0x3c {
        return (function < 0x30, false);
    }
    let index = ((op >> 4) & 0x7c) | (op & 3);
    (index < 0x2f && index != 0x2b, index == 0x1f)
}

/// The VI register lower operation `op` writes late, or 0
/// ([`OpInfo::vi_late`]).
fn vi_late(op: u32) -> u8 {
    let field = |shift: u32| ((op >> shift) & 0xf) as u8;
    let (t, s, d) = (field(16), field(11), field(6));
    match op >> 25 {
        0x08 | 0x09 => t, // IADDIU, ISUBIU
        0x40 => match op & 0x3f {
            0x30 | 0x31 | 0x34 | 0x35 => d, // IADD, ISUB, IAND, IOR
            0x32 => t,                      // IADDI
            0x3c..=0x3f => match ((op >> 4) & 0x7c) | (op & 3) {
                0x34 | 0x36 => s,        // LQI, LQD
                0x35 | 0x37 | 0x3c => t, // SQI, SQD, MTIR
                _ => 0,
            },
            _ => 0,
        },
        _ => 0,
    }
}

/// Timing information for a lower operation.
pub(super) fn lower_info(op: u32) -> OpInfo {
    OpInfo { vi_late: vi_late(op), ..lower_timing(op) }
}

fn lower_timing(op: u32) -> OpInfo {
    let mask = field_mask(op);
    let t = ((op >> 16) & 0x1f) as u8;
    let s = ((op >> 11) & 0x1f) as u8;
    let fsf = (s, 8 >> ((op >> 21) & 3));
    let ftf = (t, 8 >> ((op >> 23) & 3));
    let none = (0, 0);
    let vi = |r: u8| 1u16 << (r & 0xf);
    let flags = OpInfo::fmac(none, [none; 2]);
    let ialu = OpInfo { pipe: Pipe::Ialu, ..OpInfo::default() };
    let loaded = OpInfo { cycles: 4, vi: vi(t), ..ialu };
    let branch = |vi: u16| OpInfo { pipe: Pipe::Branch, vi, ..OpInfo::default() };
    let fdiv = |cycles: u8, vf_read: [Fields; 2]| OpInfo {
        pipe: Pipe::Fdiv,
        vf_read,
        cycles,
        starts: true,
        ..OpInfo::default()
    };
    let efu = |cycles: u8, read: Fields| OpInfo {
        pipe: Pipe::Efu,
        vf_read: [read, none],
        cycles,
        starts: true,
        ..OpInfo::default()
    };
    match op >> 25 {
        0x00 => OpInfo::fmac((t, mask), [none; 2]),      // LQ
        0x01 => OpInfo::fmac(none, [(s, mask), none]),   // SQ
        0x04 => loaded,                                  // ILW
        0x05 | 0x08 | 0x09 => ialu,                      // ISW, IADDIU, ISUBIU
        0x11 => OpInfo { writes_clip: true, ..flags },   // FCSET
        0x15 => OpInfo { writes_status: true, ..flags }, // FSSET
        // The flag tests.
        0x10 | 0x12..=0x14 | 0x16..=0x18 | 0x1a..=0x1c => flags,
        0x20 | 0x21 => branch(0),             // B, BAL
        0x24 | 0x25 => branch(vi(s)),         // JR, JALR
        0x28 | 0x29 => branch(vi(s) | vi(t)), // IBEQ, IBNE
        0x2c..=0x2f => branch(vi(s)),
        0x40 if op & 0x3c != 0x3c => ialu, // IADD, ISUB, IADDI, IAND, IOR
        0x40 => match ((op >> 4) & 0x7c) | (op & 3) {
            0x30 if t == 0 => OpInfo::default(),
            0x30 => OpInfo::fmac((t, mask), [(s, mask), none]), // MOVE
            // MR32 reads each field's neighbour.
            0x31 => OpInfo::fmac((t, mask), [(s, (mask >> 1) | ((mask << 3) & 8)), none]),
            0x34 | 0x36 | 0x3d | 0x40 | 0x41 | 0x64 => OpInfo::fmac((t, mask), [none; 2]),
            0x35 | 0x37 => OpInfo::fmac(none, [(s, mask), none]), // SQI, SQD
            0x38 => fdiv(7, [fsf, ftf]),                          // DIV
            0x39 => fdiv(7, [none, ftf]),                         // SQRT
            0x3a => fdiv(13, [fsf, ftf]),                         // RSQRT
            0x3b => OpInfo { pipe: Pipe::Fdiv, ..OpInfo::default() }, // WAITQ
            0x3c | 0x42 | 0x43 => OpInfo::fmac(none, [fsf, none]), // MTIR, RINIT, RXOR
            0x3e => loaded,                                       // ILWR
            0x3f | 0x68 | 0x69 => ialu,                           // ISWR, XTOP, XITOP
            0x70 => efu(11, (s, mask)),                           // ESADD
            0x71 | 0x72 => efu(18, (s, mask)),                    // ERSADD, ELENG
            0x73 => efu(24, (s, mask)),                           // ERLENG
            0x74 | 0x75 => efu(54, (s, mask)),                    // EATANxy, EATANxz
            0x76 => efu(12, (s, mask)),                           // ESUM
            0x78 | 0x7a => efu(12, fsf),                          // ESQRT, ERCPR
            0x79 => efu(18, fsf),                                 // ERSQRT
            0x7b => OpInfo { pipe: Pipe::Efu, ..OpInfo::default() }, // WAITP
            0x7c => efu(29, fsf),                                 // ESIN
            0x7d => efu(54, fsf),                                 // EATAN
            0x7e => efu(44, fsf),                                 // EEXP
            // XGKICK and undefined codes.
            _ => OpInfo::default(),
        },
        _ => OpInfo::default(),
    }
}

/// Flags and `Q`/`P` as the latest operations computed them, before they
/// are visible.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct Pending {
    pub(super) mac: u16,
    /// Z/S/U/O of the last FMAC operation (bits 0..4), I/D of the last
    /// FDIV (4..6) and the sticky bits of the last `FSSET` (6..12).
    pub(super) status: u16,
    pub(super) clip: u32,
    pub(super) q: u32,
    pub(super) p: u32,
}

/// The VF register fields an instruction pair reads or writes: bit
/// `4 * register + field` (w lowest, like the field mask). VF0 is constant
/// and never part of a write mask, so its bits never match.
pub(super) type FieldSet = u128;

fn field_set((register, mask): Fields) -> FieldSet {
    FieldSet::from(mask & 0xf) << (4 * u32::from(register & 0x1f))
}

/// The fields a pair must not read while they are still being computed.
pub(super) fn reads(upper: &OpInfo, lower: &OpInfo) -> FieldSet {
    let set = |info: &OpInfo| field_set(info.vf_read[0]) | field_set(info.vf_read[1]);
    set(upper) | set(lower)
}

/// The fields a pair's FMAC operations write.
pub(super) fn writes(upper: &OpInfo, lower: &OpInfo) -> FieldSet {
    let set = |info: &OpInfo| {
        let through_fmac = info.pipe == Pipe::Fmac && info.vf_write.0 != 0;
        if through_fmac { field_set(info.vf_write) } else { 0 }
    };
    set(upper) | set(lower)
}

/// One instruction pair in the FMAC pipeline, until its flags are
/// written back.
#[derive(Debug, Clone, Copy, Default)]
struct Fmac {
    start: u64,
    /// VF fields readable from `start + FMAC_LATENCY`.
    writes: FieldSet,
    writes_clip: bool,
    writes_status: bool,
    flags: Pending,
}

/// An FDIV or EFU operation in flight.
#[derive(Debug, Clone, Copy, Default)]
struct Timed {
    start: u64,
    cycles: u64,
    value: u32,
    status: u16,
}

/// The value a VI register had before the previous instruction wrote it.
#[derive(Debug, Clone, Copy, Default)]
struct ViBackup {
    register: usize,
    value: u16,
    cycles: u8,
}

/// What the timing decisions of the pairs that follow depend on: the
/// shape of the pipeline relative to the current cycle, without the
/// values in flight. Pipelines with the same key make the same decisions
/// for the same instruction pairs, so a block's timing is worked out once
/// per key (see `block`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub(super) struct TimingKey {
    /// Pairs in the FMAC pipeline, oldest first: cycles since they entered
    /// (capped at [`FMAC_LATENCY`], where they are due) and the fields
    /// they write. Above the age, whether the pair writes the clip flags
    /// ([`KEY_CLIP`]) and the sticky status flags ([`KEY_STATUS`]): no
    /// timing depends on those, but native code does.
    fmac: [(u8, FieldSet); FMAC_SLOTS],
    fmac_len: u8,
    /// Cycles until the FDIV and EFU results are due.
    fdiv: Option<u8>,
    efu: Option<u8>,
    /// Loaded VI registers branches wait for: cycles until usable, mask.
    loads: [(u8, u16); MAX_LOADS],
    loads_len: u8,
    /// The VI register the last pair wrote late, 0 for none: the next pair
    /// may still see its old value (for native code, as above).
    vi_late: u8,
}

const KEY_CLIP: u8 = 1 << 6;
const KEY_STATUS: u8 = 1 << 7;

/// `ILW`/`ILWR` results a key can describe (each waits four cycles and at
/// most one is issued per cycle, so four is all a program can have).
const MAX_LOADS: usize = 4;

/// The timing decisions for one instruction pair, made at block compile
/// time: what [`Pipeline::begin`] and [`Pipeline::write_back`] decide,
/// so [`Pipeline::replay`] only carries them out.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct PairTiming {
    /// Cycles the pair takes, stalls included.
    pub(super) elapsed: u32,
    /// The pair waits for the EFU (whose result is written a cycle early).
    shortens_efu: bool,
    /// Results written back before the pair executes.
    pub(super) fmac_retired: u8,
    pub(super) fdiv_retired: bool,
    pub(super) efu_retired: bool,
    loads_retired: u8,
}

/// The registers results are written back to.
pub(super) struct Visible<'a> {
    pub(super) mac: &'a mut u16,
    pub(super) status: &'a mut u16,
    pub(super) clip: &'a mut u32,
    pub(super) q: &'a mut u32,
    pub(super) p: &'a mut u32,
}

/// Pipeline state of one VU.
#[derive(Debug, Clone, Default)]
pub(super) struct Pipeline {
    /// Cycles executed, stalls included.
    cycle: u64,
    pub(super) pending: Pending,
    /// The pairs in the FMAC pipeline, oldest first, in a ring: at most
    /// one enters per cycle and each leaves after [`FMAC_LATENCY`] cycles.
    fmac: [Fmac; FMAC_SLOTS],
    fmac_head: usize,
    fmac_len: usize,
    fdiv: Option<Timed>,
    efu: Option<Timed>,
    /// `ILW`/`ILWR` results not yet usable by branches: (start, cycles,
    /// VI mask).
    loads: VecDeque<(u64, u64, u16)>,
    vi_backup: Option<ViBackup>,
}

ps2_state::fields!(Pending { mac, status, clip, q, p });
ps2_state::fields!(Fmac { start, writes, writes_clip, writes_status, flags });
ps2_state::fields!(Timed { start, cycles, value, status });
ps2_state::fields!(ViBackup { register, value, cycles });
ps2_state::fields!(Pipeline {
    cycle,
    pending,
    fmac,
    fmac_head,
    fmac_len,
    fdiv,
    efu,
    loads,
    vi_backup,
});

impl Pipeline {
    /// Starts the cycle of the next instruction pair and waits out the
    /// stalls of its operations. Returns the cycles the pair takes.
    ///
    /// `reads` are the VF fields the pair reads: it waits until no FMAC
    /// operation in flight still owes one of them.
    #[inline]
    pub(super) fn begin(&mut self, reads: FieldSet, lower: &OpInfo) -> u64 {
        let before = self.cycle;
        self.cycle += 1;
        for n in 0..self.fmac_len {
            let entry = &self.fmac[(self.fmac_head + n) % FMAC_SLOTS];
            if entry.writes & reads != 0 {
                self.cycle = self.cycle.max(entry.start + FMAC_LATENCY);
            }
        }
        match lower.pipe {
            Pipe::Fdiv => {
                if let Some(fdiv) = self.fdiv {
                    self.cycle = self.cycle.max(fdiv.start + fdiv.cycles);
                }
            }
            Pipe::Efu => {
                // The stall ends a cycle before P is written, but nothing
                // can read P in that cycle, so PCSX2 writes it early.
                if let Some(efu) = self.efu.as_mut() {
                    efu.cycles -= 1;
                    self.cycle = self.cycle.max(efu.start + efu.cycles);
                }
            }
            Pipe::Branch => {
                let tested = |load: &&(u64, u64, u16)| load.2 & lower.vi != 0;
                if let Some(ready) = self.loads.iter().filter(tested).map(|l| l.0 + l.1).max() {
                    self.cycle = self.cycle.max(ready);
                }
            }
            Pipe::None | Pipe::Fmac | Pipe::Ialu => {}
        }
        let elapsed = self.cycle - before;
        if let Some(backup) = self.vi_backup.as_mut() {
            backup.cycles = backup.cycles.saturating_sub(elapsed.min(255) as u8);
        }
        elapsed
    }

    /// Writes back every result due by the current cycle.
    #[inline]
    pub(super) fn write_back(&mut self, visible: &mut Visible<'_>) {
        while self.fmac_len > 0 && self.cycle - self.fmac[self.fmac_head].start >= FMAC_LATENCY {
            apply_flags(&self.fmac[self.fmac_head], visible);
            self.fmac_head = (self.fmac_head + 1) % FMAC_SLOTS;
            self.fmac_len -= 1;
        }
        if self.fdiv.is_some_and(|e| self.cycle - e.start >= e.cycles) {
            apply_fdiv(self.fdiv.take().expect("checked above"), visible);
        }
        if self.efu.is_some_and(|e| self.cycle - e.start >= e.cycles) {
            *visible.p = self.efu.take().expect("checked above").value;
        }
        while self.loads.front().is_some_and(|&(start, cycles, _)| self.cycle - start >= cycles) {
            self.loads.pop_front();
        }
    }

    /// Enters the pair just executed into the pipelines; `writes` are the
    /// VF fields its FMAC operations write.
    #[inline]
    pub(super) fn enter(&mut self, writes: FieldSet, upper: &OpInfo, lower: &OpInfo) {
        if upper.pipe == Pipe::Fmac || lower.pipe == Pipe::Fmac {
            // Every caller writes back what is due between two pairs, so
            // a slot is free; were it not, the oldest pair gives way.
            debug_assert!(self.fmac_len < FMAC_SLOTS, "FMAC pipeline overflow");
            if self.fmac_len == FMAC_SLOTS {
                self.fmac_head = (self.fmac_head + 1) % FMAC_SLOTS;
                self.fmac_len -= 1;
            }
            self.fmac[(self.fmac_head + self.fmac_len) % FMAC_SLOTS] = Fmac {
                start: self.cycle,
                writes,
                writes_clip: upper.writes_clip || lower.writes_clip,
                writes_status: lower.writes_status,
                flags: self.pending,
            };
            self.fmac_len += 1;
        }
        if lower.starts {
            let timed = |value: u32| Timed {
                start: self.cycle,
                cycles: u64::from(lower.cycles),
                value,
                status: self.pending.status,
            };
            match lower.pipe {
                Pipe::Fdiv => self.fdiv = Some(timed(self.pending.q)),
                Pipe::Efu => self.efu = Some(timed(self.pending.p)),
                _ => {}
            }
        }
        if lower.pipe == Pipe::Ialu && lower.cycles > 0 {
            self.loads.push_back((self.cycle, u64::from(lower.cycles), lower.vi));
        }
    }

    /// The timing key of the current state, or `None` if it has more
    /// loads in flight than a key describes (not produced by programs).
    pub(super) fn key(&self) -> Option<TimingKey> {
        if self.loads.len() > MAX_LOADS {
            return None;
        }
        let mut key = TimingKey::default();
        let left = |start: u64, cycles: u64| {
            (start + cycles).saturating_sub(self.cycle).min(u64::from(u8::MAX)) as u8
        };
        for n in 0..self.fmac_len {
            let entry = &self.fmac[(self.fmac_head + n) % FMAC_SLOTS];
            let age = (self.cycle - entry.start).min(FMAC_LATENCY) as u8;
            let clip = if entry.writes_clip { KEY_CLIP } else { 0 };
            let status = if entry.writes_status { KEY_STATUS } else { 0 };
            key.fmac[n] = (age | clip | status, entry.writes);
        }
        key.fmac_len = self.fmac_len as u8;
        key.fdiv = self.fdiv.map(|t| left(t.start, t.cycles));
        key.efu = self.efu.map(|t| left(t.start, t.cycles));
        for (slot, &(start, cycles, mask)) in key.loads.iter_mut().zip(&self.loads) {
            *slot = (left(start, cycles), mask);
        }
        key.loads_len = self.loads.len() as u8;
        key.vi_late = self.vi_late();
        Some(key)
    }

    /// Runs a pair's timing on this pipeline, as [`Vu::step`] does around
    /// executing it, and returns the decisions it made (for a block's
    /// schedule). The values written back go nowhere.
    ///
    /// [`Vu::step`]: super::Vu
    pub(super) fn schedule(
        &mut self,
        reads: FieldSet,
        writes: FieldSet,
        upper: &OpInfo,
        lower: &OpInfo,
    ) -> PairTiming {
        let shortens_efu = lower.pipe == Pipe::Efu && self.efu.is_some();
        let elapsed = self.begin(reads, lower);
        let before = (self.fmac_len, self.fdiv.is_some(), self.efu.is_some(), self.loads.len());
        let (mut mac, mut status, mut clip, mut q, mut p) = (0, 0, 0, 0, 0);
        let mut nowhere =
            Visible { mac: &mut mac, status: &mut status, clip: &mut clip, q: &mut q, p: &mut p };
        self.write_back(&mut nowhere);
        let timing = PairTiming {
            elapsed: u32::try_from(elapsed).unwrap_or(u32::MAX),
            shortens_efu,
            fmac_retired: (before.0 - self.fmac_len) as u8,
            fdiv_retired: before.1 && self.fdiv.is_none(),
            efu_retired: before.2 && self.efu.is_none(),
            loads_retired: (before.3 - self.loads.len()) as u8,
        };
        self.enter(writes, upper, lower);
        if lower.vi_late != 0 {
            self.backup_vi(usize::from(lower.vi_late), 0);
        }
        timing
    }

    /// Carries out [`Pipeline::begin`] and [`Pipeline::write_back`] for a
    /// pair whose decisions were made in advance ([`Pipeline::schedule`]
    /// from the same [`TimingKey`]).
    #[inline]
    pub(super) fn replay(&mut self, timing: &PairTiming, visible: &mut Visible<'_>) {
        let elapsed = u64::from(timing.elapsed);
        self.cycle += elapsed;
        if timing.shortens_efu
            && let Some(efu) = self.efu.as_mut()
        {
            efu.cycles -= 1;
        }
        if let Some(backup) = self.vi_backup.as_mut() {
            backup.cycles = backup.cycles.saturating_sub(elapsed.min(255) as u8);
        }
        for _ in 0..timing.fmac_retired {
            apply_flags(&self.fmac[self.fmac_head], visible);
            self.fmac_head = (self.fmac_head + 1) % FMAC_SLOTS;
            self.fmac_len -= 1;
        }
        if timing.fdiv_retired
            && let Some(fdiv) = self.fdiv.take()
        {
            apply_fdiv(fdiv, visible);
        }
        if timing.efu_retired
            && let Some(efu) = self.efu.take()
        {
            *visible.p = efu.value;
        }
        for _ in 0..timing.loads_retired {
            self.loads.pop_front();
        }
    }

    /// Whether nothing is in flight.
    #[inline]
    pub(super) fn is_empty(&self) -> bool {
        self.fmac_len == 0 && self.fdiv.is_none() && self.efu.is_none() && self.loads.is_empty()
    }

    /// Completes upper operation `op`, just executed in macro mode with the
    /// pipeline empty: the same as [`Pipeline::enter`] and then
    /// [`Pipeline::finish`].
    #[inline]
    pub(super) fn complete_upper(&mut self, op: u32, visible: &mut Visible<'_>) {
        debug_assert!(self.is_empty());
        let (fmac, writes_clip) = upper_flags(op);
        if fmac {
            let entry = Fmac { writes_clip, flags: self.pending, ..Fmac::default() };
            apply_flags(&entry, visible);
        }
        self.vi_backup = None;
    }

    /// Writes back everything still in flight (end of a program, or after
    /// a macro-mode operation).
    pub(super) fn finish(&mut self, visible: &mut Visible<'_>) {
        if let Some(fdiv) = self.fdiv.take() {
            apply_fdiv(fdiv, visible);
        }
        if let Some(efu) = self.efu.take() {
            *visible.p = efu.value;
        }
        for n in 0..self.fmac_len {
            apply_flags(&self.fmac[(self.fmac_head + n) % FMAC_SLOTS], visible);
        }
        self.fmac_len = 0;
        self.loads.clear();
        self.vi_backup = None;
    }

    /// Remembers `register`'s `value` before a write that the next
    /// instruction's branch must not see. Back-to-back writes keep the
    /// value from before the first.
    pub(super) fn backup_vi(&mut self, register: usize, value: u16) {
        match self.vi_backup.as_mut() {
            Some(backup) if backup.cycles > 0 && backup.register == register => {
                backup.cycles = VI_BACKUP_CYCLES;
            }
            _ => {
                self.vi_backup = Some(ViBackup { register, value, cycles: VI_BACKUP_CYCLES });
            }
        }
    }

    /// The VI register whose old value the next pair may still see, or 0:
    /// one written by the last pair (every pair takes at least a cycle, so
    /// one written earlier is out of reach).
    pub(super) fn vi_late(&self) -> u8 {
        self.vi_backup.filter(|b| b.cycles == VI_BACKUP_CYCLES).map_or(0, |b| b.register as u8)
    }

    /// The value of `register` a conditional branch sees, if it is not
    /// the current one.
    pub(super) fn branch_vi(&self, register: usize) -> Option<u16> {
        self.vi_backup.filter(|b| b.cycles > 0 && b.register == register).map(|b| b.value)
    }
}

/// The pipeline as native code keeps it (see `native`): the values in
/// flight live in state slots, and the shape (what is in flight and when
/// it is due) is the one the code was compiled for.
impl Pipeline {
    /// Pairs in the FMAC pipeline.
    pub(super) fn fmac_len(&self) -> usize {
        self.fmac_len
    }

    /// Whether pair `n` of the FMAC pipeline (0 the oldest) writes the clip
    /// flags, and the sticky status flags.
    pub(super) fn fmac_writes(&self, n: usize) -> (bool, bool) {
        let entry = &self.fmac[(self.fmac_head + n) % FMAC_SLOTS];
        (entry.writes_clip, entry.writes_status)
    }

    /// Writes the cycle and the values in flight to `state`, the FMAC
    /// pipeline oldest first from its slot 0.
    pub(super) fn to_slots(&self, state: &mut [u64]) {
        use super::native::slot;
        state[slot::CYCLE] = self.cycle;
        let pending = &self.pending;
        state[slot::PENDING_FLAGS] = flag_word(pending.mac, pending.status);
        state[slot::PENDING_CLIP] = u64::from(pending.clip);
        state[slot::PENDING_Q] = u64::from(pending.q);
        state[slot::PENDING_P] = u64::from(pending.p);
        for n in 0..self.fmac_len {
            let entry = &self.fmac[(self.fmac_head + n) % FMAC_SLOTS];
            state[slot::FLAGS + n] = flag_word(entry.flags.mac, entry.flags.status);
            state[slot::CLIPS + n] = u64::from(entry.flags.clip);
        }
        if let Some(fdiv) = self.fdiv {
            state[slot::FDIV_VALUE] = u64::from(fdiv.value);
            state[slot::FDIV_FLAGS] = flag_word(0, fdiv.status);
        }
        if let Some(efu) = self.efu {
            state[slot::EFU_VALUE] = u64::from(efu.value);
        }
        state[slot::BACKUP_VALUE] = self.vi_backup.map_or(0, |b| u64::from(b.value));
    }

    /// The pipeline native code leaves in `state`: `shape` (the pipeline
    /// the code was compiled to leave, from [`Pipeline::schedule`]) moved
    /// to the cycle in `state`, with the values in flight from `state`
    /// (the FMAC pipeline oldest first from its slot 0).
    pub(super) fn from_slots(shape: &Self, state: &[u64]) -> Self {
        use super::native::slot;
        let cycle = state[slot::CYCLE];
        // Every start moves with the cycle, so what is due when is kept.
        let delta = cycle.wrapping_sub(shape.cycle);
        let moved = |start: u64| start.wrapping_add(delta);
        let mut fmac = [Fmac::default(); FMAC_SLOTS];
        for (n, entry) in fmac.iter_mut().enumerate().take(shape.fmac_len) {
            let from = &shape.fmac[(shape.fmac_head + n) % FMAC_SLOTS];
            let (mac, status) = split_flag_word(state[slot::FLAGS + n]);
            // (The code keeps the clip flags only of pairs writing them.)
            let clip = if from.writes_clip { state[slot::CLIPS + n] as u32 } else { 0 };
            let flags = Pending { mac, status, clip, ..Pending::default() };
            *entry = Fmac {
                start: moved(from.start),
                writes: from.writes,
                writes_clip: from.writes_clip,
                writes_status: from.writes_status,
                flags,
            };
        }
        let timed = |from: Option<Timed>, value: usize, status: Option<usize>| {
            from.map(|t| Timed {
                start: moved(t.start),
                value: state[value] as u32,
                status: status.map_or(t.status, |status| split_flag_word(state[status]).1),
                ..t
            })
        };
        let (mac, status) = split_flag_word(state[slot::PENDING_FLAGS]);
        Self {
            cycle,
            pending: Pending {
                mac,
                status,
                clip: state[slot::PENDING_CLIP] as u32,
                q: state[slot::PENDING_Q] as u32,
                p: state[slot::PENDING_P] as u32,
            },
            fmac,
            fmac_head: 0,
            fmac_len: shape.fmac_len,
            fdiv: timed(shape.fdiv, slot::FDIV_VALUE, Some(slot::FDIV_FLAGS)),
            efu: timed(shape.efu, slot::EFU_VALUE, None),
            loads: shape
                .loads
                .iter()
                .map(|&(start, cycles, vi)| (moved(start), cycles, vi))
                .collect(),
            // (An older one is out of reach, and the code does not keep it.)
            vi_backup: shape
                .vi_backup
                .filter(|_| shape.vi_late() != 0)
                .map(|backup| ViBackup { value: state[slot::BACKUP_VALUE] as u16, ..backup }),
        }
    }
}

/// The MAC and status flags of one result as native code keeps them, in
/// one word: the MAC flags in bits 0..16; in bits 16..32 what to exclusive-or
/// them with so that the Z/S/U/O status bits are those of the flags in each
/// of its four groups; and the other status bits, from bit 32 on, where they
/// are. An FMAC result's status follows from its MAC flags, so its word is
/// just those.
pub(super) fn flag_word(mac: u16, status: u16) -> u64 {
    let other = if group_flags(mac) == status & 0xf {
        0
    } else {
        // One flag per group.
        (0..4).filter(|k| status & (1 << k) != 0).fold(0, |bits, k| bits | 1 << (4 * k)) ^ mac
    };
    u64::from(mac) | u64::from(other) << 16 | u64::from(status & !0xf) << 32
}

/// The MAC and status flags of a [`flag_word`].
pub(super) fn split_flag_word(word: u64) -> (u16, u16) {
    let mac = word as u16;
    (mac, group_flags(mac ^ (word >> 16) as u16) | ((word >> 32) as u16 & !0xf))
}

/// The Z/S/U/O status bits of MAC flags: whether any of each group is set.
pub(super) fn group_flags(mac: u16) -> u16 {
    (0..4).filter(|k| (mac >> (4 * k)) & 0xf != 0).fold(0, |bits, k| bits | 1 << k)
}

/// FMAC write-back: MAC flags, the Z/S/U/O status bits with their sticky
/// copies (or the sticky bits of an `FSSET`), and the clip flags if the
/// pair set them.
fn apply_flags(entry: &Fmac, visible: &mut Visible<'_>) {
    let flags = entry.flags;
    if entry.writes_clip {
        *visible.clip = flags.clip;
    }
    let fmac = flags.status & 0xf;
    *visible.status = if entry.writes_status {
        (*visible.status & 0x30) | (flags.status & 0xfc0) | fmac
    } else {
        (*visible.status & 0xff0) | fmac | (fmac << 6)
    };
    *visible.mac = flags.mac;
}

/// FDIV write-back: `Q` and the I/D status bits with their sticky copies.
fn apply_fdiv(fdiv: Timed, visible: &mut Visible<'_>) {
    *visible.q = fdiv.value;
    let bits = fdiv.status & 0x30;
    *visible.status = (*visible.status & !0x30) | bits | (bits << 6);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upper_flags_agree_with_the_timing_information() {
        for low in 0..1 << 11 {
            let info = upper_info(low);
            let expected = (info.pipe == Pipe::Fmac, info.writes_clip);
            assert_eq!(upper_flags(low), expected, "{low:#x}");
        }
    }

    #[test]
    fn completing_at_once_matches_entering_and_finishing() {
        let pending = Pending { mac: 0x1248, status: 0xb, clip: 0x12_3456, q: 7, p: 9 };
        for low in 0..1 << 11 {
            let run = |at_once: bool| {
                let mut pipeline = Pipeline { pending, ..Pipeline::default() };
                pipeline.backup_vi(3, 4);
                let (mut mac, mut status, mut clip, mut q, mut p) = (1, 0xc50, 2, 3, 4);
                let mut visible = Visible {
                    mac: &mut mac,
                    status: &mut status,
                    clip: &mut clip,
                    q: &mut q,
                    p: &mut p,
                };
                if at_once {
                    pipeline.complete_upper(low, &mut visible);
                } else {
                    pipeline.enter(0, &upper_info(low), &OpInfo::default());
                    pipeline.finish(&mut visible);
                }
                assert!(pipeline.is_empty() && pipeline.vi_backup.is_none());
                (mac, status, clip, q, p)
            };
            assert_eq!(run(true), run(false), "{low:#x}");
        }
    }
}
