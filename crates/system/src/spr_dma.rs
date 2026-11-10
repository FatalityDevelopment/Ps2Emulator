//! Scratchpad DMA (EE channels 8 and 9): quadwords between the EE
//! scratchpad (`SADR`, 16 KiB) and main memory (`MADR`).
//!
//! Follows PCSX2 (`SPR.cpp`):
//! - normal mode moves `QWC` quadwords;
//! - interleave mode moves `D_SQWC.TQWC` quadwords at a time (all of them
//!   if 0), skipping `D_SQWC.SQWC` quadwords of memory after each block;
//! - chain mode for SPR_TO (channel 9) is a source chain read from memory,
//!   with `TTE` copying each tag quadword into the scratchpad first; for
//!   SPR_FROM (channel 8) it is a destination chain whose tags sit in the
//!   scratchpad ahead of their data: `ADDR` becomes `MADR`, `CNT`/`CNTS`
//!   continue and `END` stops.
//!
//! While `D_CTRL.MFD` enables the MFIFO, SPR_FROM's `MADR` is folded into
//! the ring buffer (`D_RBOR` + (`MADR` & `D_RBSR`)) before and after each
//! quadword, so it fills the ring that VIF1 or the GIF drains.
//!
//! Transfers complete at once. Stall control is not modelled.

use crate::{
    System,
    dmac::Ring,
    ee_dma::{EeTag, chcr, ee_read, ee_write, follow_source_tag, is_chain, set_tag},
};

const FROM_SPR: usize = 8;
const TO_SPR: usize = 9;
/// `CHCR.MOD` value for interleave mode.
const MODE_INTERLEAVE: u32 = 2;
/// Scratchpad addresses wrap at 16 KiB.
const SADR_MASK: u32 = 0x3ff0;
/// Guards against malformed chains that never end.
const MAX_TAGS: usize = 1 << 16;

impl System {
    /// Runs started scratchpad transfers. Cheap when both are idle.
    #[inline]
    pub(crate) fn run_spr_dma(&mut self) {
        for n in [FROM_SPR, TO_SPR] {
            if self.bus.dmac.channels[n].chcr & chcr::STR != 0 && self.bus.dmac.enabled() {
                self.transfer_spr_dma(n);
            }
        }
    }

    #[cold]
    #[inline(never)]
    fn transfer_spr_dma(&mut self, n: usize) {
        let channel = self.bus.dmac.channels[n];
        let mode = (channel.chcr >> chcr::MODE_SHIFT) & 3;
        if mode == MODE_INTERLEAVE {
            self.spr_interleave(n);
        } else {
            self.spr_block(n);
            if is_chain(&channel) {
                for _ in 0..MAX_TAGS {
                    if self.spr_next_tag(n) {
                        break;
                    }
                }
            }
        }
        self.bus.dmac.complete(n);
        self.bus.mark_lines_dirty();
    }

    /// Reads the next chain tag and moves its data. Returns whether the
    /// chain has ended.
    fn spr_next_tag(&mut self, n: usize) -> bool {
        let channel = &mut self.bus.dmac.channels[n];
        let tie = channel.chcr & chcr::TIE != 0;
        let (tag, end) = if n == FROM_SPR {
            let offset = (channel.sadr & SADR_MASK) as usize;
            let raw = &self.ee.scratchpad()[offset..offset + 16];
            let qword = u128::from_le_bytes(raw.try_into().expect("16 bytes"));
            let tag = EeTag::decode(qword as u64);
            channel.sadr = (channel.sadr + 16) & SADR_MASK;
            set_tag(channel, tag);
            channel.madr = (qword >> 32) as u32;
            // CNTS (0) and CNT (1) continue; END (7) and the rest stop.
            (tag, !matches!(tag.id, 0 | 1))
        } else {
            let qword = ee_read(&self.bus.ram, self.ee.scratchpad(), channel.tadr);
            let tag = EeTag::decode(qword as u64);
            set_tag(channel, tag);
            let end = follow_source_tag(channel, tag);
            if channel.chcr & chcr::TTE != 0 {
                let sadr = channel.sadr & SADR_MASK;
                write_scratchpad(self.ee.scratchpad_mut(), sadr, qword);
                channel.sadr = (sadr + 16) & SADR_MASK;
            }
            (tag, end)
        };
        self.spr_block(n);
        end || (tie && tag.irq)
    }

    /// Moves the channel's `QWC` quadwords between `MADR` and `SADR`.
    fn spr_block(&mut self, n: usize) {
        let qwc = self.bus.dmac.channels[n].qwc;
        self.spr_copy(n, qwc);
        self.bus.dmac.channels[n].qwc = 0;
        self.bus.dmac.update_stall_address(n);
    }

    /// Interleave mode: blocks of `TQWC` with `SQWC` skipped in memory.
    fn spr_interleave(&mut self, n: usize) {
        let sqwc = self.bus.dmac.sqwc();
        let (skip, block) = (sqwc & 0xff, (sqwc >> 16) & 0xff);
        let mut remaining = self.bus.dmac.channels[n].qwc;
        let block = if block == 0 { remaining } else { block };
        while remaining > 0 {
            let count = block.min(remaining);
            self.spr_copy(n, count);
            remaining -= count;
            let ring = self.spr_ring(n);
            let channel = &mut self.bus.dmac.channels[n];
            channel.madr = channel.madr.wrapping_add(skip * 16);
            if let Some(ring) = ring {
                channel.madr = ring.wrap(channel.madr);
            }
        }
        self.bus.dmac.channels[n].qwc = 0;
        self.bus.dmac.update_stall_address(n);
    }

    /// Copies `count` quadwords in the channel's direction, advancing
    /// `MADR` and `SADR`.
    fn spr_copy(&mut self, n: usize, count: u32) {
        let ring = self.spr_ring(n);
        for _ in 0..count {
            let channel = &mut self.bus.dmac.channels[n];
            let sadr = channel.sadr & SADR_MASK;
            if let Some(ring) = ring {
                channel.madr = ring.wrap(channel.madr);
            }
            if n == FROM_SPR {
                let offset = sadr as usize;
                let raw = &self.ee.scratchpad()[offset..offset + 16];
                let qword = u128::from_le_bytes(raw.try_into().expect("16 bytes"));
                ee_write(&mut self.bus.ram, self.ee.scratchpad_mut(), channel.madr, qword);
            } else {
                let qword = ee_read(&self.bus.ram, self.ee.scratchpad(), channel.madr);
                write_scratchpad(self.ee.scratchpad_mut(), sadr, qword);
            }
            channel.madr = channel.madr.wrapping_add(16);
            if let Some(ring) = ring {
                channel.madr = ring.wrap(channel.madr);
            }
            channel.sadr = (sadr + 16) & SADR_MASK;
        }
    }

    /// The MFIFO ring SPR_FROM writes into, if the MFIFO is enabled.
    fn spr_ring(&self, n: usize) -> Option<Ring> {
        let (_, ring) = self.bus.dmac.mfifo().filter(|_| n == FROM_SPR)?;
        Some(ring)
    }
}

fn write_scratchpad(scratchpad: &mut [u8; ps2_ee::SCRATCHPAD_SIZE], sadr: u32, qword: u128) {
    let offset = sadr as usize;
    scratchpad[offset..offset + 16].copy_from_slice(&qword.to_le_bytes());
}
