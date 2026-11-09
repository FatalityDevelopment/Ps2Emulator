//! GIF: the GS interface, which unpacks GIF packets into GS register
//! writes.
//!
//! A packet is a 128-bit GIFtag followed by `NLOOP` loops of data in one of
//! three formats:
//!
//! - **PACKED**: one quadword per register descriptor (`NREG` per loop),
//!   converted to the register's layout (`RGBAQ` from 8-bit fields, `ST`
//!   also setting the internal Q, `XYZ*` with the ADC "no kick" bit, `A+D`
//!   carrying an explicit address, ...).
//! - **REGLIST**: two raw 64-bit register values per quadword; an odd total
//!   leaves the last quadword's upper half unused.
//! - **IMAGE**: raw quadwords for a host → local transfer (`HWREG`).
//!
//! With `PRE` set (PACKED only), the tag's `PRIM` field is written to
//! `PRIM` first. Follows the GS User's Manual and PCSX2.

use crate::{Gs, gp};

/// Data format of a GIF packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GifFormat {
    /// One quadword per register descriptor.
    Packed,
    /// Two 64-bit register values per quadword.
    Reglist,
    /// Raw image data.
    Image,
}

/// A decoded GIFtag.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GifTag {
    /// Loops of data that follow.
    pub nloop: u32,
    /// End of packet.
    pub eop: bool,
    /// Write `prim` to `PRIM` before the data (PACKED only).
    pub pre: bool,
    /// Value for `PRIM`.
    pub prim: u64,
    /// Data format.
    pub format: GifFormat,
    /// Register descriptors per loop (1–16).
    pub nreg: u32,
    /// Register descriptors, 4 bits each, first in the low bits.
    pub regs: u64,
}

impl GifTag {
    /// Decodes a tag quadword.
    pub fn decode(qword: u128) -> Self {
        let low = qword as u64;
        let format = match (low >> 58) & 3 {
            0 => GifFormat::Packed,
            1 => GifFormat::Reglist,
            // 3 is documented as "disabled" and behaves as IMAGE.
            _ => GifFormat::Image,
        };
        let nreg = ((low >> 60) & 0xf) as u32;
        Self {
            nloop: (low & 0x7fff) as u32,
            eop: low & (1 << 15) != 0,
            pre: low & (1 << 46) != 0,
            prim: (low >> 47) & 0x7ff,
            format,
            nreg: if nreg == 0 { 16 } else { nreg },
            regs: (qword >> 64) as u64,
        }
    }

    /// Register descriptor `n` of a loop.
    fn descriptor(&self, n: u32) -> u8 {
        ((self.regs >> (4 * n)) & 0xf) as u8
    }
}

/// PACKED register descriptors that need conversion.
mod desc {
    pub(super) const PRIM: u8 = 0x0;
    pub(super) const RGBAQ: u8 = 0x1;
    pub(super) const ST: u8 = 0x2;
    pub(super) const UV: u8 = 0x3;
    pub(super) const XYZF2: u8 = 0x4;
    pub(super) const XYZ2: u8 = 0x5;
    pub(super) const FOG: u8 = 0xa;
    pub(super) const RESERVED: u8 = 0xb;
    pub(super) const A_D: u8 = 0xe;
    pub(super) const NOP: u8 = 0xf;
}

/// `FOG` register address.
const FOG: u8 = 0x0a;
/// Q is reset to 1.0 at each tag.
const ONE: u32 = 0x3f80_0000;

/// The packet currently being unpacked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Packet {
    tag: GifTag,
    /// Loops still to process.
    loops: u32,
    /// Next register descriptor in the current loop.
    reg: u32,
}

/// GIF unpacking state.
#[derive(Debug, Clone)]
pub struct Gif {
    packet: Option<Packet>,
    /// Last tag read (`GIF_TAG0..3`).
    last_tag: u128,
    /// Internal Q, set by PACKED `ST` and used by PACKED `RGBAQ`.
    q: u32,
}

impl Default for Gif {
    fn default() -> Self {
        Self { packet: None, last_tag: 0, q: ONE }
    }
}

impl Gif {
    /// Whether the GIF waits for a tag (no packet in progress).
    pub fn idle(&self) -> bool {
        self.packet.is_none()
    }

    /// The last GIFtag read.
    pub fn last_tag(&self) -> u128 {
        self.last_tag
    }

