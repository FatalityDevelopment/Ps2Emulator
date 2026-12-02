//! DEV9: IOP DMA channel 8 and the adapter's interrupt.
//!
//! As in PCSX2, a started channel 8 transfers at the next IOP sync:
//! `CHCR` `0x0100_0201` moves IOP RAM to the device, `0x0100_0200` the
//! other way, `BCR` blocks × words (32-bit). A channel serving the SMAP
//! completes at once (its FIFOs take a whole block); one routed to the
//! hard disk completes once its bytes have all passed through the SPEED's
//! FIFO, which may take until the drive has the data (with no drive, never).
//! Received frames move from the network backend into the adapter at the
//! same point, and a raised DEV9 cause interrupts the IOP.

use crate::{System, iop_intc::IopInterrupt};

const CHANNEL: usize = 8;
/// `CHCR`: start, IOP RAM → DEV9.
const CHCR_WRITE: u32 = 0x0100_0201;
/// `CHCR`: start, DEV9 → IOP RAM.
const CHCR_READ: u32 = 0x0100_0200;

impl System {
    /// Runs channel 8 and the adapter. Cheap while the adapter is absent
    /// (channel 8 then never completes, as in PCSX2).
    #[inline]
    pub(crate) fn run_dev9(&mut self) {
        if self.bus.dev9.enabled() {
            self.service_dev9();
        }
    }

    #[cold]
    #[inline(never)]
    fn service_dev9(&mut self) {
        let bus = &mut self.bus;
        if bus.iop_dma.active(CHANNEL) && bus.dev9.dma_ready() {
            let channel = &bus.iop_dma.channels[CHANNEL];
            let (madr, chcr) = (channel.madr, channel.chcr);
            let bytes = 4 * (channel.bcr >> 16) as usize * (channel.bcr & 0xffff) as usize;
            // Only the start, direction and busy bits count (PCSX2's
            // `psxDma8` masks the same way): dev9.irx starts its transfers
            // with bit 30 set too (0x4100_0200 | direction).
            let complete = match chcr & CHCR_WRITE {
                CHCR_WRITE => {
                    // A hard disk transfer under way already holds its bytes.
                    let data: Vec<u8> = if bus.dev9.dma_wants_data() {
                        (0..bytes as u32)
                            .map(|k| bus.iop_ram.read::<1>(madr.wrapping_add(k))[0])
                            .collect()
                    } else {
                        Vec::new()
                    };
                    bus.dev9.dma_write(&data)
                }
                CHCR_READ => {
                    // Untouched bytes write back what IOP RAM held.
                    let mut data: Vec<u8> = (0..bytes as u32)
                        .map(|k| bus.iop_ram.read::<1>(madr.wrapping_add(k))[0])
                        .collect();
                    let complete = bus.dev9.dma_read(&mut data);
                    for (k, byte) in data.into_iter().enumerate() {
                        bus.iop_ram.write(madr.wrapping_add(k as u32), [byte]);
                    }
                    complete
                }
                _ => false,
            };
            if complete {
                bus.iop_dma.complete(CHANNEL, &mut bus.iop_intc);
                bus.iop_lines_dirty = true;
            }
        }
        bus.dev9.poll();
        if bus.dev9.take_interrupt() {
            // The DEV9 line (shared with PCMCIA on older models).
            bus.iop_intc.raise(IopInterrupt::Pcmcia);
            bus.iop_lines_dirty = true;
        }
    }
}
