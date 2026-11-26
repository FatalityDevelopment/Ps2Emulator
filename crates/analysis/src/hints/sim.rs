//! The simulation behind hints: the EE interpreter stepping one row at a
//! time on a private copy of the CPU, over memory it can read but never
//! write ([`Machine`]), and which values that copy actually knows
//! ([`Known`]).

use std::collections::HashMap;

use ps2_ee::{Bus, Ee};

use super::Memory;
use crate::usage::{Flow, Usage, usage};

/// `HI` (and `HI1`).
pub(super) const HI: u8 = 1;
/// `LO` (and `LO1`).
pub(super) const LO: u8 = 2;
/// The funnel shift amount `SA`.
pub(super) const SA: u8 = 4;
/// The FPU condition (`FCR31.C`).
pub(super) const CC: u8 = 8;
/// The FPU accumulator.
pub(super) const ACC: u8 = 16;
const ALL_STATE: u8 = HI | LO | SA | CC | ACC;

/// Which values the simulation knows: GPRs, FPRs (bit `n` for register
/// `n`) and the other state ([`HI`], [`LO`], ...). `zero` is always known.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Known {
    pub(super) gpr: u32,
    pub(super) fpr: u32,
    pub(super) state: u8,
}

impl Known {
    /// Nothing but `zero`.
    pub(super) const NONE: Self = Self { gpr: 1, fpr: 0, state: 0 };
    /// Everything (a live CPU's registers).
    pub(super) const ALL: Self = Self { gpr: !0, fpr: !0, state: ALL_STATE };

    pub(super) fn gpr(self, reg: u32) -> bool {
        reg == 0 || self.gpr & (1 << reg) != 0
    }
}

/// What one instruction reads and writes beyond the GPRs [`usage`]
/// describes.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Effects {
    pub(super) gpr: Usage,
    pub(super) fpr_reads: u32,
    pub(super) fpr_writes: u32,
    pub(super) state_reads: u8,
    pub(super) state_writes: u8,
    /// Its GPR result comes from state the simulation never knows (COP0,
    /// VU0 registers).
    pub(super) opaque: bool,
    /// It stores to memory.
    pub(super) store: bool,
}

impl Effects {
    pub(super) fn of(word: u32) -> Self {
        let mut e = Self { gpr: usage(word), ..Self::default() };
        let op = word >> 26;
        let rs = (word >> 21) & 0x1f;
        let rt = (word >> 16) & 0x1f;
        let fs = (word >> 11) & 0x1f;
        let fd = (word >> 6) & 0x1f;
        let funct = word & 0x3f;
        let mut state = |reads: u8, writes: u8| {
            e.state_reads = reads;
            e.state_writes = writes;
        };
        match op {
            0x00 => match funct {
                0x10 => state(HI, 0),             // mfhi
                0x12 => state(LO, 0),             // mflo
                0x11 => state(0, HI),             // mthi
                0x13 => state(0, LO),             // mtlo
                0x18..=0x1b => state(0, HI | LO), // mult, multu, div, divu
                0x28 => state(SA, 0),             // mfsa
                0x29 => state(0, SA),             // mtsa
                _ => {}
            },
            0x01 if matches!(rt, 0x18 | 0x19) => state(0, SA), // mtsab, mtsah
            0x10 => e.opaque = rs == 0x00,                     // mfc0
            0x11 => match rs {
                0x00 => e.fpr_reads = 1 << fs,  // mfc1
                0x02 => state(CC, 0),           // cfc1
                0x04 => e.fpr_writes = 1 << fs, // mtc1
                0x06 => state(0, CC),           // ctc1
                0x08 => state(CC, 0),           // bc1f, bc1t, ...
                0x10 => {
                    let (s, t, d) = (1 << fs, 1 << rt, 1 << fd);
                    match funct {
                        // add, sub, mul, div, rsqrt, max, min
                        0x00..=0x03 | 0x16 | 0x28 | 0x29 => {
                            (e.fpr_reads, e.fpr_writes) = (s | t, d);
                        }
                        0x04 => (e.fpr_reads, e.fpr_writes) = (t, d), // sqrt
                        0x05..=0x07 | 0x24 => (e.fpr_reads, e.fpr_writes) = (s, d), // abs, mov, neg, cvt.w
                        0x18..=0x1a => {
                            e.fpr_reads = s | t; // adda, suba, mula
                            state(0, ACC);
                        }
                        0x1c | 0x1d => {
                            (e.fpr_reads, e.fpr_writes) = (s | t, d); // madd, msub
                            state(ACC, 0);
                        }
                        0x1e | 0x1f => {
                            e.fpr_reads = s | t; // madda, msuba
                            state(ACC, ACC);
                        }
                        0x30..=0x3f => {
                            e.fpr_reads = s | t; // c.cond
                            state(0, CC);
                        }
                        _ => {}
                    }
                }
                0x14 if funct == 0x20 => (e.fpr_reads, e.fpr_writes) = (1 << fs, 1 << fd), // cvt.s.w
                _ => {}
            },
            0x12 => e.opaque = rs <= 0x03, // qmfc2, cfc2
            0x1c => match funct {
                0x00 | 0x01 | 0x20 | 0x21 => state(HI | LO, HI | LO), // madd(u), madd1(u)
                0x10 => state(HI, 0),                                 // mfhi1
                0x12 => state(LO, 0),                                 // mflo1
                0x11 => state(0, HI),                                 // mthi1
                0x13 => state(0, LO),                                 // mtlo1
                0x18..=0x1b => state(0, HI | LO),                     // mult1, multu1, div1, divu1
                0x30 => state(HI | LO, 0),                            // pmfhl
                0x31 => state(HI | LO, HI | LO),                      // pmthl
                0x09 => match fd {
                    0x00 | 0x04 | 0x10 | 0x14 => state(HI | LO, HI | LO), // pmaddw, pmsubw, pmaddh, pmsubh
                    0x08 => state(HI, 0),                                 // pmfhi
                    0x09 => state(LO, 0),                                 // pmflo
                    0x0c..=0x0e | 0x11 | 0x15 | 0x1c => state(0, HI | LO), // multiplies, divides
                    _ => {}
                },
                0x29 => match fd {
                    0x00 => state(HI | LO, HI | LO),  // pmadduw
                    0x08 => state(0, HI),             // pmthi
                    0x09 => state(0, LO),             // pmtlo
                    0x0c | 0x0d => state(0, HI | LO), // pmultuw, pdivuw
                    _ => {}
                },
                _ => {}
            },
            0x31 => e.fpr_writes = 1 << rt, // lwc1
            0x39 => e.fpr_reads = 1 << rt,  // swc1
            0x36 => e.opaque = true,        // lqc2 (VU0 registers are not tracked)
            _ => {}
        }
        e.store = matches!(op, 0x1f | 0x28..=0x2e | 0x39 | 0x3e | 0x3f);
        e
    }

