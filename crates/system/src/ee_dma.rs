//! EE DMA helpers shared by the channel implementations: DMA tags, the
//! source-chain walk and physical/scratchpad addressing.

use crate::{dmac::Channel, ram::Ram};

/// EE `CHCR` fields.
pub(crate) mod chcr {
    pub(crate) const MODE_SHIFT: u32 = 2;
    pub(crate) const ASP_SHIFT: u32 = 4;
    pub(crate) const TTE: u32 = 1 << 6;
    pub(crate) const TIE: u32 = 1 << 7;
    pub(crate) const STR: u32 = 1 << 8;
    pub(crate) const MODE_CHAIN: u32 = 1;
}

/// EE DMA tag IDs.
pub(crate) mod tag {
    pub(crate) const REFE: u32 = 0;
    pub(crate) const CNT: u32 = 1;
    pub(crate) const NEXT: u32 = 2;
    pub(crate) const REF: u32 = 3;
    pub(crate) const REFS: u32 = 4;
    pub(crate) const CALL: u32 = 5;
    pub(crate) const RET: u32 = 6;
    pub(crate) const END: u32 = 7;
}

/// A decoded EE DMA tag (the low 64 bits of a tag quadword).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct EeTag {
    pub(crate) qwc: u32,
    pub(crate) id: u32,
    pub(crate) irq: bool,
    pub(crate) addr: u32,
    /// Upper 16 bits of the tag's first word, mirrored into `CHCR.TAG`.
    chcr_tag: u32,
}

impl EeTag {
    pub(crate) fn decode(low: u64) -> Self {
        let word = low as u32;
        Self {
            qwc: word & 0xffff,
            id: (word >> 28) & 7,
            irq: word & (1 << 31) != 0,
            addr: (low >> 32) as u32 & !0xf,
            chcr_tag: word & 0xffff_0000,
        }
    }
}

/// Whether the EE channel runs in chain mode (otherwise normal mode: one
/// block of `QWC` quadwords, then done).
pub(crate) fn is_chain(channel: &Channel) -> bool {
    (channel.chcr >> chcr::MODE_SHIFT) & 3 == chcr::MODE_CHAIN
}

/// Whether a chain-mode start with a count already in `QWC` sends only
/// that block: the tag `CHCR.TAG` holds (written with `CHCR`, or left by
/// the last transfer) ends the chain (`REFE`, `END`, or its `IRQ` bit with
/// `TIE`), as PCSX2 decides for every channel (`dmaGIF`, `dmaVIF1`...).
/// SOCOM II's network setup utility starts GIF chains this way with a zero
/// tag; following `TADR` instead sent the GIF whatever low memory held.
pub(crate) fn chain_ends_after_block(channel: &Channel) -> bool {
    let id = (channel.chcr >> 28) & 7;
    let irq = channel.chcr & (1 << 31) != 0;
    is_chain(channel)
        && channel.qwc > 0
        && (id == tag::REFE || id == tag::END || (irq && channel.chcr & chcr::TIE != 0))
}

/// Mirrors a tag into `CHCR.TAG` and loads its quadword count.
pub(crate) fn set_tag(channel: &mut Channel, tag: EeTag) {
    channel.chcr = (channel.chcr & 0xffff) | tag.chcr_tag;
    channel.qwc = tag.qwc;
}

