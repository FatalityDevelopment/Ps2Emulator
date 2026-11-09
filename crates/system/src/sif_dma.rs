//! SIF DMA: data transfers between the EE and the IOP.
//!
//! Each direction has a 32-word FIFO with a producer and a consumer:
//!
//! | Path | Producer | Consumer |
//! |---|---|---|
//! | SIF0 (IOP → EE) | IOP channel 9, IOP tags in IOP RAM | EE channel 5, EE tags from the FIFO |
//! | SIF1 (EE → IOP) | EE channel 6, EE source chain | IOP channel 10, IOP tags from the FIFO |
//!
//! Packet layouts:
//! - SIF0: each IOP tag (address|flags, word count) is followed in IOP RAM
//!   by an EE tag quadword, which the IOP pushes before the data. Data is
//!   padded with junk words to a whole quadword for the EE side.
//! - SIF1: the IOP tag is the first quadword of the EE-side data
//!   (`[dest|flags, words, junk, junk]`), so the IOP reads 4-word tags.
//!   `CHCR.TTE` additionally pushes the upper half of each EE tag, as in
//!   PCSX2; software does not normally use it on SIF1.
//!
//! Transfers are pumped at every IOP sync point until neither side can make
//! progress, so data moves within one sync slice; per-word DMA timing is
//! not modelled.

use std::collections::VecDeque;

use crate::{System, dmac::Channel, iop_dma};

/// FIFO depth in 32-bit words.
const FIFO_WORDS: usize = 32;
const EE_SIF0: usize = 5;
const EE_SIF1: usize = 6;

/// EE `CHCR` fields.
mod chcr {
    pub(super) const MODE_SHIFT: u32 = 2;
    pub(super) const ASP_SHIFT: u32 = 4;
    pub(super) const TTE: u32 = 1 << 6;
    pub(super) const TIE: u32 = 1 << 7;
    pub(super) const STR: u32 = 1 << 8;
    pub(super) const MODE_CHAIN: u32 = 1;
}

/// EE DMA tag IDs.
mod tag {
    pub(super) const REFE: u32 = 0;
    pub(super) const CNT: u32 = 1;
    pub(super) const NEXT: u32 = 2;
    pub(super) const REF: u32 = 3;
    pub(super) const REFS: u32 = 4;
    pub(super) const CALL: u32 = 5;
    pub(super) const RET: u32 = 6;
    pub(super) const END: u32 = 7;
}

/// IOP tag flags (in the address word): interrupt and end of chain.
const IOP_TAG_END: u32 = (1 << 31) | (1 << 30);

/// A decoded EE DMA tag (the low 64 bits of a tag quadword).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct EeTag {
    qwc: u32,
    id: u32,
    irq: bool,
    addr: u32,
    /// Upper 16 bits of the tag's first word, mirrored into `CHCR.TAG`.
    chcr_tag: u32,
}

impl EeTag {
    fn decode(low: u64) -> Self {
        let word = low as u32;
        Self {
            qwc: word & 0xffff,
            id: (word >> 28) & 7,
            irq: word & (1 << 31) != 0,
            addr: (low >> 32) as u32 & !0xf,
            chcr_tag: word & 0xffff_0000,
        }
    }
}

/// One direction's FIFO and the progress state of both ends.
#[derive(Debug, Clone, Default)]
pub struct SifPath {
    fifo: VecDeque<u32>,
    /// The EE channel has seen its last tag.
    ee_end: bool,
    ee_active: bool,
    /// Words left in the current IOP block, plus padding still to emit.
    iop_words: u32,
    iop_padding: u32,
    /// The IOP channel has seen its last tag.
    iop_end: bool,
    iop_active: bool,
}

impl SifPath {
    fn free(&self) -> usize {
        FIFO_WORDS - self.fifo.len()
    }

    /// Words currently buffered (for diagnostics).
    pub fn buffered(&self) -> usize {
        self.fifo.len()
    }
}

/// Both SIF DMA paths.
#[derive(Debug, Clone, Default)]
pub struct SifDma {
    /// IOP → EE.
    pub sif0: SifPath,
    /// EE → IOP.
    pub sif1: SifPath,
}

impl System {
    /// Moves as much SIF data as both ends allow.
    ///
    /// Runs at every IOP sync, so the idle case (no SIF channel started on
    /// either side) must stay a handful of loads.
    #[inline]
    pub(crate) fn run_sif_dma(&mut self) {
        let ee_busy = |n: usize| self.bus.dmac.channels[n].chcr & chcr::STR != 0;
        let iop_busy = |n: usize| self.bus.iop_dma.channels[n].busy();
        let idle = !(ee_busy(EE_SIF0)
            || ee_busy(EE_SIF1)
            || iop_busy(iop_dma::SIF0)
            || iop_busy(iop_dma::SIF1));
        // The `*_active` flags must also be clear, so a channel stopped by
        // software gets one more pass to reset its transfer state.
        let (sif0, sif1) = (&self.bus.sif_dma.sif0, &self.bus.sif_dma.sif1);
        let stale = sif0.ee_active || sif0.iop_active || sif1.ee_active || sif1.iop_active;
        if idle && !stale {
            return;
        }
        self.pump_sif_dma();
    }

