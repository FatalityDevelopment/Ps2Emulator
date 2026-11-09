//! SIO2 DMA: IOP channel 11 (IOP RAM → SIO2) and 12 (SIO2 → IOP RAM).
//!
//! SIO2MAN starts channel 12 (replies) and 11 (commands) around each SIO2
//! transfer. Following PCSX2, a channel only transfers with its expected
//! `CHCR` value; the block layout comes from `BCR` (count in the upper
//! half, words per block in the lower). Transfers run at the IOP sync point
//! after they start, input before output.

use crate::{System, iop_dma::IopChannel};

const SIO2_IN: usize = 11;
const SIO2_OUT: usize = 12;
/// `CHCR` for channel 11: start, RAM → device, slice mode.
const CHCR_IN: u32 = 0x0100_0201;
/// `CHCR` for channel 12: start, device → RAM, slice mode.
const CHCR_OUT: u32 = 0x4100_0200;

/// (blocks, bytes per block) from a `BCR` value.
fn blocks(channel: &IopChannel) -> (usize, usize) {
    ((channel.bcr >> 16) as usize, (channel.bcr & 0xffff) as usize * 4)
}

impl System {
    /// Runs pending SIO2 DMA transfers. Cheap when neither channel is busy.
    #[inline]
    pub(crate) fn run_sio2_dma(&mut self) {
        let dma = &self.bus.iop_dma;
        if dma.channels[SIO2_IN].busy() || dma.channels[SIO2_OUT].busy() {
            self.transfer_sio2_dma();
        }
    }

    #[cold]
    #[inline(never)]
    fn transfer_sio2_dma(&mut self) {
        let bus = &mut self.bus;
        if bus.iop_dma.active(SIO2_IN) {
            let channel = &mut bus.iop_dma.channels[SIO2_IN];
            if channel.chcr == CHCR_IN {
                let (count, size) = blocks(channel);
                bus.sio2.begin_dma_block(size);
                for _ in 0..count * size {
                    let [byte] = bus.iop_ram.read::<1>(channel.madr);
                    bus.sio2.dma_write(byte);
                    channel.madr = channel.madr.wrapping_add(1);
                }
            }
            bus.iop_dma.complete(SIO2_IN, &mut bus.iop_intc);
            bus.iop_lines_dirty = true;
        }
        // Replies are collected once all commands have been sent.
        if bus.iop_dma.active(SIO2_OUT) && !bus.iop_dma.channels[SIO2_IN].busy() {
            let channel = &mut bus.iop_dma.channels[SIO2_OUT];
            if channel.chcr == CHCR_OUT {
                let (count, size) = blocks(channel);
                for _ in 0..count * size {
                    let byte = bus.sio2.dma_read();
                    bus.iop_ram.write(channel.madr, [byte]);
                    channel.madr = channel.madr.wrapping_add(1);
                }
            }
            bus.iop_dma.complete(SIO2_OUT, &mut bus.iop_intc);
            bus.iop_lines_dirty = true;
        }
    }
}