    /// Loops left in the current packet (`GIF_CNT.LOOPCNT`).
    pub fn loops_left(&self) -> u32 {
        self.packet.map_or(0, |p| p.loops)
    }

    /// Processes one quadword of a GIF packet stream into `gs`. Returns
    /// whether a GS interrupt fired.
    pub fn write(&mut self, gs: &mut Gs, qword: u128) -> bool {
        let Some(mut packet) = self.packet else {
            self.start(gs, qword);
            return false;
        };
        let mut interrupt = false;
        match packet.tag.format {
            GifFormat::Packed => {
                let descriptor = packet.tag.descriptor(packet.reg);
                interrupt = self.write_packed(gs, descriptor, qword);
                packet.advance(1);
            }
            GifFormat::Reglist => {
                for half in [qword as u64, (qword >> 64) as u64] {
                    if packet.loops == 0 {
                        break; // odd count: the upper half is padding
                    }
                    let descriptor = packet.tag.descriptor(packet.reg);
                    if descriptor < desc::A_D {
                        interrupt |= gs.write_register(descriptor, half);
                    }
                    packet.advance(1);
                }
            }
            GifFormat::Image => {
                gs.write_image(qword);
                packet.loops -= 1;
            }
        }
        self.packet = (packet.loops > 0).then_some(packet);
        interrupt
    }

    /// Reads a tag; an empty one (`NLOOP` 0) completes at once.
    fn start(&mut self, gs: &mut Gs, qword: u128) {
        let tag = GifTag::decode(qword);
        self.last_tag = qword;
        self.q = ONE;
        if tag.pre && tag.format == GifFormat::Packed {
            gs.write_register(gp::PRIM, tag.prim);
        }
        if tag.nloop > 0 {
            self.packet = Some(Packet { tag, loops: tag.nloop, reg: 0 });
        }
    }

    /// Converts one PACKED quadword for `descriptor` and writes it.
    fn write_packed(&mut self, gs: &mut Gs, descriptor: u8, qword: u128) -> bool {
        let bits = |shift: u32, width: u32| ((qword >> shift) as u64) & (u64::MAX >> (64 - width));
        let no_kick = qword & (1 << 111) != 0;
        let (addr, value) = match descriptor {
            desc::PRIM => (gp::PRIM, bits(0, 11)),
            desc::RGBAQ => {
                let rgba = bits(0, 8) | bits(32, 8) << 8 | bits(64, 8) << 16 | bits(96, 8) << 24;
                (gp::RGBAQ, rgba | u64::from(self.q) << 32)
            }
            desc::ST => {
                self.q = bits(64, 32) as u32;
                (desc::ST, bits(0, 64))
            }
            desc::UV => (desc::UV, bits(0, 14) | bits(32, 14) << 16),
            desc::XYZF2 => {
                let value =
                    bits(0, 16) | bits(32, 16) << 16 | bits(68, 24) << 32 | bits(100, 8) << 56;
                (if no_kick { gp::XYZF3 } else { gp::XYZF2 }, value)
            }
            desc::XYZ2 => {
                let value = bits(0, 16) | bits(32, 16) << 16 | bits(64, 32) << 32;
                (if no_kick { gp::XYZ3 } else { gp::XYZ2 }, value)
            }
            desc::FOG => (FOG, bits(100, 8) << 56),
            desc::RESERVED | desc::NOP => return false,
            desc::A_D => (bits(64, 8) as u8, bits(0, 64)),
            // TEX0, CLAMP, XYZF3, XYZ3: the low doubleword as is.
            register => (register, bits(0, 64)),
        };
        gs.write_register(addr, value)
    }
}