    #[cold]
    #[inline(never)]
    fn pump_sif_dma(&mut self) {
        loop {
            let progress = self.sif0_iop_produce()
                | self.sif0_ee_consume()
                | self.sif1_ee_produce()
                | self.sif1_iop_consume();
            if !progress {
                break;
            }
        }
    }

    fn ee_dma_running(&self, n: usize) -> bool {
        self.bus.dmac.enabled() && self.bus.dmac.channels[n].chcr & chcr::STR != 0
    }

    // ---- SIF0: IOP → EE ----

    /// IOP channel 9: IOP tag + EE tag from IOP RAM, then data and padding.
    fn sif0_iop_produce(&mut self) -> bool {
        let path = &mut self.bus.sif_dma.sif0;
        if !self.bus.iop_dma.active(iop_dma::SIF0) {
            path.iop_active = false;
            return false;
        }
        if !path.iop_active {
            (path.iop_active, path.iop_end, path.iop_words, path.iop_padding) = (true, false, 0, 0);
        }

        let channel = &mut self.bus.iop_dma.channels[iop_dma::SIF0];
        if path.iop_words > 0 {
            let count = (path.iop_words as usize).min(path.free());
            for _ in 0..count {
                path.fifo.push_back(iop_word(&self.bus.iop_ram, channel.madr));
                channel.madr = channel.madr.wrapping_add(4);
            }
            path.iop_words -= count as u32;
            return count > 0;
        }
        if path.iop_padding > 0 {
            let count = (path.iop_padding as usize).min(path.free());
            path.fifo.extend(std::iter::repeat_n(0, count));
            path.iop_padding -= count as u32;
            return count > 0;
        }
        if path.iop_end {
            path.iop_active = false;
            self.bus.iop_dma.complete(iop_dma::SIF0, &mut self.bus.iop_intc);
            self.bus.iop_lines_dirty = true;
            return true;
        }
        if path.free() < 4 {
            return false;
        }
        // IOP tag (address|flags, word count), then the EE tag quadword.
        let tadr = channel.tadr;
        let (data, words) =
            (iop_word(&self.bus.iop_ram, tadr), iop_word(&self.bus.iop_ram, tadr + 4));
        for k in 0..4 {
            path.fifo.push_back(iop_word(&self.bus.iop_ram, tadr + 8 + 4 * k));
        }
        channel.tadr = tadr.wrapping_add(16);
        channel.madr = data & 0x00ff_ffff;
        path.iop_words = words & 0x000f_ffff;
        path.iop_padding = (4 - path.iop_words % 4) % 4;
        path.iop_end = data & IOP_TAG_END != 0;
        true
    }

    /// EE channel 5: destination chain, tags read from the FIFO.
    fn sif0_ee_consume(&mut self) -> bool {
        let running = self.ee_dma_running(EE_SIF0);
        let path = &mut self.bus.sif_dma.sif0;
        if !running {
            path.ee_active = false;
            return false;
        }
        if !path.ee_active {
            (path.ee_active, path.ee_end) = (true, false);
        }

        let channel = &mut self.bus.dmac.channels[EE_SIF0];
        if channel.qwc > 0 {
            let count = (channel.qwc as usize).min(path.fifo.len() / 4);
            for _ in 0..count {
                let qword = pop_qword(&mut path.fifo);
                ee_write(&mut self.bus.ram, self.ee.scratchpad_mut(), channel.madr, qword);
                channel.madr = channel.madr.wrapping_add(16);
            }
            channel.qwc -= count as u32;
            return count > 0;
        }
        if path.ee_end || !is_chain(channel) {
            path.ee_active = false;
            self.bus.dmac.complete(EE_SIF0);
            self.bus.lines_dirty = true;
            return true;
        }
        if path.fifo.len() < 4 {
            return false;
        }
        let tag_qword = pop_qword(&mut path.fifo);
        let tag = EeTag::decode(tag_qword as u64);
        set_tag(channel, tag);
        channel.madr = tag.addr;
        path.ee_end = tag.id == tag::END || (channel.chcr & chcr::TIE != 0 && tag.irq);
        true
    }

    // ---- SIF1: EE → IOP ----

