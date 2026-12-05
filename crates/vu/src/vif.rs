//! VIF: the vector unit interface command processor.
//!
//! A stream of 32-bit words arrives from DMA (channel 0/1) or FIFO stores.
//! Each command starts with a VIFcode — `IMMEDIATE` (bits 0..16), `NUM`
//! (16..24), `CMD` (24..31) and the interrupt bit (31) — followed by its
//! data words. Semantics follow PCSX2 (`Vif_Codes.cpp`, `Vif_Unpack.cpp`),
//! including its hardware-tested details: V2 unpacks write `xyxy`, V3
//! unpacks read a fourth element, fill-mode cycles reuse the next data.
//!
//! VIF1 additionally has double buffering (`BASE`/`OFFSET`/`TOPS`), PATH3
//! masking and `DIRECT`/`DIRECTHL` (data to the GIF as PATH2); on VIF0
//! those codes are invalid.

use std::collections::VecDeque;

use crate::VuWrites;

/// Register offsets from the VIF's base (`0x1000_3800` / `0x1000_3c00`).
pub mod reg {
    #![allow(missing_docs)]
    pub const STAT: u32 = 0x00;
    pub const FBRST: u32 = 0x10;
    pub const ERR: u32 = 0x20;
    pub const MARK: u32 = 0x30;
    pub const CYCLE: u32 = 0x40;
    pub const MODE: u32 = 0x50;
    pub const NUM: u32 = 0x60;
    pub const MASK: u32 = 0x70;
    pub const CODE: u32 = 0x80;
    pub const ITOPS: u32 = 0x90;
    pub const BASE: u32 = 0xa0;
    pub const OFST: u32 = 0xb0;
    pub const TOPS: u32 = 0xc0;
    pub const ITOP: u32 = 0xd0;
    pub const TOP: u32 = 0xe0;
    /// `R0`..`R3` follow every 0x10.
    pub const R0: u32 = 0x100;
    /// `C0`..`C3` follow every 0x10.
    pub const C0: u32 = 0x140;
}

/// `STAT` bits.
mod stat {
    /// VIF packet status: 0 idle, 1 waiting for data.
    pub(super) const VPS_WAITING: u32 = 1;
    pub(super) const MRK: u32 = 1 << 6;
    pub(super) const DBF: u32 = 1 << 7;
    pub(super) const VSS: u32 = 1 << 8;
    pub(super) const VFS: u32 = 1 << 9;
    pub(super) const VIS: u32 = 1 << 10;
    pub(super) const INT: u32 = 1 << 11;
    pub(super) const ER0: u32 = 1 << 12;
    pub(super) const ER1: u32 = 1 << 13;
    /// VIF1 FIFO direction (the only writable bit).
    pub(super) const FDR: u32 = 1 << 23;
    pub(super) const FQC_SHIFT: u32 = 24;
    /// Bits cleared by `FBRST.STC`.
    pub(super) const STALLS: u32 = VSS | VFS | VIS | INT | ER0 | ER1;
    /// Stall conditions that `FBRST.STC` cancels.
    pub(super) const CANCELLABLE: u32 = VSS | VFS | VIS | INT | ER1;
}

/// `ERR` bits.
mod err {
    /// Mask the interrupt bit of VIFcodes.
    pub(super) const MII: u32 = 1 << 0;
    /// Ignore invalid VIFcodes instead of stalling.
    pub(super) const ME1: u32 = 1 << 2;
}

/// VIFcode commands.
mod cmd {
    pub(super) const NOP: u8 = 0x00;
    pub(super) const STCYCL: u8 = 0x01;
    pub(super) const OFFSET: u8 = 0x02;
    pub(super) const BASE: u8 = 0x03;
    pub(super) const ITOP: u8 = 0x04;
    pub(super) const STMOD: u8 = 0x05;
    pub(super) const MSKPATH3: u8 = 0x06;
    pub(super) const MARK: u8 = 0x07;
    pub(super) const FLUSHE: u8 = 0x10;
    pub(super) const FLUSH: u8 = 0x11;
    pub(super) const FLUSHA: u8 = 0x13;
    pub(super) const MSCAL: u8 = 0x14;
    pub(super) const MSCALF: u8 = 0x15;
    pub(super) const MSCNT: u8 = 0x17;
    pub(super) const STMASK: u8 = 0x20;
    pub(super) const STROW: u8 = 0x30;
    pub(super) const STCOL: u8 = 0x31;
    pub(super) const MPG: u8 = 0x4a;
    pub(super) const DIRECT: u8 = 0x50;
    pub(super) const DIRECTHL: u8 = 0x51;
}

/// Something the VIF asks the rest of the system to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VifOutput {
    /// A quadword for the GIF (VIF1 `DIRECT`/`DIRECTHL`, PATH2).
    Gif(u128),
    /// `MSCAL`/`MSCALF` (at `pc`, in 64-bit instruction units) or `MSCNT`
    /// (`None`: continue at the VU's current PC).
    Microprogram(Option<u32>),
    /// A VIFcode with the interrupt bit completed: raise the VIF interrupt.
    Interrupt,
    /// `MSKPATH3`: PATH3 (GIF DMA) is masked or unmasked.
    MaskPath3(bool),
}

