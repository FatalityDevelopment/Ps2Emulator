//! Source-chain progress shared by the channels that can pause mid-transfer
//! (VIF0/VIF1 and the GIF), and the MFIFO drain that VIF1 or the GIF runs.
//!
//! When `D_CTRL.MFD` selects a drain channel, it reads tags and data from
//! the ring buffer that `SPR_FROM` fills (following PCSX2's
//! `Vif1_MFIFO.cpp` and `Gif.cpp`): it runs as a source chain (a normal-mode
//! transfer is still one plain block from `MADR`),
//! `TADR` and ring-resident data addresses wrap into the ring, and it never
//! reads past `SPR_FROM.MADR`. Catching up raises `D_STAT.MEIS` once and
//! pauses the channel; it is retried at every event batch (after the
//! scratchpad DMA), so new data resumes it.
//!
//! Under stall control (`D_CTRL.STD`), a `REFS` tag whose data runs past
//! `D_STADR` is not taken: the channel raises `D_STAT.SIS` once and reads
//! the tag again at the next batch, as PCSX2's `Gif.cpp` does.

use crate::{
    System,
    dmac::Ring,
    ee_dma::{EeTag, chcr, ee_read, follow_source_tag, set_tag, tag},
};

const GIF: usize = 2;
const SPR_FROM: usize = 8;

/// Progress of a pausable source-chain transfer between event batches.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct ChainState {
    /// A transfer is under way (set at the first run after `STR`).
    pub(crate) active: bool,
    /// The channel's start count when this transfer began: a different
    /// count means software stopped the channel and started another
    /// transfer, so this state is stale.
    start: u64,
    /// The current block is the last one (normal mode, or an end tag).
    pub(crate) last_block: bool,
    /// The transfer is one normal-mode block, which never uses the MFIFO.
    pub(crate) plain: bool,
    /// The current block came from an `END` tag (MFIFO: `TADR` then
    /// follows its data, so a drained ring ends with `TADR == SPR_FROM.MADR`).
    end_tag: bool,
    /// Paused on an empty MFIFO; `D_STAT.MEIS` has been raised for it.
    pub(crate) mfifo_empty: bool,
    /// Paused by stall control; `D_STAT.SIS` has been raised for it.
    stalled: bool,
}

ps2_state::fields!(ChainState { active, start, last_block, plain, end_tag, mfifo_empty, stalled });

impl ChainState {
    /// State at the first run after `STR`, the channel's `start`-th
    /// transfer; `last_block` for normal mode.
    pub(crate) fn start(last_block: bool, start: u64) -> Self {
        Self { active: true, last_block, start, ..Self::default() }
    }

    /// Whether this state belongs to the channel's `start`-th transfer,
    /// still under way. Software can abort a paused transfer (an MFIFO
    /// drain waiting for data, a stalled VIF) by clearing `STR` and then
    /// start an unrelated one, which must not inherit the old chain.
    pub(crate) fn continues(&self, start: u64) -> bool {
        self.active && self.start == start
    }
}

impl System {
    /// The MFIFO ring if channel `n` drains it.
    pub(crate) fn mfifo_ring(&self, n: usize) -> Option<Ring> {
        self.bus.dmac.mfifo().filter(|&(drain, _)| drain == n).map(|(_, ring)| ring)
    }

    fn chain_state(&mut self, n: usize) -> &mut ChainState {
        if n == GIF { &mut self.bus.gif_dma } else { &mut self.bus.vif_dma[n] }
    }

    /// Reads channel `n`'s next source-chain tag and applies it (`QWC`,
    /// `MADR`, `TADR`, end of chain). Returns the tag quadword, or `None`
    /// if the channel drains the MFIFO and the ring holds no tag yet, or
    /// stall control holds the tag's data back.
    pub(crate) fn next_chain_tag(&mut self, n: usize, ring: Option<Ring>) -> Option<u128> {
        let fill = self.bus.dmac.channels[SPR_FROM].madr;
        let channel = &mut self.bus.dmac.channels[n];
        if let Some(ring) = ring {
            channel.tadr = ring.wrap(channel.tadr);
            if ring.queued(channel.tadr, fill) == 0 {
                self.report_mfifo_empty(n);
                return None;
            }
        }
        let before = *channel;
        let qword = ee_read(&self.bus.ram, self.ee.scratchpad(), channel.tadr);
        let decoded = EeTag::decode(qword as u64);
        set_tag(channel, decoded);
        let tie = channel.chcr & chcr::TIE != 0;
        let end = follow_source_tag(channel, decoded) || (tie && decoded.irq);
        if let Some(ring) = ring {
            // Data that follows its tag stays in the ring; REF-style
            // addresses may point anywhere.
            if !matches!(decoded.id, tag::REFE | tag::REF | tag::REFS) {
                channel.madr = ring.wrap(channel.madr);
            }
            channel.tadr = ring.wrap(channel.tadr);
        }
        let qwc = self.bus.dmac.channels[n].qwc;
        if self.bus.dmac.stall_allowance(n, qwc) < qwc {
            self.bus.dmac.channels[n] = before;
            if !std::mem::replace(&mut self.chain_state(n).stalled, true) {
                self.bus.dmac.stall_interrupt();
                self.bus.mark_lines_dirty();
            }
            return None;
        }
        let state = self.chain_state(n);
        state.stalled = false;
        state.last_block = end;
        state.end_tag = decoded.id == tag::END;
        state.mfifo_empty = false;
        Some(qword)
    }

    /// Reads channel `n`'s next data quadword at `MADR` and advances it.
    /// Returns `None` if the data lies in the MFIFO ring and has not been
    /// written yet. The caller checks `QWC` > 0.
    pub(crate) fn next_chain_data(&mut self, n: usize, ring: Option<Ring>) -> Option<u128> {
        let fill = self.bus.dmac.channels[SPR_FROM].madr;
        let end_tag = self.chain_state(n).end_tag;
        let channel = &mut self.bus.dmac.channels[n];
        let in_ring = ring.filter(|r| r.contains(channel.madr));
        if in_ring.is_some_and(|r| r.queued(channel.madr, fill) == 0) {
            self.report_mfifo_empty(n);
            return None;
        }
        let qword = ee_read(&self.bus.ram, self.ee.scratchpad(), channel.madr);
        channel.madr = channel.madr.wrapping_add(16);
        if let Some(ring) = in_ring {
            channel.madr = ring.wrap(channel.madr);
            if end_tag {
                channel.tadr = channel.madr;
            }
        }
        channel.qwc -= 1;
        self.chain_state(n).mfifo_empty = false;
        Some(qword)
    }

    /// Ends channel `n`'s transfer: `D_STAT.MEIS` if it drained the ring,
    /// then the channel interrupt.
    pub(crate) fn finish_chain(&mut self, n: usize, ring: Option<Ring>) {
        if let Some(ring) = ring {
            let fill = self.bus.dmac.channels[SPR_FROM].madr;
            if ring.queued(self.bus.dmac.channels[n].tadr, fill) == 0 {
                self.bus.dmac.mfifo_empty();
            }
        }
        *self.chain_state(n) = ChainState::default();
        self.bus.dmac.complete(n);
        self.bus.mark_lines_dirty();
    }

    /// Pauses a drain on an empty ring, raising `D_STAT.MEIS` once.
    fn report_mfifo_empty(&mut self, n: usize) {
        let state = self.chain_state(n);
        if !state.mfifo_empty {
            state.mfifo_empty = true;
            self.bus.dmac.mfifo_empty();
            self.bus.mark_lines_dirty();
        }
    }
}