    /// EE channel 6: source chain (or normal mode) into the FIFO.
    fn sif1_ee_produce(&mut self) -> bool {
        let running = self.ee_dma_running(EE_SIF1);
        let path = &mut self.bus.sif_dma.sif1;
        if !running {
            path.ee_active = false;
            return false;
        }
        if !path.ee_active {
            (path.ee_active, path.ee_end) = (true, false);
        }

        let channel = &mut self.bus.dmac.channels[EE_SIF1];
        if channel.qwc > 0 {
            let count = (channel.qwc as usize).min(path.free() / 4);
            for _ in 0..count {
                let qword = ee_read(&self.bus.ram, self.ee.scratchpad(), channel.madr);
                push_qword(&mut path.fifo, qword);
                channel.madr = channel.madr.wrapping_add(16);
            }
            channel.qwc -= count as u32;
            return count > 0;
        }
        if path.ee_end || !is_chain(channel) {
            path.ee_active = false;
            self.bus.dmac.complete(EE_SIF1);
            self.bus.lines_dirty = true;
            return true;
        }
        let tte = channel.chcr & chcr::TTE != 0;
        if tte && path.free() < 2 {
            return false;
        }
        let qword = ee_read(&self.bus.ram, self.ee.scratchpad(), channel.tadr);
        if tte {
            // Tag transfer: the upper half of the EE tag is sent as data.
            path.fifo.push_back((qword >> 64) as u32);
            path.fifo.push_back((qword >> 96) as u32);
        }
        let tag = EeTag::decode(qword as u64);
        set_tag(channel, tag);
        path.ee_end = follow_source_tag(channel, tag) || (channel.chcr & chcr::TIE != 0 && tag.irq);
        true
    }

    /// IOP channel 10: IOP tags and data from the FIFO into IOP RAM.
    fn sif1_iop_consume(&mut self) -> bool {
        let path = &mut self.bus.sif_dma.sif1;
        if !self.bus.iop_dma.active(iop_dma::SIF1) {
            path.iop_active = false;
            return false;
        }
        if !path.iop_active {
            (path.iop_active, path.iop_end, path.iop_words) = (true, false, 0);
        }

        let channel = &mut self.bus.iop_dma.channels[iop_dma::SIF1];
        if path.iop_words > 0 {
            let count = (path.iop_words as usize).min(path.fifo.len());
            for _ in 0..count {
                let word = path.fifo.pop_front().expect("count <= len");
                self.bus.iop_ram.write(channel.madr, word.to_le_bytes());
                channel.madr = channel.madr.wrapping_add(4);
            }
            path.iop_words -= count as u32;
            return count > 0;
        }
        if path.iop_end {
            path.iop_active = false;
            self.bus.iop_dma.complete(iop_dma::SIF1, &mut self.bus.iop_intc);
            self.bus.iop_lines_dirty = true;
            return true;
        }
        if path.fifo.len() < 4 {
            return false;
        }
        // IOP tag: address|flags, word count, two junk words.
        let data = path.fifo.pop_front().expect("len >= 4");
        let words = path.fifo.pop_front().expect("len >= 4");
        path.fifo.drain(..2);
        channel.madr = data & 0x00ff_ffff;
        path.iop_words = words & 0x000f_fffc;
        path.iop_end = data & IOP_TAG_END != 0;
        true
    }
}

/// Whether the EE channel runs in chain mode (otherwise normal mode: one
/// block of `QWC` quadwords, then done).
fn is_chain(channel: &Channel) -> bool {
    (channel.chcr >> chcr::MODE_SHIFT) & 3 == chcr::MODE_CHAIN
}

/// Mirrors a tag into `CHCR.TAG` and loads its quadword count.
fn set_tag(channel: &mut Channel, tag: EeTag) {
    channel.chcr = (channel.chcr & 0xffff) | tag.chcr_tag;
    channel.qwc = tag.qwc;
}

/// Applies source-chain tag semantics to `MADR`/`TADR`/`ASR`. Returns
/// whether the chain ends after this tag's data.
fn follow_source_tag(channel: &mut Channel, tag: EeTag) -> bool {
    let after_tag = channel.tadr.wrapping_add(16);
    match tag.id {
        tag::REFE => {
            channel.madr = tag.addr;
            channel.tadr = after_tag;
            true
        }
        tag::CNT => {
            channel.madr = after_tag;
            channel.tadr = after_tag.wrapping_add(tag.qwc * 16);
            false
        }
        tag::NEXT => {
            channel.madr = after_tag;
            channel.tadr = tag.addr;
            false
        }
        tag::REF | tag::REFS => {
            channel.madr = tag.addr;
            channel.tadr = after_tag;
            false
        }
        tag::CALL => {
            channel.madr = after_tag;
            let depth = ((channel.chcr >> chcr::ASP_SHIFT) & 3) as usize;
            if depth < 2 {
                channel.asr[depth] = after_tag.wrapping_add(tag.qwc * 16);
                set_asp(channel, depth + 1);
            }
            channel.tadr = tag.addr;
            false
        }
        tag::RET => {
            channel.madr = after_tag;
            let depth = ((channel.chcr >> chcr::ASP_SHIFT) & 3) as usize;
            if depth == 0 {
                return true;
            }
            set_asp(channel, depth - 1);
            channel.tadr = channel.asr[depth - 1];
            false
        }
        _ => {
            channel.madr = after_tag;
            true
        }
    }
}