/// A command waiting for data words.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum Pending {
    #[default]
    StMask,
    StRow,
    StCol,
    /// `MPG`: next micro memory byte address.
    Mpg {
        addr: usize,
    },
    /// `DIRECT`/`DIRECTHL`.
    Direct,
    Unpack(Unpack),
}

/// A decoded `UNPACK`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Unpack {
    /// Elements per vector minus one (S, V2, V3, V4).
    vn: u32,
    /// Element size: 0 = 32, 1 = 16, 2 = 8 bits, 3 = 5:5:5:1 (V4 only).
    vl: u32,
    masked: bool,
    unsigned: bool,
    /// Vectors written.
    num: u32,
    /// Destination quadword address.
    addr: usize,
}

ps2_state::fields!(Unpack { vn, vl, masked, unsigned, num, addr });

impl ps2_state::State for Pending {
    fn save(&self, w: &mut ps2_state::Writer) {
        match *self {
            Self::StMask => 0u8.save(w),
            Self::StRow => 1u8.save(w),
            Self::StCol => 2u8.save(w),
            Self::Mpg { addr } => (3u8, addr).save(w),
            Self::Direct => 4u8.save(w),
            Self::Unpack(unpack) => (5u8, unpack).save(w),
        }
    }

    fn load(&mut self, r: &mut ps2_state::Reader<'_>) -> Result<(), ps2_state::Error> {
        let mut tag = 0u8;
        tag.load(r)?;
        *self = match tag {
            0 => Self::StMask,
            1 => Self::StRow,
            2 => Self::StCol,
            3 => {
                let mut addr = 0;
                addr.load(r)?;
                Self::Mpg { addr }
            }
            4 => Self::Direct,
            5 => {
                let mut unpack = Unpack::default();
                unpack.load(r)?;
                Self::Unpack(unpack)
            }
            other => return Err(ps2_state::Error::invalid(format!("no VIF command {other}"))),
        };
        Ok(())
    }
}

impl Unpack {
    /// Source bytes per vector (PCSX2's `nVifT`).
    fn vector_bytes(self) -> usize {
        if self.vl == 3 { 2 } else { ((32 >> self.vl) * (self.vn as usize + 1)) / 8 }
    }
}

/// One VIF (0 or 1).
#[derive(Debug, Clone)]
pub struct Vif {
    unit: u8,
    stat: u32,
    err: u32,
    mark: u32,
    /// `CL` (bits 0..8) and `WL` (8..16).
    cycle: u32,
    mode: u32,
    num: u32,
    mask: u32,
    code: u32,
    itops: u32,
    base: u32,
    ofst: u32,
    tops: u32,
    itop: u32,
    top: u32,
    mskpath3: bool,
    row: [u32; 4],
    col: [u32; 4],
    /// The command in progress and its remaining data words.
    pending: Option<(Pending, usize)>,
    /// Data words collected for `pending`.
    data: Vec<u32>,
    /// The current VIFcode had the interrupt bit set.
    irq: bool,
    /// Processing has stopped until `FBRST.STC`.
    stall: bool,
    /// Words received but not yet processed (the VIF is stalled).
    held: VecDeque<u32>,
    /// Microprograms started (diagnostics until VU execution exists).
    pub microprograms: u64,
}

ps2_state::fields!(Vif {
    unit,
    stat,
    err,
    mark,
    cycle,
    mode,
    num,
    mask,
    code,
    itops,
    base,
    ofst,
    tops,
    itop,
    top,
    mskpath3,
    row,
    col,
    pending,
    data,
    irq,
    stall,
    held,
    microprograms,
});

impl Vif {
    /// Creates VIF `unit` (0 or 1).
    pub fn new(unit: u8) -> Self {
        Self {
            unit,
            stat: 0,
            err: 0,
            mark: 0,
            cycle: 0,
            mode: 0,
            num: 0,
            mask: 0,
            code: 0,
            itops: 0,
            base: 0,
            ofst: 0,
            tops: 0,
            itop: 0,
            top: 0,
            mskpath3: false,
            row: [0; 4],
            col: [0; 4],
            pending: None,
            data: Vec::new(),
            irq: false,
            stall: false,
            held: VecDeque::new(),
            microprograms: 0,
        }
    }

    fn vif1(&self) -> bool {
        self.unit == 1
    }

    /// The VIF has stopped taking data (interrupt, invalid code, `FBRST`
    /// stop or break) until `FBRST.STC`.
    pub fn stalled(&self) -> bool {
        self.stall
    }

    /// The FIFO is reversed (`STAT.FDR`, VIF1 only): data flows from the GS
    /// to the EE.
    pub fn fifo_reversed(&self) -> bool {
        self.stat & stat::FDR != 0
    }

    /// PATH3 is masked by `MSKPATH3`.
    pub fn path3_masked(&self) -> bool {
        self.mskpath3
    }

    /// Feeds data words. `from_dma` is false for FIFO stores: like PCSX2,
    /// interrupts and invalid codes then set their `STAT` bits without
    /// stalling.
    pub fn write(
        &mut self,
        words: &[u32],
        vu: &mut impl VuWrites,
        out: &mut Vec<VifOutput>,
        from_dma: bool,
    ) {
        if self.held.is_empty() {
            // The usual case: the words are processed where they are.
            let used = self.process(words, vu, out, from_dma);
            self.held.extend(&words[used..]);
        } else {
            // (Words are only held while the VIF is stalled.)
            self.held.extend(words);
            if !self.stall {
                self.process_held(vu, out, from_dma);
            }
        }
    }

