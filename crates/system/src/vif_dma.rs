//! VIF DMA (EE channels 0 and 1): quadwords from EE memory to the VIFs.
//!
//! Normal and source-chain modes are supported, with tag transfer (`TTE`:
//! the upper 64 bits of each tag go to the VIF before its data). Unlike
//! the other channels a transfer can pause: when the VIF stalls (interrupt
//! bit, invalid code, `FBRST`), the channel keeps `MADR`/`QWC`/`TADR` and
//! resumes once `FBRST.STC` wakes the scheduler. VIF1 can also run the
//! other way (`DIR` = 0, normal mode): it moves up to `QWC` quadwords of a
//! GS local→host transfer to `MADR`, as PCSX2's `_VIF1chain` does.
//!
//! VIF1 can drain the MFIFO (see [`crate::mfifo`]); it then also pauses
//! when the ring runs dry. A normal-mode transfer with a count bypasses the
//! ring.

use crate::{
    System,
    dmac::Ring,
    ee_dma::{chain_ends_after_block, chcr, ee_write, is_chain},
    mfifo::ChainState,
};

/// `CHCR.DIR`: from memory to the peripheral.
const DIR_FROM_MEMORY: u32 = 1;
/// Guards against malformed chains that never end.
const MAX_TAGS: usize = 1 << 16;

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
        let mut ring = self.mfifo_ring(unit);
        let start = self.bus.dmac.starts[unit];
        if !self.bus.vif_dma[unit].continues(start) {
            // A normal-mode transfer with a count is one plain block even
            // while the MFIFO is enabled (PCSX2's `dmaVIF1` sets `done`):
            // SOCOM II sends VIF1 packets this way between MFIFO frames.
            // With no count the MFIFO drain starts from the ring's tags.
            let plain = !is_chain(&channel) && (ring.is_none() || channel.qwc > 0);
            let last_block = plain || chain_ends_after_block(&channel);
            self.bus.vif_dma[unit] = ChainState::start(last_block, start);
            self.bus.vif_dma[unit].plain = plain;
        }
        if self.bus.vif_dma[unit].plain {
            ring = None;
        }
        if channel.chcr & DIR_FROM_MEMORY == 0 {
            if unit == 1 {
                self.vif1_download();
            }
            self.finish_chain(unit, None);
            return;
        }
        for _ in 0..MAX_TAGS {
            if !self.send_vif_block(unit, ring) {
                return; // VIF stalled or MFIFO empty: resume later
            }
            if self.bus.vif_dma[unit].last_block {
                break;
            }
            let Some(qword) = self.next_chain_tag(unit, ring) else { return };
            if self.bus.dmac.channels[unit].chcr & chcr::TTE != 0 {
                let words = [(qword >> 64) as u32, (qword >> 96) as u32];
                self.bus.write_vif(unit, &words, true);
            }
        }
        self.finish_chain(unit, ring);
    }

    /// Copies GS local→host data to memory: `min(QWC, data left)`
    /// quadwords.
    fn vif1_download(&mut self) {
        let gs = self.bus.graphics.get().gs.download_qwords();
        let count = self.bus.dmac.channels[1].qwc.min(gs);
        for _ in 0..count {
            let qword = self.bus.graphics.get().gs.read_download();
            let channel = &mut self.bus.dmac.channels[1];
            ee_write(&mut self.bus.ram, self.ee.scratchpad_mut(), channel.madr, qword);
            channel.madr = channel.madr.wrapping_add(16);
            channel.qwc -= 1;
        }
    }

    /// Sends the current block. Returns `false` if the VIF stalled or the
    /// MFIFO ran dry first.
    fn send_vif_block(&mut self, unit: usize, ring: Option<Ring>) -> bool {
        while self.bus.dmac.channels[unit].qwc > 0 {
            if self.bus.vif[unit].stalled() {
                return false;
            }
            let Some(qword) = self.next_chain_data(unit, ring) else { return false };
            let words: [u32; 4] = std::array::from_fn(|k| (qword >> (32 * k)) as u32);
            self.bus.write_vif(unit, &words, true);
        }
        !self.bus.vif[unit].stalled()
    }
}
