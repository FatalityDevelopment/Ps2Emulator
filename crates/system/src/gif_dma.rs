//! GIF DMA (EE channel 2, PATH3): quadwords from EE memory to the GIF.
//!
//! Runs when the system services events after a channel start (a `CHCR`
//! write wakes the scheduler), so transfers can read the EE scratchpad.
//! Normal and source-chain modes are supported; interleave mode and tag
//! transfer (TTE) on this channel are not. A transfer completes at once,
//! unless PATH3 is held back (VIF1 `MSKPATH3`, `GIF_MODE.M3R` or
//! `GIF_CTRL.PSE`): the channel then waits.
//!
//! The GIF can drain the MFIFO (see [`crate::mfifo`]); it then pauses when
//! the ring runs dry.

use crate::{
    System,
    dmac::Ring,
    ee_dma::{chain_ends_after_block, chcr, is_chain},
    intc::Interrupt,
    mfifo::ChainState,
};

const GIF: usize = 2;
/// Guards against malformed chains that never end.
const MAX_TAGS: usize = 1 << 16;

impl System {
    /// Runs a started GIF transfer. Cheap when the channel is idle.
    #[inline]
    pub(crate) fn run_gif_dma(&mut self) {
        let running = self.bus.dmac.channels[GIF].chcr & chcr::STR != 0;
        // VIF1's MSKPATH3, GIF_MODE.M3R and GIF_CTRL.PSE hold PATH3 back;
        // releasing them (a register write) wakes the scheduler.
        let held = self.bus.vif[1].path3_masked() || self.bus.gif.path3_held();
        if running && self.bus.dmac.enabled() && !held {
            self.transfer_gif_dma();
        }
    }

    #[cold]
    #[inline(never)]
    fn transfer_gif_dma(&mut self) {
        let mut ring = self.mfifo_ring(GIF);
        let start = self.bus.dmac.starts[GIF];
        if !self.bus.gif_dma.continues(start) {
            // Normal mode is one plain block even while the MFIFO is enabled
            // (PCSX2's `dmaGIF` sets `gspath3done`).
            let channel = &self.bus.dmac.channels[GIF];
            let plain = !is_chain(channel);
            let last_block = plain || chain_ends_after_block(channel);
            self.bus.gif_dma = ChainState::start(last_block, start);
            self.bus.gif_dma.plain = plain;
        }
        if self.bus.gif_dma.plain {
            ring = None;
        }
        let finished = self.send_gif_chain(ring);
        if self.bus.graphics.take_gs_interrupt() {
            self.bus.intc.raise(Interrupt::Gs);
            self.bus.mark_lines_dirty();
        }
        if finished {
            self.finish_chain(GIF, ring);
        }
    }

    /// Sends the part of the current block that lies in one piece in main
    /// RAM, outside the MFIFO: what [`System::next_chain_data`] would read
    /// one quadword at a time. Returns whether there was any.
    fn send_gif_run(&mut self) -> bool {
        let bus = &mut self.bus;
        let channel = &mut bus.dmac.channels[GIF];
        let ram = bus.ram.as_slice();
        let start = channel.madr as usize;
        if start % 16 != 0 || start >= ram.len() {
            return false;
        }
        let count = (channel.qwc as usize).min((ram.len() - start) / 16);
        channel.madr += 16 * count as u32;
        channel.qwc -= count as u32;
        bus.gif_dma.mfifo_empty = false;
        bus.graphics.write_gif_block(ps2_gs::GifPath::Path3, &ram[start..start + 16 * count]);
        true
    }

    /// Sends blocks until the chain ends (`true`) or the MFIFO runs dry.
    fn send_gif_chain(&mut self, ring: Option<Ring>) -> bool {
        for _ in 0..MAX_TAGS {
            while self.bus.dmac.channels[GIF].qwc > 0 {
                if ring.is_none() && self.send_gif_run() {
                    continue;
                }
                let Some(qword) = self.next_chain_data(GIF, ring) else { return false };
                self.bus.graphics.write_gif(ps2_gs::GifPath::Path3, qword);
            }
            if self.bus.gif_dma.last_block || self.next_chain_tag(GIF, ring).is_none() {
                return self.bus.gif_dma.last_block;
            }
        }
        true
    }
}