    /// Processes the words held back (after a stall).
    fn process_held(&mut self, vu: &mut impl VuWrites, out: &mut Vec<VifOutput>, from_dma: bool) {
        let held = Vec::from(std::mem::take(&mut self.held));
        let used = self.process(&held, vu, out, from_dma);
        self.held.extend(&held[used..]);
    }

    /// Processes `input` until it runs out or the VIF stalls. Returns the
    /// number of words used.
    fn process(
        &mut self,
        input: &[u32],
        vu: &mut impl VuWrites,
        out: &mut Vec<VifOutput>,
        from_dma: bool,
    ) -> usize {
        let mut at = 0;
        while !self.stall {
            let left = input.len() - at;
            match self.pending {
                None => {
                    let Some(&word) = input.get(at) else { break };
                    at += 1;
                    self.start(word, vu, out);
                    if self.stat & stat::ER1 != 0 && from_dma {
                        self.stall = true;
                    }
                }
                // Commands that only collect their data take what has
                // arrived in one go.
                Some((
                    command @ (Pending::Unpack(_)
                    | Pending::StMask
                    | Pending::StRow
                    | Pending::StCol),
                    remaining,
                )) => {
                    let taken = remaining.min(left);
                    if taken == 0 {
                        break;
                    }
                    self.data.extend_from_slice(&input[at..at + taken]);
                    at += taken;
                    self.pending = Some((command, remaining - taken));
                    if taken == remaining {
                        self.finish(command, vu);
                    }
                }
                // DIRECT: whole quadwords go to the GIF as they complete.
                Some((Pending::Direct, remaining)) => {
                    let taken = remaining.min(left);
                    if taken == 0 {
                        break;
                    }
                    self.data.extend_from_slice(&input[at..at + taken]);
                    at += taken;
                    self.pending = Some((Pending::Direct, remaining - taken));
                    let whole = self.data.len() / 4 * 4;
                    for qword in self.data[..whole].chunks_exact(4) {
                        let words = [qword[0], qword[1], qword[2], qword[3]];
                        let q = words.iter().rev().fold(0u128, |q, &w| (q << 32) | u128::from(w));
                        out.push(VifOutput::Gif(q));
                    }
                    self.data.drain(..whole);
                    if taken == remaining {
                        self.finish(Pending::Direct, vu);
                    }
                }
                Some((command, remaining)) => {
                    let Some(&word) = input.get(at) else { break };
                    at += 1;
                    self.data.push(word);
                    self.pending = Some((command, remaining - 1));
                    self.stream(command, vu, out);
                    if remaining == 1 {
                        self.finish(command, vu);
                    }
                }
            }
            if self.pending.is_none() && self.irq {
                self.irq = false;
                self.stat |= stat::INT;
                out.push(VifOutput::Interrupt);
                self.stall = from_dma;
            }
        }
        at
    }

    /// Decodes a VIFcode; commands without data complete here.
    fn start(&mut self, code: u32, vu: &mut impl VuWrites, out: &mut Vec<VifOutput>) {
        self.code = code;
        self.data.clear();
        if self.err & err::MII == 0 && code & (1 << 31) != 0 {
            self.irq = true;
        }
        let command = ((code >> 24) & 0x7f) as u8;
        let immediate = code & 0xffff;
        let num = (code >> 16) & 0xff;
        let vif1 = self.vif1();
        let pending = match command {
            cmd::NOP | cmd::FLUSHE | cmd::FLUSH | cmd::FLUSHA => None,
            cmd::STCYCL => {
                self.cycle = immediate;
                None
            }
            cmd::OFFSET if vif1 => {
                self.stat &= !stat::DBF;
                self.ofst = immediate & 0x3ff;
                self.tops = self.base;
                None
            }
            cmd::BASE if vif1 => {
                self.base = immediate & 0x3ff;
                None
            }
            cmd::ITOP => {
                self.itops = immediate & 0x3ff;
                None
            }
            cmd::STMOD => {
                self.mode = immediate & 3;
                None
            }
            cmd::MSKPATH3 if vif1 => {
                self.mskpath3 = immediate & (1 << 15) != 0;
                out.push(VifOutput::MaskPath3(self.mskpath3));
                None
            }
            cmd::MARK => {
                self.mark = immediate;
                self.stat |= stat::MRK;
                None
            }
            cmd::MSCAL | cmd::MSCALF => {
                self.start_microprogram(Some(immediate), out);
                None
            }
            cmd::MSCNT => {
                self.start_microprogram(None, out);
                None
            }
            cmd::STMASK => Some((Pending::StMask, 1)),
            cmd::STROW => Some((Pending::StRow, 4)),
            cmd::STCOL => Some((Pending::StCol, 4)),
            cmd::MPG => {
                self.num = if num == 0 { 256 } else { num };
                let addr = (immediate as usize * 8) & (vu.micro_bytes() - 1);
                Some((Pending::Mpg { addr }, self.num as usize * 2))
            }
            cmd::DIRECT | cmd::DIRECTHL if vif1 => {
                let qwords = if immediate == 0 { 0x10000 } else { immediate as usize };
                Some((Pending::Direct, qwords * 4))
            }
            0x60..=0x7f if !(command & 3 == 3 && (command >> 2) & 3 != 3) => {
                self.start_unpack(command, code, vu)
            }
            _ => {
                if self.err & err::ME1 == 0 {
                    self.stat |= stat::ER1;
                    // An invalid code does not take its own interrupt.
                    self.irq = false;
                }
                None
            }
        };
        self.pending = pending;
    }