    /// Whether everything it reads is `known`.
    pub(super) fn inputs_known(&self, known: Known) -> bool {
        self.gpr.reads & !known.gpr == 0
            && self.fpr_reads & !known.fpr == 0
            && self.state_reads & !known.state == 0
    }
}

/// What stepping one instruction did.
#[derive(Clone, Copy, Debug)]
pub(super) struct Outcome {
    /// It ran to completion on known inputs: its outputs are known.
    pub(super) produced: bool,
    /// A branch or jump was taken.
    pub(super) taken: bool,
}

/// A private CPU and the memory it sees.
pub(super) struct Machine<'m> {
    pub(super) ee: Ee,
    pub(super) known: Known,
    memory: &'m mut dyn Memory,
    /// Simulated stores by physical address; `None` for bytes written
    /// with a value the simulation does not know.
    overlay: HashMap<u32, Option<u8>>,
}

impl<'m> Machine<'m> {
    pub(super) fn new(ee: Ee, known: Known, memory: &'m mut dyn Memory) -> Self {
        Self { ee, known, memory, overlay: HashMap::new() }
    }

    /// Reads `buf.len()` bytes of real memory (not the simulation's).
    pub(super) fn peek(&mut self, address: u32, buf: &mut [u8]) -> bool {
        self.memory.read(address, buf)
    }

    /// Forgets stores of unknown values: code reached from elsewhere sees
    /// memory as it is (stores of known values stay, as the code may
    /// well have run them).
    pub(super) fn forget_unknown_stores(&mut self) {
        self.overlay.retain(|_, byte| byte.is_some());
    }

    /// Whether the simulation stored to any of the `len` bytes at EE
    /// virtual `address`.
    pub(super) fn stored(&self, address: u32, len: u32) -> bool {
        match self.ee.physical_address(address) {
            Some(at) => (0..len).any(|k| self.overlay.contains_key(&at.wrapping_add(k))),
            None => false,
        }
    }

