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

use crate::{
    System,
    ee_dma::{EeTag, chcr, ee_read, ee_write, follow_source_tag, is_chain, set_tag, tag},
    iop_dma,
};

/// FIFO depth in 32-bit words.
const FIFO_WORDS: usize = 32;
const EE_SIF0: usize = 5;
const EE_SIF1: usize = 6;

/// IOP tag flags (in the address word): interrupt and end of chain.
const IOP_TAG_END: u32 = (1 << 31) | (1 << 30);

/// One direction's FIFO and the progress state of both ends.
#[derive(Debug, Clone, Default)]
pub struct SifPath {
    fifo: VecDeque<u32>,
    /// The EE channel has seen its last tag.
    ee_end: bool,
    ee_active: bool,
    /// The EE channel waits on stall control (`D_STAT.SIS` raised).
    ee_stalled: bool,
    /// Words left in the current IOP block, plus padding still to emit.
    iop_words: u32,
    iop_padding: u32,
    /// The IOP channel has seen its last tag.
    iop_end: bool,
    iop_active: bool,
}

ps2_state::fields!(SifPath {
    fifo,
    ee_end,
    ee_active,
    ee_stalled,
    iop_words,
    iop_padding,
    iop_end,
    iop_active,
});
ps2_state::fields!(SifDma { sif0, sif1 });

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
            if channel.qwc == 0 {
                self.bus.dmac.update_stall_address(EE_SIF0);
            }
            return count > 0;
        }
        if path.ee_end || !is_chain(channel) {
            path.ee_active = false;
            self.bus.dmac.complete(EE_SIF0);
            self.bus.mark_lines_dirty();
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
        // A CNTS tag publishes its destination as the stall address.
        self.bus.dmac.update_stall_address(EE_SIF0);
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
            let wanted = channel.qwc.min((path.free() / 4) as u32);
            // Stall control: never read past D_STADR (raise SIS once).
            let count = self.bus.dmac.stall_allowance(EE_SIF1, wanted) as usize;
            if count == 0 && wanted > 0 {
                if !std::mem::replace(&mut path.ee_stalled, true) {
                    self.bus.dmac.stall_interrupt();
                    self.bus.mark_lines_dirty();
                }
                return false;
            }
            path.ee_stalled = false;
            let channel = &mut self.bus.dmac.channels[EE_SIF1];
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
            self.bus.mark_lines_dirty();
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

fn iop_word(ram: &crate::memory::Memory<{ crate::bus::IOP_RAM_SIZE }>, addr: u32) -> u32 {
    u32::from_le_bytes(ram.read(addr))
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

    #[test]
    fn qword_fifo_round_trip() {
        let mut fifo = VecDeque::new();
        let value = 0x0011_2233_4455_6677_8899_aabb_ccdd_eeffu128;
        push_qword(&mut fifo, value);
        assert_eq!(fifo[0], 0xccdd_eeff);
        assert_eq!(pop_qword(&mut fifo), value);
    }
}
