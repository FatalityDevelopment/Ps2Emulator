//! GIF DMA (EE channel 2, PATH3): quadwords from EE memory to the GIF.
//!
//! Runs when the system services events after a channel start (a `CHCR`
//! write wakes the scheduler), so transfers can read the EE scratchpad.
//! Normal and source-chain modes are supported; interleave mode and tag
//! transfer (TTE) on this channel are not. A transfer completes at once,
//! unless VIF1 masks PATH3 (`MSKPATH3`): the channel then waits.

use crate::{
    System,
    ee_dma::{EeTag, chcr, ee_read, follow_source_tag, is_chain, set_tag},
    intc::Interrupt,
};

const GIF: usize = 2;
/// Guards against malformed chains that never end.
const MAX_TAGS: usize = 1 << 16;

impl System {
    /// Runs a started GIF transfer. Cheap when the channel is idle.
    #[inline]
    pub(crate) fn run_gif_dma(&mut self) {
        let running = self.bus.dmac.channels[GIF].chcr & chcr::STR != 0;
        // VIF1's MSKPATH3 holds PATH3 back; unmasking wakes the scheduler.
        if running && self.bus.dmac.enabled() && !self.bus.vif[1].path3_masked() {
            self.transfer_gif_dma();
        }
    }

    #[cold]
    #[inline(never)]
    fn transfer_gif_dma(&mut self) {
        let chain = is_chain(&self.bus.dmac.channels[GIF]);
        self.send_gif_block();
        if chain {
            for _ in 0..MAX_TAGS {
                let channel = &mut self.bus.dmac.channels[GIF];
                let qword = ee_read(&self.bus.ram, self.ee.scratchpad(), channel.tadr);
                let tag = EeTag::decode(qword as u64);
                set_tag(channel, tag);
                let end =
                    follow_source_tag(channel, tag) || (channel.chcr & chcr::TIE != 0 && tag.irq);
                self.send_gif_block();
                if end {
                    break;
                }
            }
        }
        self.bus.dmac.complete(GIF);
        if self.bus.gs.take_interrupt() {
            self.bus.intc.raise(Interrupt::Gs);
        }
        self.bus.mark_lines_dirty();
    }

    /// Sends the channel's current `QWC` quadwords from `MADR` to the GIF.
    fn send_gif_block(&mut self) {
        let channel = &mut self.bus.dmac.channels[GIF];
        for _ in 0..channel.qwc {
            let qword = ee_read(&self.bus.ram, self.ee.scratchpad(), channel.madr);
            self.bus.gs.write_gif(qword);
            channel.madr = channel.madr.wrapping_add(16);
        }
        channel.qwc = 0;
    }
}
