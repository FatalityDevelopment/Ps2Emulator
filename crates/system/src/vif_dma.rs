//! VIF DMA (EE channels 0 and 1): quadwords from EE memory to the VIFs.
//!
//! Normal and source-chain modes are supported, with tag transfer (`TTE`:
//! the upper 64 bits of each tag go to the VIF before its data). Unlike
//! the other channels a transfer can pause: when the VIF stalls (interrupt
//! bit, invalid code, `FBRST`), the channel keeps `MADR`/`QWC`/`TADR` and
//! resumes once `FBRST.STC` wakes the scheduler. Transfers from VIF1 to
//! memory (`DIR` = 0) are not implemented and complete at once.

use crate::{
    System,
    ee_dma::{EeTag, chcr, ee_read, follow_source_tag, is_chain, set_tag},
};

/// `CHCR.DIR`: from memory to the peripheral.
const DIR_FROM_MEMORY: u32 = 1;
/// Guards against malformed chains that never end.
const MAX_TAGS: usize = 1 << 16;

/// Progress of a VIF channel between event batches.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct VifDma {
    /// A transfer is under way (set at the first run after `STR`).
    active: bool,
    /// The current block is the last one (normal mode, or an end tag).
    last_block: bool,
}

impl System {
    /// Runs started VIF transfers. Cheap when both channels are idle.
    #[inline]
    pub(crate) fn run_vif_dma(&mut self) {
        for unit in 0..2 {
            let running = self.bus.dmac.channels[unit].chcr & chcr::STR != 0;
            if running && self.bus.dmac.enabled() && !self.bus.vif[unit].stalled() {
                self.transfer_vif_dma(unit);
            }
        }
    }

    #[cold]
    #[inline(never)]
    fn transfer_vif_dma(&mut self, unit: usize) {
        let channel = self.bus.dmac.channels[unit];
        if !self.bus.vif_dma[unit].active {
            self.bus.vif_dma[unit] = VifDma { active: true, last_block: !is_chain(&channel) };
        }
        if channel.chcr & DIR_FROM_MEMORY == 0 {
            self.bus.vif_dma[unit] = VifDma::default();
            self.bus.dmac.complete(unit);
            self.bus.mark_lines_dirty();
            return;
        }
        for _ in 0..MAX_TAGS {
            if !self.send_vif_block(unit) {
                return; // VIF stalled: resume later
            }
            if self.bus.vif_dma[unit].last_block {
                break;
            }
            let channel = &mut self.bus.dmac.channels[unit];
            let qword = ee_read(&self.bus.ram, self.ee.scratchpad(), channel.tadr);
            let tag = EeTag::decode(qword as u64);
            set_tag(channel, tag);
            let tie = channel.chcr & chcr::TIE != 0;
            let tte = channel.chcr & chcr::TTE != 0;
            let end = follow_source_tag(channel, tag) || (tie && tag.irq);
            self.bus.vif_dma[unit].last_block = end;
            if tte {
                let words = [(qword >> 64) as u32, (qword >> 96) as u32];
                self.bus.write_vif(unit, &words, true);
            }
        }
        self.bus.vif_dma[unit] = VifDma::default();
        self.bus.dmac.complete(unit);
        self.bus.mark_lines_dirty();
    }

    /// Sends the current block. Returns `false` if the VIF stalled first.
    fn send_vif_block(&mut self, unit: usize) -> bool {
        while self.bus.dmac.channels[unit].qwc > 0 {
            if self.bus.vif[unit].stalled() {
                return false;
            }
            let channel = &mut self.bus.dmac.channels[unit];
            let qword = ee_read(&self.bus.ram, self.ee.scratchpad(), channel.madr);
            channel.madr = channel.madr.wrapping_add(16);
            channel.qwc -= 1;
            let words: [u32; 4] = std::array::from_fn(|k| (qword >> (32 * k)) as u32);
            self.bus.write_vif(unit, &words, true);
        }
        !self.bus.vif[unit].stalled()
    }
}
