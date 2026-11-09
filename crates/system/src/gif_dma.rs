//! GIF DMA: EE DMAC channel 2 feeds GIF packets to the GS (PATH3).
//!
//! The channel runs in normal mode (one block of `QWC` quadwords at `MADR`)
//! or source-chain mode (DMA tags at `TADR`, shared semantics in
//! [`crate::ee_dma`]). A transfer runs from [`Event::GifDma`], which the bus
//! schedules whenever a DMAC or GIF register write may let the channel
//! run; the data moves at once and the channel completes in the same
//! event (bus timing is not modelled). A runaway chain is cut into slices
//! of [`SLICE_QWORDS`] so other events keep running. `CHCR.TTE` is ignored
//! (the GIF does not take tag halves).

use crate::{
    System,
    ee_dma::{EeTag, chcr, ee_read, follow_source_tag, is_chain, set_tag},
    intc::Interrupt,
    scheduler::Event,
};

/// EE DMAC channel number of the GIF.
pub(crate) const GIF_CHANNEL: usize = 2;
/// Quadwords moved per event before yielding to other events.
const SLICE_QWORDS: u32 = 1 << 16;
/// EE cycles before a yielded transfer continues.
const SLICE_DELAY: u64 = 64;

impl System {
    /// Runs channel 2 if it is started, enabled and PATH3 is open.
    pub(crate) fn run_gif_dma(&mut self, now: u64) {
        let bus = &mut self.bus;
        let mut budget = SLICE_QWORDS;
        loop {
            let running = bus.dmac.channels[GIF_CHANNEL].chcr & chcr::STR != 0;
            if !running || !bus.dmac.enabled() || !bus.gif_regs.path3_open() {
                return;
            }
            let channel = &mut bus.dmac.channels[GIF_CHANNEL];
            if budget == 0 {
                bus.scheduler.schedule(Event::GifDma, now + SLICE_DELAY);
                return;
            }
            if channel.qwc > 0 {
                let count = channel.qwc.min(budget);
                let mut interrupt = false;
                for _ in 0..count {
                    let qword = ee_read(&bus.ram, self.ee.scratchpad(), channel.madr);
                    interrupt |= bus.gif.write(&mut bus.gs, qword);
                    channel.madr = channel.madr.wrapping_add(16);
                }
                channel.qwc -= count;
                budget -= count;
                if interrupt {
                    bus.intc.raise(Interrupt::Gs);
                }
                continue;
            }
            if bus.gif_chain_end || !is_chain(channel) {
                bus.gif_chain_end = false;
                bus.dmac.complete(GIF_CHANNEL);
                bus.mark_lines_dirty();
                return;
            }
            let qword = ee_read(&bus.ram, self.ee.scratchpad(), channel.tadr);
            let tag = EeTag::decode(qword as u64);
            set_tag(channel, tag);
            let irq = channel.chcr & chcr::TIE != 0 && tag.irq;
            bus.gif_chain_end = follow_source_tag(channel, tag) || irq;
            budget -= 1;
        }
    }
}