    /// `MSCAL`/`MSCALF`/`MSCNT`: latches `ITOP`/`TOP` and swaps the VIF1
    /// double buffer.
    fn start_microprogram(&mut self, pc: Option<u32>, out: &mut Vec<VifOutput>) {
        self.itop = self.itops & if self.vif1() { 0x3ff } else { 0xff };
        if self.vif1() {
            self.top = self.tops & 0x3ff;
            if self.stat & stat::DBF != 0 {
                self.tops = self.base;
                self.stat &= !stat::DBF;
            } else {
                self.tops = self.base + self.ofst;
                self.stat |= stat::DBF;
            }
        }
        self.microprograms += 1;
        out.push(VifOutput::Microprogram(pc));
    }

    fn start_unpack(
        &mut self,
        command: u8,
        code: u32,
        vu: &mut impl VuWrites,
    ) -> Option<(Pending, usize)> {
        let num = match (code >> 16) & 0xff {
            0 => 256,
            n => n,
        };
        let mut addr = code & 0x3ff;
        if self.vif1() && code & (1 << 15) != 0 {
            addr += self.tops;
        }
        let unpack = Unpack {
            vn: u32::from(command >> 2) & 3,
            vl: u32::from(command) & 3,
            masked: command & 0x10 != 0,
            unsigned: code & (1 << 14) != 0,
            num,
            addr: vu.wrap_qword(addr as usize),
        };
        self.num = num;
        let (cl, wl) = self.cycle_lengths();
        let vectors_read = if wl <= cl { num } else { cl * (num / wl) + (num % wl).min(cl) };
        let words = (vectors_read as usize * unpack.vector_bytes()).div_ceil(4);
        if words == 0 {
            self.unpack(unpack, vu);
            return None;
        }
        Some((Pending::Unpack(unpack), words))
    }

    /// `CL` and `WL` (0 meaning 256).
    fn cycle_lengths(&self) -> (u32, u32) {
        let wl = (self.cycle >> 8) & 0xff;
        (self.cycle & 0xff, if wl == 0 { 256 } else { wl })
    }

    /// Handles a data word as it arrives for streaming commands.
    fn stream(&mut self, command: Pending, vu: &mut impl VuWrites, out: &mut Vec<VifOutput>) {
        match command {
            Pending::Mpg { addr } => {
                let word = self.data.pop().expect("just pushed");
                vu.write_micro_word(addr, word);
                self.pending =
                    self.pending.map(|(_, left)| (Pending::Mpg { addr: addr + 4 }, left));
            }
            Pending::Direct if self.data.len() == 4 => {
                let qword = self.data.drain(..).rev().fold(0u128, |q, w| (q << 32) | u128::from(w));
                out.push(VifOutput::Gif(qword));
            }
            _ => {}
        }
    }

    /// Completes a command once all its data words have arrived.
    fn finish(&mut self, command: Pending, vu: &mut impl VuWrites) {
        self.pending = None;
        match command {
            Pending::StMask => self.mask = self.data[0],
            Pending::StRow => self.row.copy_from_slice(&self.data),
            Pending::StCol => self.col.copy_from_slice(&self.data),
            Pending::Unpack(unpack) => self.unpack(unpack, vu),
            Pending::Mpg { .. } | Pending::Direct => {}
        }
        self.num = 0;
        self.data.clear();
    }