/// Applies source-chain tag semantics to `MADR`/`TADR`/`ASR`. Returns
/// whether the chain ends after this tag's data.
pub(crate) fn follow_source_tag(channel: &mut Channel, tag: EeTag) -> bool {
    let after_tag = channel.tadr.wrapping_add(16);
    match tag.id {
        tag::REFE => {
            channel.madr = tag.addr;
            channel.tadr = after_tag;
            true
        }
        tag::CNT => {
            channel.madr = after_tag;
            channel.tadr = after_tag.wrapping_add(tag.qwc * 16);
            false
        }
        tag::NEXT => {
            channel.madr = after_tag;
            channel.tadr = tag.addr;
            false
        }
        tag::REF | tag::REFS => {
            channel.madr = tag.addr;
            channel.tadr = after_tag;
            false
        }
        tag::CALL => {
            channel.madr = after_tag;
            let depth = ((channel.chcr >> chcr::ASP_SHIFT) & 3) as usize;
            if depth < 2 {
                channel.asr[depth] = after_tag.wrapping_add(tag.qwc * 16);
                set_asp(channel, depth + 1);
            }
            channel.tadr = tag.addr;
            false
        }
        tag::RET => {
            channel.madr = after_tag;
            let depth = ((channel.chcr >> chcr::ASP_SHIFT) & 3) as usize;
            if depth == 0 {
                return true;
            }
            set_asp(channel, depth - 1);
            channel.tadr = channel.asr[depth - 1];
            false
        }
        _ => {
            channel.madr = after_tag;
            true
        }
    }
}

fn set_asp(channel: &mut Channel, depth: usize) {
    let mask = 3 << chcr::ASP_SHIFT;
    channel.chcr = (channel.chcr & !mask) | ((depth as u32) << chcr::ASP_SHIFT);
}

/// EE DMA addresses are physical; bit 31 selects the scratchpad.
pub(crate) fn ee_read(ram: &Ram, scratchpad: &[u8; ps2_ee::SCRATCHPAD_SIZE], addr: u32) -> u128 {
    if addr & (1 << 31) != 0 {
        let offset = (addr as usize) & (ps2_ee::SCRATCHPAD_SIZE - 16);
        u128::from_le_bytes(scratchpad[offset..offset + 16].try_into().expect("16 bytes"))
    } else {
        u128::from_le_bytes(ram.read(addr))
    }
}

pub(crate) fn ee_write(
    ram: &mut Ram,
    scratchpad: &mut [u8; ps2_ee::SCRATCHPAD_SIZE],
    addr: u32,
    value: u128,
) {
    if addr & (1 << 31) != 0 {
        let offset = (addr as usize) & (ps2_ee::SCRATCHPAD_SIZE - 16);
        scratchpad[offset..offset + 16].copy_from_slice(&value.to_le_bytes());
    } else {
        ram.write(addr, value.to_le_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tag(qwc: u32, id: u32, addr: u32) -> u64 {
        (u64::from(addr) << 32) | u64::from((id << 28) | qwc)
    }

    #[test]
    fn decodes_ee_tags() {
        let decoded = EeTag::decode(tag(3, tag::REF, 0x1230) | (1 << 31));
        assert_eq!(
            (decoded.qwc, decoded.id, decoded.irq, decoded.addr),
            (3, tag::REF, true, 0x1230)
        );
    }

    #[test]
    fn source_chain_call_and_ret_use_the_address_stack() {
        let mut channel = Channel { tadr: 0x100, ..Channel::default() };
        let call = EeTag::decode(tag(2, tag::CALL, 0x800));
        assert!(!follow_source_tag(&mut channel, call));
        assert_eq!((channel.madr, channel.tadr, channel.asr[0]), (0x110, 0x800, 0x130));
        let ret = EeTag::decode(tag(0, tag::RET, 0));
        assert!(!follow_source_tag(&mut channel, ret));
        assert_eq!(channel.tadr, 0x130);
        assert!(follow_source_tag(&mut channel, ret), "RET with an empty stack ends");
    }

    #[test]
    fn cnt_and_next_advance_tadr() {
        let mut channel = Channel { tadr: 0x100, ..Channel::default() };
        follow_source_tag(&mut channel, EeTag::decode(tag(2, tag::CNT, 0)));
        assert_eq!((channel.madr, channel.tadr), (0x110, 0x130));
        follow_source_tag(&mut channel, EeTag::decode(tag(1, tag::NEXT, 0x400)));
        assert_eq!((channel.madr, channel.tadr), (0x140, 0x400));
    }
}