fn set_asp(channel: &mut Channel, depth: usize) {
    let mask = 3 << chcr::ASP_SHIFT;
    channel.chcr = (channel.chcr & !mask) | ((depth as u32) << chcr::ASP_SHIFT);
}

fn iop_word(ram: &crate::memory::Memory<{ crate::bus::IOP_RAM_SIZE }>, addr: u32) -> u32 {
    u32::from_le_bytes(ram.read(addr))
}

/// EE DMA addresses are physical; bit 31 selects the scratchpad.
fn ee_read(
    ram: &crate::memory::Memory<{ crate::bus::RAM_SIZE }>,
    scratchpad: &[u8; ps2_ee::SCRATCHPAD_SIZE],
    addr: u32,
) -> u128 {
    if addr & (1 << 31) != 0 {
        let offset = (addr as usize) & (ps2_ee::SCRATCHPAD_SIZE - 16);
        u128::from_le_bytes(scratchpad[offset..offset + 16].try_into().expect("16 bytes"))
    } else {
        u128::from_le_bytes(ram.read(addr))
    }
}

fn ee_write(
    ram: &mut crate::memory::Memory<{ crate::bus::RAM_SIZE }>,
    scratchpad: &mut [u8; ps2_ee::SCRATCHPAD_SIZE],
    addr: u32,
    value: u128,
) {
    if addr & (1 << 31) != 0 {
        let offset = (addr as usize) & (ps2_ee::SCRATCHPAD_SIZE - 16);
        scratchpad[offset..offset + 16].copy_from_slice(&value.to_le_bytes());
    } else {
        ram.write(addr, value.to_le_bytes());
    }
}

fn push_qword(fifo: &mut VecDeque<u32>, qword: u128) {
    fifo.extend((0..4).map(|k| (qword >> (32 * k)) as u32));
}

fn pop_qword(fifo: &mut VecDeque<u32>) -> u128 {
    (0..4).fold(0, |acc, k| acc | (u128::from(fifo.pop_front().expect("4 words")) << (32 * k)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tag(qwc: u32, id: u32, addr: u32) -> u64 {
        (u64::from(addr) << 32) | u64::from((id << 28) | qwc)
    }

    #[test]
    fn decodes_ee_tags() {
        let decoded = EeTag::decode(tag(3, tag::REF, 0x1230) | (1 << 31));
        assert_eq!(
            (decoded.qwc, decoded.id, decoded.irq, decoded.addr),
            (3, tag::REF, true, 0x1230)
        );
    }

    #[test]
    fn source_chain_call_and_ret_use_the_address_stack() {
        let mut channel = Channel { tadr: 0x100, ..Channel::default() };
        let call = EeTag::decode(tag(2, tag::CALL, 0x800));
        assert!(!follow_source_tag(&mut channel, call));
        assert_eq!((channel.madr, channel.tadr, channel.asr[0]), (0x110, 0x800, 0x130));
        let ret = EeTag::decode(tag(0, tag::RET, 0));
        assert!(!follow_source_tag(&mut channel, ret));
        assert_eq!(channel.tadr, 0x130);
        assert!(follow_source_tag(&mut channel, ret), "RET with an empty stack ends");
    }

    #[test]
    fn cnt_and_next_advance_tadr() {
        let mut channel = Channel { tadr: 0x100, ..Channel::default() };
        follow_source_tag(&mut channel, EeTag::decode(tag(2, tag::CNT, 0)));
        assert_eq!((channel.madr, channel.tadr), (0x110, 0x130));
        follow_source_tag(&mut channel, EeTag::decode(tag(1, tag::NEXT, 0x400)));
        assert_eq!((channel.madr, channel.tadr), (0x140, 0x400));
    }

    #[test]
    fn qword_fifo_round_trip() {
        let mut fifo = VecDeque::new();
        let value = 0x0011_2233_4455_6677_8899_aabb_ccdd_eeffu128;
        push_qword(&mut fifo, value);
        assert_eq!(fifo[0], 0xccdd_eeff);
        assert_eq!(pop_qword(&mut fifo), value);
    }
}