    /// Writes `unpack.num` vectors from the collected data.
    fn unpack(&mut self, unpack: Unpack, vu: &mut impl VuWrites) {
        let data = std::mem::take(&mut self.data);
        let size = if unpack.vl == 3 { 2 } else { 4 >> unpack.vl };
        // Element `index` of the vector at byte `at`; reads past the end
        // (V3's fourth element) see zero. Elements never straddle words.
        let element = |at: usize, index: usize| -> u32 {
            let start = at + index * size;
            let word = data.get(start / 4).copied().unwrap_or(0);
            match (size, unpack.unsigned) {
                (4, _) => word,
                (2, unsigned) => {
                    let half = (word >> (8 * (start & 2))) as u16;
                    if unsigned { u32::from(half) } else { half as i16 as u32 }
                }
                (_, unsigned) => {
                    let byte = (word >> (8 * (start & 3))) as u8;
                    if unsigned { u32::from(byte) } else { byte as i8 as u32 }
                }
            }
        };
        let (cl, wl) = self.cycle_lengths();
        let fill = cl < wl;
        let mode = if unpack.vl == 3 { 0 } else { self.mode };
        let (mut at, mut cycle, mut addr) = (0usize, 0u32, unpack.addr);
        for _ in 0..unpack.num {
            let values: [u32; 4] = match (unpack.vn, unpack.vl) {
                (3, 3) => {
                    let c = element(at, 0) & 0xffff;
                    [(c & 0x1f) << 3, (c & 0x3e0) >> 2, (c & 0x7c00) >> 7, (c & 0x8000) >> 8]
                }
                (0, _) => [element(at, 0); 4],
                (1, _) => {
                    let (x, y) = (element(at, 0), element(at, 1));
                    [x, y, x, y]
                }
                _ => std::array::from_fn(|k| element(at, k)),
            };
            let row = cycle.min(3);
            let (dest, fields) = if !unpack.masked && mode == 0 {
                // The common case: the vector as it is.
                (values, 0xf)
            } else {
                // Fields with write mask 3 keep what memory holds.
                let (mut dest, mut fields) = ([0; 4], 0);
                for (k, slot) in dest.iter_mut().enumerate() {
                    let m =
                        if unpack.masked { (self.mask >> (row * 8 + k as u32 * 2)) & 3 } else { 0 };
                    if m != 3 {
                        fields |= 1 << k;
                    }
                    match m {
                        0 => {
                            *slot = match mode {
                                1 => values[k].wrapping_add(self.row[k]),
                                2 => {
                                    self.row[k] = self.row[k].wrapping_add(values[k]);
                                    self.row[k]
                                }
                                3 => {
                                    self.row[k] = values[k];
                                    values[k]
                                }
                                _ => values[k],
                            };
                        }
                        1 => *slot = self.row[k],
                        2 => *slot = self.col[row as usize],
                        _ => {}
                    }
                }
                (dest, fields)
            };
            vu.write_fields(addr, dest, fields);
            addr = vu.wrap_qword(addr + 1);
            cycle += 1;
            if fill {
                if cycle <= cl {
                    at += unpack.vector_bytes();
                } else if cycle == wl {
                    cycle = 0;
                }
            } else {
                at += unpack.vector_bytes();
                if cycle >= wl {
                    addr = vu.wrap_qword(addr + (cl - wl) as usize);
                    cycle = 0;
                }
            }
        }
        // (The caller clears it; the allocation is kept.)
        self.data = data;
    }

    /// Reads a register at `offset` from the VIF's base.
    pub fn read(&self, offset: u32) -> u32 {
        match offset {
            reg::STAT => {
                let waiting = if self.pending.is_some() { stat::VPS_WAITING } else { 0 };
                let fqc =
                    (self.held.len().div_ceil(4) as u32).min(if self.vif1() { 16 } else { 8 });
                self.stat | waiting | (fqc << stat::FQC_SHIFT)
            }
            reg::ERR => self.err,
            reg::MARK => self.mark,
            reg::CYCLE => self.cycle,
            reg::MODE => self.mode,
            reg::NUM => self.num,
            reg::MASK => self.mask,
            reg::CODE => self.code,
            reg::ITOPS => self.itops,
            reg::ITOP => self.itop,
            reg::BASE if self.vif1() => self.base,
            reg::OFST if self.vif1() => self.ofst,
            reg::TOPS if self.vif1() => self.tops,
            reg::TOP if self.vif1() => self.top,
            0x100..=0x130 if offset & 0xf == 0 => self.row[((offset - reg::R0) >> 4) as usize],
            0x140..=0x170 if offset & 0xf == 0 => self.col[((offset - reg::C0) >> 4) as usize],
            _ => 0,
        }
    }

    /// Writes a register. Returns `true` when `FBRST.STC` released a stall,
    /// so held data was processed and DMA may continue.
    pub fn write_register(
        &mut self,
        offset: u32,
        value: u32,
        vu: &mut impl VuWrites,
        out: &mut Vec<VifOutput>,
    ) -> bool {
        match offset {
            reg::STAT if self.vif1() => self.stat = (self.stat & !stat::FDR) | (value & stat::FDR),
            reg::FBRST => return self.write_fbrst(value, vu, out),
            reg::ERR => self.err = value & 7,
            reg::MARK => {
                self.mark = value & 0xffff;
                self.stat &= !stat::MRK;
            }
            0x100..=0x130 if offset & 0xf == 0 => {
                self.row[((offset - reg::R0) >> 4) as usize] = value;
            }
            0x140..=0x170 if offset & 0xf == 0 => {
                self.col[((offset - reg::C0) >> 4) as usize] = value;
            }
            _ => {}
        }
        false
    }

