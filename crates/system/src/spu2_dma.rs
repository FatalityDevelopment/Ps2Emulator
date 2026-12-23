//! The SPU2 in the system: its clock and its DMA. IOP channel 4 feeds SPU2 core 0 and channel 7 core 1.
//!
//! A started channel transfers at the next IOP sync, as in PCSX2: `CHCR`
//! `0x0100_0201` moves IOP RAM into sound RAM, `0x0100_0200` the other
//! way; the size is `BCR` blocks × words (32-bit). The data moves at once
//! and the channel completes after the time the SPU2 reports
//! ([`Event::Spu2Dma`]), when `MADR` points past the data. Completion only
//! flags the IOP DMA interrupt; the SPU2 interrupt comes from `IRQA`.

use ps2_spu2::Spu2;

use crate::{
    EE_CYCLES_PER_IOP_CYCLE, System, bus::IOP_RAM_SIZE, iop_dma::IopChannel,
    iop_intc::IopInterrupt, memory::Memory, scheduler::Event, system::IOP_SLICE,
};

/// IOP DMA channel of each SPU2 core.
const CHANNELS: [usize; 2] = [4, 7];
/// `CHCR`: start, IOP RAM → SPU2.
const CHCR_WRITE: u32 = 0x0100_0201;
/// `CHCR`: start, SPU2 → IOP RAM.
const CHCR_READ: u32 = 0x0100_0200;

impl System {
    /// Runs the SPU2 up to this IOP sync, then its DMA.
    #[inline]
    pub(crate) fn run_spu2(&mut self, now: u64) {
        let bus = &mut self.bus;
        if bus.spu2.run(IOP_SLICE / EE_CYCLES_PER_IOP_CYCLE) && bus.spu2.take_interrupt() {
            bus.iop_intc.raise(IopInterrupt::Spu2);
            bus.iop_lines_dirty = true;
        }
        self.run_spu2_dma(now);
    }

    /// Starts newly started SPU2 DMA transfers. Cheap when neither channel
    /// is busy.
    #[inline]
    fn run_spu2_dma(&mut self, now: u64) {
        let channels = &self.bus.iop_dma.channels;
        if channels[CHANNELS[0]].busy() || channels[CHANNELS[1]].busy() {
            self.start_spu2_dma(now);
        }
    }

    #[cold]
    #[inline(never)]
    fn start_spu2_dma(&mut self, now: u64) {
        let bus = &mut self.bus;
        for (core, n) in CHANNELS.into_iter().enumerate() {
            if !bus.iop_dma.active(n) || bus.spu2.dma_busy(core) {
                continue;
            }
            let channel = &mut bus.iop_dma.channels[n];
            match transfer(&mut bus.spu2, core, channel, &mut bus.iop_ram) {
                Some(iop_cycles) => {
                    let at = now + iop_cycles * EE_CYCLES_PER_IOP_CYCLE;
                    bus.scheduler.schedule(Event::Spu2Dma(core), at);
                }
                None => {
                    bus.iop_dma.complete(n, &mut bus.iop_intc);
                    bus.iop_lines_dirty = true;
                }
            }
        }
    }

    /// Ends SPU2 core `core`'s transfer ([`Event::Spu2Dma`]).
    pub(crate) fn complete_spu2_dma(&mut self, core: usize) {
        let bus = &mut self.bus;
        bus.spu2.dma_complete(core);
        // The driver may have stopped the channel meanwhile.
        if bus.iop_dma.channels[CHANNELS[core]].busy() {
            bus.iop_dma.complete(CHANNELS[core], &mut bus.iop_intc);
        }
        if bus.spu2.take_interrupt() {
            bus.iop_intc.raise(IopInterrupt::Spu2);
        }
        bus.iop_lines_dirty = true;
    }
}

/// Runs `channel`'s transfer on `core`; returns its duration in IOP cycles,
/// or `None` for an unknown `CHCR` (no data moves, the channel just ends).
fn transfer(
    spu2: &mut Spu2,
    core: usize,
    channel: &mut IopChannel,
    ram: &mut Memory<IOP_RAM_SIZE>,
) -> Option<u64> {
    let words = 2 * (channel.bcr >> 16) as usize * (channel.bcr & 0xffff) as usize;
    let mut madr = channel.madr;
    let cycles = match channel.chcr {
        CHCR_WRITE => spu2.dma_write(core, words, || {
            let word = u16::from_le_bytes(ram.read(madr));
            madr = madr.wrapping_add(2);
            word
        }),
        CHCR_READ => spu2.dma_read(core, words, |word| {
            ram.write(madr, word.to_le_bytes());
            madr = madr.wrapping_add(2);
        }),
        _ => return None,
    };
    channel.madr = madr & 0x00ff_ffff;
    Some(cycles)
}
