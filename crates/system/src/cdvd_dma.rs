//! CDVD DMA: IOP channel 3 carries sectors from the drive into IOP RAM.
//!
//! A read N-command only progresses while channel 3 is running; sectors
//! arrive as the drive reads them (see `ps2_cdvd`'s timing) and fill the
//! buffer described by `BCR` (blocks × words), then the channel completes
//! and the driver starts it again for the next chunk. `GetToc` writes
//! straight to the channel's `MADR`, as in PCSX2. Jobs are polled at IOP
//! syncs once their deadline has passed.

use crate::{System, iop_intc::IopInterrupt};

const CDVD: usize = 3;

impl System {
    /// Advances the pending CDVD job at EE cycle `now`. Cheap when the
    /// drive is idle or still seeking/reading.
    #[inline]
    pub(crate) fn run_cdvd_dma(&mut self, now: u64) {
        if self.bus.cdvd.next_due() <= now {
            self.transfer_cdvd_dma(now);
        }
    }

    #[cold]
    #[inline(never)]
    fn transfer_cdvd_dma(&mut self, now: u64) {
        let bus = &mut self.bus;
        let dma_running = bus.iop_dma.active(CDVD);
        if !dma_running && !bus.cdvd.job_ignores_dma() {
            return;
        }
        let channel = bus.iop_dma.channels[CDVD];
        let (blocks, words) = (channel.bcr >> 16, channel.bcr & 0xffff);
        let budget = if dma_running { (blocks * words * 4) as usize } else { 0 };

        let mut madr = channel.madr;
        let iop_ram = &mut bus.iop_ram;
        let Some(transfer) = bus.cdvd.transfer(now, budget, |block| {
            for (k, chunk) in block.chunks(4).enumerate() {
                let mut word = [0u8; 4];
                word[..chunk.len()].copy_from_slice(chunk);
                iop_ram.write(madr + 4 * k as u32, word);
            }
            madr = madr.wrapping_add(block.len() as u32);
        }) else {
            return;
        };

        let channel = &mut bus.iop_dma.channels[CDVD];
        channel.madr = madr;
        if words > 0 {
            let used_blocks = transfer.bytes as u32 / (words * 4);
            let remaining = blocks.saturating_sub(used_blocks);
            channel.bcr = (remaining << 16) | words;
        }
        if dma_running && transfer.release_dma {
            bus.iop_dma.complete(CDVD, &mut bus.iop_intc);
        }
        if transfer.finished {
            bus.iop_intc.raise(IopInterrupt::Cdvd);
        }
        bus.iop_lines_dirty = true;
    }
}