    /// `FBRST`: reset (keeping `ROW`/`COL`), force break, stop, or cancel
    /// a stall.
    fn write_fbrst(
        &mut self,
        value: u32,
        vu: &mut impl VuWrites,
        out: &mut Vec<VifOutput>,
    ) -> bool {
        if value & 1 != 0 {
            let (row, col) = (self.row, self.col);
            *self = Self { row, col, microprograms: self.microprograms, ..Self::new(self.unit) };
            out.push(VifOutput::MaskPath3(false));
        }
        if value & 2 != 0 {
            self.stat |= stat::VFS;
            self.stall = true;
        }
        if value & 4 != 0 {
            self.stat |= stat::VSS;
            self.stall = true;
        }
        if value & 8 != 0 {
            let cancelled = self.stat & stat::CANCELLABLE != 0;
            self.stat &= !stat::STALLS;
            self.stall = false;
            if cancelled {
                self.process_held(vu, out, true);
                return true;
            }
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::VuMemory;

    /// The unpacking as first written, byte by byte: the reference for
    /// [`Vif::unpack`].
    fn reference_unpack(vif: &mut Vif, unpack: Unpack, vu: &mut VuMemory) {
        let bytes: Vec<u8> = vif.data.iter().flat_map(|w| w.to_le_bytes()).collect();
        // Element `index` of the vector at byte `at`; reads past the end
        // (V3's fourth element) see zero.
        let element = |at: usize, index: usize| -> u32 {
            let size = if unpack.vl == 3 { 2 } else { 4 >> unpack.vl };
            let start = at + index * size;
            let mut raw = [0u8; 4];
            for (k, byte) in raw.iter_mut().take(size).enumerate() {
                *byte = bytes.get(start + k).copied().unwrap_or(0);
            }
            let value = u32::from_le_bytes(raw);
            match (size, unpack.unsigned) {
                (2, false) => value as u16 as i16 as u32,
                (1, false) => value as u8 as i8 as u32,
                _ => value,
            }
        };
        let (cl, wl) = vif.cycle_lengths();
        let fill = cl < wl;
        let (mut at, mut cycle, mut addr) = (0usize, 0u32, unpack.addr);
        for _ in 0..unpack.num {
            let values: [u32; 4] = match (unpack.vn, unpack.vl) {
                (3, 3) => {
                    let c = element(at, 0) & 0xffff;
                    [(c & 0x1f) << 3, (c & 0x3e0) >> 2, (c & 0x7c00) >> 7, (c & 0x8000) >> 8]
                }
                (0, _) => [element(at, 0); 4],
                (1, _) => {
                    let (x, y) = (element(at, 0), element(at, 1));
                    [x, y, x, y]
                }
                _ => std::array::from_fn(|k| element(at, k)),
            };
            let mode = if unpack.vl == 3 { 0 } else { vif.mode };
            let row = cycle.min(3);
            let mut dest = vu.read_qword(addr);
            for (k, slot) in dest.iter_mut().enumerate() {
                let m = if unpack.masked { (vif.mask >> (row * 8 + k as u32 * 2)) & 3 } else { 0 };
                match m {
                    0 => {
                        *slot = match mode {
                            1 => values[k].wrapping_add(vif.row[k]),
                            2 => {
                                vif.row[k] = vif.row[k].wrapping_add(values[k]);
                                vif.row[k]
                            }
                            3 => {
                                vif.row[k] = values[k];
                                values[k]
                            }
                            _ => values[k],
                        };
                    }
                    1 => *slot = vif.row[k],
                    2 => *slot = vif.col[row as usize],
                    _ => {}
                }
            }
            vu.write_qword(addr, dest);
            addr = (addr + 1) % vu.data_qwords();
            cycle += 1;
            if fill {
                if cycle <= cl {
                    at += unpack.vector_bytes();
                } else if cycle == wl {
                    cycle = 0;
                }
            } else {
                at += unpack.vector_bytes();
                if cycle >= wl {
                    addr = (addr + (cl - wl) as usize) % vu.data_qwords();
                    cycle = 0;
                }
            }
        }
    }

    /// Random unpacks of every format, with masks, modes and cycle
    /// settings, match the reference.
    #[test]
    fn unpacks_match_the_reference() {
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed >> 16) as u32
        };
        for _ in 0..2000 {
            let (mut vif, mut vu) = (Vif::new(1), VuMemory::vu1());
            for q in 0..vu.data_qwords() {
                vu.write_qword(q, [next(), next(), next(), next()]);
            }
            vif.cycle = next() & 0xffff;
            vif.mode = next() & 3;
            vif.mask = next();
            vif.row = [next(), next(), next(), next()];
            vif.col = [next(), next(), next(), next()];
            let (vn, vl) = (next() & 3, next() & 3);
            let unpack = Unpack {
                vn,
                vl: if vl == 3 && vn != 3 { 2 } else { vl },
                masked: next() & 1 != 0,
                unsigned: next() & 1 != 0,
                num: 1 + next() % 256,
                addr: next() as usize % vu.data_qwords(),
            };
            vif.data = (0..next() % 300).map(|_| next()).collect();
            let (mut reference, mut reference_vu) = (vif.clone(), vu.clone());
            vif.unpack(unpack, &mut vu);
            reference_unpack(&mut reference, unpack, &mut reference_vu);
            assert!(vu.data == reference_vu.data, "{unpack:?}");
            assert_eq!(vif.row, reference.row, "{unpack:?}");
        }
    }

    /// An unpack's data arriving in pieces of any size lands the same.
    #[test]
    fn unpack_data_may_arrive_in_pieces() {
        let words: Vec<u32> = (0..64u32).map(|n| n.wrapping_mul(0x0101_0101)).collect();
        let mut whole = vif1();
        let (vif, vu, out) = (&mut whole.0, &mut whole.1, &mut whole.2);
        vif.write(&[code(cmd::STCYCL, 0, 0x0101), code(0x6c, 16, 0)], vu, out, true);
        vif.write(&words, vu, out, true);
        for piece in [1, 3, 7] {
            let (mut vif, mut vu, mut out) = vif1();
            vif.write(&[code(cmd::STCYCL, 0, 0x0101), code(0x6c, 16, 0)], &mut vu, &mut out, true);
            for chunk in words.chunks(piece) {
                vif.write(chunk, &mut vu, &mut out, true);
            }
            assert!(vu.data == whole.1.data, "pieces of {piece}");
            assert_eq!(vif.read(reg::STAT) & 3, 0);
        }
    }