impl Packet {
    /// Moves past `n` register descriptors, wrapping into the next loop.
    fn advance(&mut self, n: u32) {
        self.reg += n;
        if self.reg >= self.tag.nreg {
            self.reg = 0;
            self.loops -= 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Psm, reg};

    fn tag(nloop: u32, eop: bool, format: u64, regs: &[u8]) -> u128 {
        let nreg = regs.len() as u64 & 0xf;
        let low = u64::from(nloop) | u64::from(eop) << 15 | format << 58 | nreg << 60;
        let descriptors =
            regs.iter().enumerate().fold(0u64, |acc, (n, &r)| acc | u64::from(r) << (4 * n));
        u128::from(low) | u128::from(descriptors) << 64
    }

    fn feed(gif: &mut Gif, gs: &mut Gs, qwords: &[u128]) -> bool {
        qwords.iter().fold(false, |irq, &q| gif.write(gs, q) | irq)
    }

    #[test]
    fn decodes_tag_fields() {
        let raw = tag(3, true, 1, &[1, 2]) | (1 << 46) | (0x15 << 47);
        let decoded = GifTag::decode(raw);
        assert_eq!((decoded.nloop, decoded.eop, decoded.pre, decoded.prim), (3, true, true, 0x15));
        assert_eq!(
            (decoded.format, decoded.nreg, decoded.descriptor(1)),
            (GifFormat::Reglist, 2, 2)
        );
        assert_eq!(GifTag::decode(tag(1, false, 0, &[])).nreg, 16, "NREG 0 means 16");
    }

    #[test]
    fn packed_converts_registers_and_kicks() {
        let (mut gif, mut gs) = (Gif::default(), Gs::default());
        let header = tag(2, true, 0, &[desc::ST, desc::RGBAQ, desc::XYZ2]) | (1 << 46) | (6 << 47);
        let st = 0x4000_0000u128 << 64 | 0x2222_2222u128 << 32 | 0x1111_1111;
        let rgbaq = 0x80u128 << 96 | 0x40u128 << 64 | 0x20u128 << 32 | 0x10;
        let xyz = 0x1234u128 << 64 | 0x0200u128 << 32 | 0x0100;
        feed(&mut gif, &mut gs, &[header, st, rgbaq, xyz, st, rgbaq, xyz | 1 << 111]);
        assert!(gif.idle());
        assert_eq!(gs.register(gp::PRIM), 6, "PRE");
        assert_eq!(gs.register(desc::ST), 0x2222_2222_1111_1111);
        assert_eq!(gs.register(gp::RGBAQ), 0x4000_0000_8040_2010, "Q from ST");
        assert_eq!(gs.register(gp::XYZ2), 0x1234_0200_0100);
        assert_eq!(gs.register(gp::XYZ3), 0x1234_0200_0100, "ADC: no kick");
        assert_eq!(gs.kicks, 1);
    }

    #[test]
    fn packed_a_plus_d_reaches_any_register_and_signals() {
        let (mut gif, mut gs) = (Gif::default(), Gs::default());
        gs.write64(reg::IMR, 0);
        let finish = u128::from(gp::FINISH) << 64;
        assert!(feed(&mut gif, &mut gs, &[tag(1, true, 0, &[desc::A_D]), finish]));
    }

    #[test]
    fn reglist_packs_two_values_and_drops_odd_padding() {
        let (mut gif, mut gs) = (Gif::default(), Gs::default());
        // 3 loops × 1 register = 3 values in 2 quadwords.
        let header = tag(3, true, 1, &[gp::RGBAQ]);
        feed(&mut gif, &mut gs, &[header, 0x2222u128 << 64 | 0x1111, 0xdead_u128 << 64 | 0x3333]);
        assert_eq!(gs.register(gp::RGBAQ), 0x3333);
        assert!(gif.idle(), "padding consumed with the last quadword");
    }

    #[test]
    fn image_feeds_the_active_upload() {
        let (mut gif, mut gs) = (Gif::default(), Gs::default());
        let setup = [
            tag(4, false, 0, &[desc::A_D]),
            u128::from(gp::BITBLTBUF) << 64 | 1 << 48,
            u128::from(gp::TRXPOS) << 64,
            u128::from(gp::TRXREG) << 64 | 1 << 32 | 4,
            u128::from(gp::TRXDIR) << 64,
        ];
        feed(&mut gif, &mut gs, &setup);
        feed(
            &mut gif,
            &mut gs,
            &[tag(1, true, 2, &[]), 0x4444_3333_2222_1111u128 << 64 | 0xbbbb_aaaa_9999_8888],
        );
        assert_eq!(gs.vram().read_pixel(Psm::Ct32, 0, 1, 0, 0), 0x9999_8888);
        assert_eq!(gs.vram().read_pixel(Psm::Ct32, 0, 1, 3, 0), 0x4444_3333);
        assert!(gif.idle());
    }

    #[test]
    fn empty_tags_complete_immediately() {
        let (mut gif, mut gs) = (Gif::default(), Gs::default());
        gif.write(&mut gs, tag(0, true, 0, &[desc::PRIM]));
        assert!(gif.idle());
        assert_eq!(gif.last_tag() as u64 & (1 << 15), 1 << 15);
    }
}