    /// Runs `word` as if it were at `address`, and updates what is known.
    pub(super) fn step(&mut self, word: u32, address: u32, effects: &Effects) -> Outcome {
        let known = self.inputs_known(effects);
        let base_known = self.known.gpr((word >> 21) & 0x1f);
        // A store to an address the simulation does not know could land
        // anywhere: leave memory alone (as an unknown store would).
        if effects.store && !base_known {
            self.forget(effects);
            return Outcome { produced: false, taken: false };
        }
        self.ee.set_pc(address);
        let fetch = self.ee.physical_address(address).map(|at| (at, word));
        let mut bus = SimBus {
            memory: &mut *self.memory,
            overlay: &mut self.overlay,
            fetch,
            unknown_stores: !known,
            failed: false,
        };
        let ran = self.ee.step(&mut bus).is_ok() && !bus.failed;
        let next = address.wrapping_add(4);
        let (ran, taken) = match effects.gpr.flow {
            Flow::None => (ran && self.ee.pc() == next, false),
            _ => (ran, self.ee.in_branch_delay()),
        };
        let produced = ran && known && !effects.opaque;
        if produced {
            self.known.gpr |= effects.gpr.writes;
            self.known.fpr |= effects.fpr_writes;
            self.known.state |= effects.state_writes;
        } else {
            self.forget(effects);
        }
        Outcome { produced, taken }
    }

    pub(super) fn inputs_known(&self, effects: &Effects) -> bool {
        effects.inputs_known(self.known)
    }

    fn forget(&mut self, effects: &Effects) {
        self.known.gpr &= !effects.gpr.writes;
        self.known.fpr &= !effects.fpr_writes;
        self.known.state &= !effects.state_writes;
    }
}

/// The bus the private CPU runs on: reads see simulated stores over real
/// memory, writes only ever reach the overlay.
struct SimBus<'a> {
    memory: &'a mut dyn Memory,
    overlay: &'a mut HashMap<u32, Option<u8>>,
    /// The instruction word to fetch at a physical address (rows need not
    /// be what memory holds).
    fetch: Option<(u32, u32)>,
    /// Writes store unknown bytes.
    unknown_stores: bool,
    /// A read found no memory or unknown bytes.
    failed: bool,
}

impl SimBus<'_> {
    fn read<const N: usize>(&mut self, at: u32) -> [u8; N] {
        let mut buf = [0; N];
        let overlaid = (0..N as u32).any(|k| self.overlay.contains_key(&at.wrapping_add(k)));
        // Physical memory below 512 MiB, seen through KSEG0.
        let address = 0x8000_0000 | (at & 0x1fff_ffff);
        if !overlaid {
            self.failed |= !self.memory.read(address, &mut buf);
            return buf;
        }
        for (k, byte) in buf.iter_mut().enumerate() {
            let k = k as u32;
            *byte = match self.overlay.get(&at.wrapping_add(k)) {
                Some(Some(value)) => *value,
                Some(None) => {
                    self.failed = true;
                    0
                }
                None => {
                    let mut one = [0];
                    self.failed |= !self.memory.read(address.wrapping_add(k), &mut one);
                    one[0]
                }
            };
        }
        buf
    }

    fn write(&mut self, at: u32, bytes: &[u8]) {
        // Only memory keeps what is stored: a device register reads back
        // something else (and reads of one fail anyway).
        if !self.memory.read(0x8000_0000 | (at & 0x1fff_ffff), &mut [0]) {
            return;
        }
        for (k, &byte) in bytes.iter().enumerate() {
            let value = (!self.unknown_stores).then_some(byte);
            self.overlay.insert(at.wrapping_add(k as u32), value);
        }
    }
}

impl Bus for SimBus<'_> {
    fn read8(&mut self, addr: u32) -> u8 {
        self.read::<1>(addr)[0]
    }

    fn read16(&mut self, addr: u32) -> u16 {
        u16::from_le_bytes(self.read(addr))
    }

    fn read32(&mut self, addr: u32) -> u32 {
        if let Some((at, word)) = self.fetch
            && at == addr
        {
            self.fetch = None;
            return word;
        }
        u32::from_le_bytes(self.read(addr))
    }

    fn read64(&mut self, addr: u32) -> u64 {
        u64::from_le_bytes(self.read(addr))
    }

    fn read128(&mut self, addr: u32) -> u128 {
        u128::from_le_bytes(self.read(addr))
    }

    fn write8(&mut self, addr: u32, value: u8) {
        self.write(addr, &[value]);
    }

    fn write16(&mut self, addr: u32, value: u16) {
        self.write(addr, &value.to_le_bytes());
    }

    fn write32(&mut self, addr: u32, value: u32) {
        self.write(addr, &value.to_le_bytes());
    }

    fn write64(&mut self, addr: u32, value: u64) {
        self.write(addr, &value.to_le_bytes());
    }

    fn write128(&mut self, addr: u32, value: u128) {
        self.write(addr, &value.to_le_bytes());
    }
}