    fn code(command: u8, num: u32, immediate: u32) -> u32 {
        (u32::from(command) << 24) | (num << 16) | immediate
    }

    fn vif1() -> (Vif, VuMemory, Vec<VifOutput>) {
        (Vif::new(1), VuMemory::vu1(), Vec::new())
    }

    #[test]
    fn unpack_v4_32_copies_quadwords() {
        let (mut vif, mut vu, mut out) = vif1();
        vif.write(&[code(cmd::STCYCL, 0, 0x0101), code(0x6c, 2, 10)], &mut vu, &mut out, true);
        vif.write(&[1, 2, 3, 4, 5, 6, 7], &mut vu, &mut out, true);
        assert_eq!(vif.read(reg::STAT) & 3, stat::VPS_WAITING, "one word short");
        vif.write(&[8], &mut vu, &mut out, true);
        assert_eq!((vu.read_qword(10), vu.read_qword(11)), ([1, 2, 3, 4], [5, 6, 7, 8]));
        assert_eq!(vif.read(reg::STAT) & 3, 0);
    }

    #[test]
    fn small_unpacks_extend_and_spread() {
        let (mut vif, mut vu, mut out) = vif1();
        vif.write(&[code(cmd::STCYCL, 0, 0x0101)], &mut vu, &mut out, true);
        // S-16 signed, V2-8 unsigned, V3-8 signed (reads a 4th byte).
        vif.write(&[code(0x61, 1, 0), 0x0000_8001], &mut vu, &mut out, true);
        assert_eq!(vu.read_qword(0), [0xffff_8001; 4]);
        vif.write(&[code(0x66, 1, 1 | (1 << 14)), 0x0000_80ff], &mut vu, &mut out, true);
        assert_eq!(vu.read_qword(1), [0xff, 0x80, 0xff, 0x80], "xyxy");
        vif.write(&[code(0x6a, 1, 2), 0x7f80_01ff], &mut vu, &mut out, true);
        assert_eq!(vu.read_qword(2), [0xffff_ffff, 1, 0xffff_ff80, 0x7f]);
    }

    #[test]
    fn v4_5_expands_colours() {
        let (mut vif, mut vu, mut out) = vif1();
        vif.write(&[code(cmd::STCYCL, 0, 0x0101), code(0x6f, 2, 0)], &mut vu, &mut out, true);
        vif.write(&[0x0000_ffff | (0x001f << 16)], &mut vu, &mut out, true);
        assert_eq!(vu.read_qword(0), [0xf8, 0xf8, 0xf8, 0x80]);
        assert_eq!(vu.read_qword(1), [0xf8, 0, 0, 0]);
    }

    #[test]
    fn skipping_write_leaves_gaps() {
        let (mut vif, mut vu, mut out) = vif1();
        // CL = 4, WL = 2: write 2 qwords, skip 2.
        vif.write(&[code(cmd::STCYCL, 0, 0x0204), code(0x60, 4, 0)], &mut vu, &mut out, true);
        vif.write(&[1, 2, 3, 4], &mut vu, &mut out, true);
        let x = |i| vu.read_qword(i)[0];
        assert_eq!([x(0), x(1), x(2), x(3), x(4), x(5)], [1, 2, 0, 0, 3, 4]);
    }

    #[test]
    fn filling_write_masks_the_extra_cycles() {
        let (mut vif, mut vu, mut out) = vif1();
        // CL = 1, WL = 2: one vector read per two written; row 1 of the
        // mask takes the second vector from ROW.
        vif.write(&[code(cmd::STROW, 0, 0), 9, 9, 9, 9], &mut vu, &mut out, true);
        vif.write(&[code(cmd::STMASK, 0, 0), 0x0000_5500], &mut vu, &mut out, true);
        vif.write(&[code(cmd::STCYCL, 0, 0x0201), code(0x70, 4, 0)], &mut vu, &mut out, true);
        vif.write(&[1, 2], &mut vu, &mut out, true);
        let x = |i| vu.read_qword(i)[0];
        assert_eq!([x(0), x(1), x(2), x(3)], [1, 9, 2, 9]);
    }

    #[test]
    fn masks_and_modes() {
        let (mut vif, mut vu, mut out) = vif1();
        vu.write_qword(0, [7, 7, 7, 7]);
        vif.write(&[code(cmd::STROW, 0, 0), 10, 20, 30, 40], &mut vu, &mut out, true);
        vif.write(&[code(cmd::STCOL, 0, 0), 100, 0, 0, 0], &mut vu, &mut out, true);
        // x: data, y: row, z: col, w: protected.
        vif.write(&[code(cmd::STMASK, 0, 0), 0b11_10_01_00], &mut vu, &mut out, true);
        vif.write(
            &[code(cmd::STCYCL, 0, 0x0101), code(0x7c, 1, 0), 1, 2, 3, 4],
            &mut vu,
            &mut out,
            true,
        );
        assert_eq!(vu.read_qword(0), [1, 20, 100, 7]);
        // Offset mode adds ROW; difference mode accumulates into ROW.
        vif.write(&[code(cmd::STMOD, 0, 1), code(0x6c, 1, 1), 1, 1, 1, 1], &mut vu, &mut out, true);
        assert_eq!(vu.read_qword(1), [11, 21, 31, 41]);
        vif.write(&[code(cmd::STMOD, 0, 2), code(0x6c, 1, 2), 1, 1, 1, 1], &mut vu, &mut out, true);
        assert_eq!((vu.read_qword(2), vif.read(reg::R0)), ([11, 21, 31, 41], 11));
    }

