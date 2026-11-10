//! IPU DMA: channel 4 (`IPU_TO`) feeds the IPU input FIFO from memory,
//! channel 3 (`IPU_FROM`) drains its output FIFO to memory.
//!
//! Following PCSX2 (`IPUdma.cpp`): `IPU_TO` runs in normal or source-chain
//! mode, `IPU_FROM` in normal mode. Both move data only while the FIFOs
//! allow and pause otherwise, resuming at a later event batch (any IPU
//! register or FIFO access wakes the scheduler).

use crate::{
    System,
    ee_dma::{EeTag, chcr, ee_read, ee_write, follow_source_tag, is_chain, set_tag},
};

const IPU_FROM: usize = 3;
const IPU_TO: usize = 4;

impl System {
    /// Runs started IPU transfers. Cheap when both channels are idle.
    #[inline]
    pub(crate) fn run_ipu_dma(&mut self) {
        let running = |n: usize| self.bus.dmac.channels[n].chcr & chcr::STR != 0;
        if (running(IPU_TO) || running(IPU_FROM)) && self.bus.dmac.enabled() {
            self.transfer_ipu_dma();
        }
    }

    #[cold]
    #[inline(never)]
    fn transfer_ipu_dma(&mut self) {
        // Alternate until neither side can move: input lets commands
        // produce output, draining output never blocks input here.
        loop {
            let fed = self.feed_ipu();
            let drained = self.drain_ipu();
            if !fed && !drained {
                break;
            }
        }
        self.bus.sync_ipu();
    }

    /// Moves quadwords from memory into the IPU. Returns whether any moved
    /// or the channel finished.
    fn feed_ipu(&mut self) -> bool {
        if self.bus.dmac.channels[IPU_TO].chcr & chcr::STR == 0 {
            return false;
        }
        let mut progress = false;
        let mut last = self
            .bus
            .ipu_to_last_block
            .unwrap_or_else(|| !is_chain(&self.bus.dmac.channels[IPU_TO]));
        loop {
            while self.bus.dmac.channels[IPU_TO].qwc > 0 {
                if !self.bus.ipu.input_space() {
                    self.bus.ipu_to_last_block = Some(last);
                    return progress;
                }
                let channel = &mut self.bus.dmac.channels[IPU_TO];
                let qword = ee_read(&self.bus.ram, self.ee.scratchpad(), channel.madr);
                channel.madr = channel.madr.wrapping_add(16);
                channel.qwc -= 1;
                self.bus.ipu.push_input(qword);
                progress = true;
            }
            if last {
                break;
            }
            let channel = &mut self.bus.dmac.channels[IPU_TO];
            let qword = ee_read(&self.bus.ram, self.ee.scratchpad(), channel.tadr);
            let tag = EeTag::decode(qword as u64);
            set_tag(channel, tag);
            let tie = channel.chcr & chcr::TIE != 0;
            last = follow_source_tag(channel, tag) || (tie && tag.irq);
            progress = true;
        }
        self.bus.ipu_to_last_block = None;
        self.bus.dmac.complete(IPU_TO);
        true
    }

    /// Moves output quadwords to memory. Returns whether any moved.
    fn drain_ipu(&mut self) -> bool {
        if self.bus.dmac.channels[IPU_FROM].chcr & chcr::STR == 0 {
            return false;
        }
        let mut progress = false;
        while self.bus.dmac.channels[IPU_FROM].qwc > 0 {
            let Some(qword) = self.bus.ipu.pop_output() else { break };
            let channel = &mut self.bus.dmac.channels[IPU_FROM];
            ee_write(&mut self.bus.ram, self.ee.scratchpad_mut(), channel.madr, qword);
            channel.madr = channel.madr.wrapping_add(16);
            channel.qwc -= 1;
            progress = true;
        }
        if progress {
            self.bus.dmac.update_stall_address(IPU_FROM);
        }
        if self.bus.dmac.channels[IPU_FROM].qwc == 0 {
            self.bus.dmac.complete(IPU_FROM);
            progress = true;
        }
        progress
    }
}