    #[test]
    fn mpg_uploads_microcode_and_mscal_swaps_the_double_buffer() {
        let (mut vif, mut vu, mut out) = vif1();
        vif.write(&[code(cmd::MPG, 1, 2), 0x1111_1111, 0x2222_2222], &mut vu, &mut out, true);
        assert_eq!(&vu.micro()[16..24], &[0x11, 0x11, 0x11, 0x11, 0x22, 0x22, 0x22, 0x22]);
        vif.write(&[code(cmd::BASE, 0, 0x10), code(cmd::OFFSET, 0, 0x20)], &mut vu, &mut out, true);
        assert_eq!(vif.read(reg::TOPS), 0x10);
        vif.write(&[code(cmd::ITOP, 0, 5), code(cmd::MSCAL, 0, 0x40)], &mut vu, &mut out, true);
        assert_eq!(out.as_slice(), &[VifOutput::Microprogram(Some(0x40))]);
        assert_eq!((vif.read(reg::TOP), vif.read(reg::TOPS), vif.read(reg::ITOP)), (0x10, 0x30, 5));
        assert_ne!(vif.read(reg::STAT) & stat::DBF, 0);
        // FLG adds TOPS to the unpack address.
        vif.write(
            &[code(cmd::STCYCL, 0, 0x0101), code(0x6c, 1, 1 << 15), 1, 2, 3, 4],
            &mut vu,
            &mut out,
            true,
        );
        assert_eq!(vu.read_qword(0x30), [1, 2, 3, 4]);
    }

    #[test]
    fn direct_sends_quadwords_to_the_gif() {
        let (mut vif, mut vu, mut out) = vif1();
        vif.write(&[code(cmd::DIRECT, 0, 1), 1, 2, 3, 4], &mut vu, &mut out, true);
        assert_eq!(out, [VifOutput::Gif(1 | (2 << 32) | (3 << 64) | (4 << 96))]);

        let (mut vif0, mut vu0) = (Vif::new(0), VuMemory::vu0());
        out.clear();
        vif0.write(&[code(cmd::DIRECT, 0, 1), 1], &mut vu0, &mut out, true);
        assert!(out.is_empty() && vif0.stalled(), "VIF0 has no DIRECT: ER1 stall");

        // Three quadwords arriving in uneven pieces, then the next command.
        let words: Vec<u32> = (1..=12).collect();
        let expected: Vec<VifOutput> = words
            .chunks(4)
            .map(|q| VifOutput::Gif(q.iter().rev().fold(0, |a, &w| (a << 32) | u128::from(w))))
            .collect();
        for piece in [1, 3, 5, 12] {
            let (mut vif, mut vu, mut out) = vif1();
            vif.write(&[code(cmd::DIRECT, 0, 3)], &mut vu, &mut out, true);
            for chunk in words.chunks(piece) {
                vif.write(chunk, &mut vu, &mut out, true);
            }
            vif.write(&[code(cmd::MARK, 0, 7)], &mut vu, &mut out, true);
            assert_eq!(out, expected, "pieces of {piece}");
            assert_eq!(vif.read(reg::MARK), 7, "the next command ran");
        }
    }

    #[test]
    fn interrupt_bit_stalls_until_stc() {
        let (mut vif, mut vu, mut out) = vif1();
        let marked = code(cmd::MARK, 0, 0x1234) | (1 << 31);
        vif.write(&[marked, code(cmd::ITOP, 0, 9)], &mut vu, &mut out, true);
        assert_eq!(out, [VifOutput::Interrupt]);
        assert!(vif.stalled());
        assert_eq!(vif.read(reg::ITOPS), 0, "held behind the stall");
        assert_eq!(vif.read(reg::STAT) >> stat::FQC_SHIFT & 0x1f, 1);
        assert!(vif.write_register(reg::FBRST, 8, &mut vu, &mut out));
        assert_eq!((vif.read(reg::ITOPS), vif.read(reg::MARK)), (9, 0x1234));

        // ERR.MII masks the interrupt bit; FIFO stores never stall.
        vif.write_register(reg::ERR, err::MII, &mut vu, &mut out);
        out.clear();
        vif.write(&[marked], &mut vu, &mut out, true);
        assert!(out.is_empty());
        vif.write_register(reg::ERR, 0, &mut vu, &mut out);
        vif.write(&[marked], &mut vu, &mut out, false);
        assert_eq!((out.as_slice(), vif.stalled()), (&[VifOutput::Interrupt][..], false));
    }

    #[test]
    fn reset_keeps_row_and_col() {
        let (mut vif, mut vu, mut out) = vif1();
        vif.write(
            &[code(cmd::STROW, 0, 0), 1, 2, 3, 4, code(cmd::STCYCL, 0, 0x0101)],
            &mut vu,
            &mut out,
            true,
        );
        vif.write_register(reg::FBRST, 1, &mut vu, &mut out);
        assert_eq!((vif.read(reg::R0 + 0x30), vif.read(reg::CYCLE)), (4, 0));
    }
}
