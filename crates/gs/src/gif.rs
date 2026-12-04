//! GIF packet parser: turns 128-bit GIF data into GS register writes.
//!
//! A packet starts with a GIFtag (`NLOOP`, `EOP`, `PRE`/`PRIM`, `FLG`,
//! `NREG`, `REGS`), followed by data in one of three formats:
//! - PACKED: one quadword per register descriptor, unpacked as in the GS
//!   manual (A+D carries an explicit register address);
//! - REGLIST: two 64-bit register values per quadword;
//! - IMAGE: raw quadwords for the active host→local transfer.

use crate::draw::reg;

/// Register writes and image data produced by the parser.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GifOutput {
    /// Write `value` to GS register `register`.
    Register(u8, u64),
    /// 16 bytes of host→local image data.
    Image(u128),
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum Format {
    #[default]
    Packed,
    Reglist,
    Image,
}

#[derive(Debug, Clone, Copy, Default)]
struct Tag {
    loops: u32,
    format: Format,
    registers: u64,
    count: u32,
}

ps2_state::unit_enum!(Format { Format::Packed, Format::Reglist, Format::Image });
ps2_state::fields!(Tag { loops, format, registers, count });

/// PACKED register descriptors.
mod packed {
    pub(super) const PRIM: u8 = 0x0;
    pub(super) const RGBAQ: u8 = 0x1;
    pub(super) const ST: u8 = 0x2;
    pub(super) const UV: u8 = 0x3;
    pub(super) const XYZF2: u8 = 0x4;
    pub(super) const XYZ2: u8 = 0x5;
    pub(super) const FOG: u8 = 0xa;
    pub(super) const AD: u8 = 0xe;
    pub(super) const NOP: u8 = 0xf;
}

/// 1.0 as `f32` bits: `Q` at the start of a tag.
const ONE: u32 = 0x3f80_0000;

/// Parser state carried across quadwords.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Gif {
    tag: Option<Tag>,
    /// Register index within the current loop.
    index: u32,
    /// `Q` from the last PACKED ST, folded into RGBAQ; 1.0 from the start
    /// of each tag until then.
    q: u32,
    /// The current (or last) tag had `EOP` set.
    eop: bool,
}

ps2_state::fields!(Gif { tag, index, q, eop });

impl Gif {
    /// Feeds one quadword, handing the resulting writes to `out` in order.
    #[inline]
    pub(crate) fn write(&mut self, qword: u128, out: &mut impl FnMut(GifOutput)) {
        let Some(mut tag) = self.tag else {
            self.start(qword, out);
            return;
        };
        match tag.format {
            Format::Packed => {
                self.packed(register_at(tag.registers, self.index), qword, out);
                self.advance(&mut tag, 1);
            }
            Format::Reglist => {
                for half in [qword as u64, (qword >> 64) as u64] {
                    if tag.loops == 0 {
                        break;
                    }
                    let register = register_at(tag.registers, self.index);
                    if register != packed::NOP {
                        out(GifOutput::Register(register, half));
                    }
                    self.advance(&mut tag, 1);
                }
            }
            Format::Image => {
                out(GifOutput::Image(qword));
                tag.loops -= 1;
            }
        }
        self.tag = (tag.loops > 0).then_some(tag);
    }

    /// Whether the parser sits at the end of a packet: the last tag had
    /// `EOP` and all its data has arrived (PATH1 `XGKICK` stops here).
    pub(crate) fn end_of_packet(&self) -> bool {
        self.tag.is_none() && self.eop
    }

    /// Between packets: no tag being worked through.
    pub(crate) fn idle(&self) -> bool {
        self.tag.is_none()
    }

    /// Whether the last tag had `EOP` set (all that is left of an idle
    /// parser's state: the rest is reset by the next tag).
    pub(crate) fn eop(&self) -> bool {
        self.eop
    }

    pub(crate) fn set_eop(&mut self, eop: bool) {
        self.eop = eop;
    }

    fn start(&mut self, qword: u128, out: &mut impl FnMut(GifOutput)) {
        let low = qword as u64;
        self.eop = (low >> 15) & 1 != 0;
        let loops = (low & 0x7fff) as u32;
        let format = match (low >> 58) & 3 {
            0 => Format::Packed,
            1 => Format::Reglist,
            _ => Format::Image,
        };
        // A tag without data outputs nothing, and only PACKED tags carry
        // a PRIM value (PCSX2 `GSState::Transfer`; the GS manual says the
        // same of NLOOP = 0).
        if loops > 0 {
            self.q = ONE;
            if (low >> 46) & 1 != 0 && format == Format::Packed {
                out(GifOutput::Register(reg::PRIM, (low >> 47) & 0x7ff));
            }
        }
        let count = match ((low >> 60) & 0xf) as u32 {
            0 => 16,
            n => n,
        };
        self.index = 0;
        let tag = Tag { loops, format, registers: (qword >> 64) as u64, count };
        self.tag = (loops > 0).then_some(tag);
    }

    fn advance(&mut self, tag: &mut Tag, by: u32) {
        self.index += by;
        if self.index >= tag.count {
            self.index = 0;
            tag.loops -= 1;
        }
    }

    /// Unpacks one PACKED quadword for `descriptor`.
    fn packed(&mut self, descriptor: u8, qword: u128, out: &mut impl FnMut(GifOutput)) {
        let word = |n: u32| (qword >> (32 * n)) as u32;
        let bits = |value: u32, shift: u32, mask: u32| u64::from((value >> shift) & mask);
        match descriptor {
            packed::PRIM => out(GifOutput::Register(reg::PRIM, qword as u64 & 0x7ff)),
            packed::RGBAQ => {
                let rgba = (0..4).fold(0u64, |acc, n| acc | (bits(word(n), 0, 0xff) << (8 * n)));
                out(GifOutput::Register(reg::RGBAQ, rgba | (u64::from(self.q) << 32)));
            }
            packed::ST => {
                self.q = word(2);
                out(GifOutput::Register(reg::ST, qword as u64));
            }
            packed::UV => {
                let uv = bits(word(0), 0, 0x3fff) | (bits(word(1), 0, 0x3fff) << 16);
                out(GifOutput::Register(reg::UV, uv));
            }
            packed::XYZF2 => {
                let value = bits(word(0), 0, 0xffff)
                    | (bits(word(1), 0, 0xffff) << 16)
                    | (bits(word(2), 4, 0xff_ffff) << 32)
                    | (bits(word(3), 4, 0xff) << 56);
                let register = if word(3) & (1 << 15) != 0 { reg::XYZF3 } else { reg::XYZF2 };
                out(GifOutput::Register(register, value));
            }
            packed::XYZ2 => {
                let value = bits(word(0), 0, 0xffff)
                    | (bits(word(1), 0, 0xffff) << 16)
                    | (u64::from(word(2)) << 32);
                let register = if word(3) & (1 << 15) != 0 { reg::XYZ3 } else { reg::XYZ2 };
                out(GifOutput::Register(register, value));
            }
            packed::FOG => out(GifOutput::Register(reg::FOG, bits(word(3), 4, 0xff) << 56)),
            packed::AD => {
                // The GS decodes seven address bits (PCSX2 masks A+D
                // addresses with 0x7f).
                let register = (qword >> 64) as u8 & 0x7f;
                out(GifOutput::Register(register, qword as u64));
            }
            packed::NOP => {}
            // 0x6..=0x9, 0xc, 0xd: TEX0/CLAMP/XYZF3/XYZ3 take the low 64 bits.
            other => {
                let register = match other {
                    0x6..=0x9 => other,
                    0xc => reg::XYZF3,
                    0xd => reg::XYZ3,
                    _ => return,
                };
                out(GifOutput::Register(register, qword as u64));
            }
        }
    }
}

fn register_at(registers: u64, index: u32) -> u8 {
    ((registers >> (4 * index)) & 0xf) as u8
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Builds a GIFtag.
    pub(crate) fn tag(loops: u32, eop: bool, prim: Option<u64>, format: u64, regs: &[u8]) -> u128 {
        let mut low = u64::from(loops) | (u64::from(eop) << 15);
        if let Some(prim) = prim {
            low |= (1 << 46) | (prim << 47);
        }
        low |= (format << 58) | ((regs.len() as u64 & 0xf) << 60);
        let high =
            regs.iter().enumerate().fold(0u64, |acc, (n, &r)| acc | (u64::from(r) << (4 * n)));
        u128::from(low) | (u128::from(high) << 64)
    }

    fn run(qwords: &[u128]) -> Vec<GifOutput> {
        let mut gif = Gif::default();
        let mut out = Vec::new();
        for &qword in qwords {
            gif.write(qword, &mut |item| out.push(item));
        }
        out
    }

    #[test]
    fn packed_rgbaq_and_xyz2_with_pre() {
        let rgba = 0x10u128 | (0x20 << 32) | (0x30 << 64) | (0x80 << 96);
        let xyz = 0x100u128 | (0x200 << 32) | (0x1234 << 64);
        let out = run(&[tag(1, true, Some(6), 0, &[packed::RGBAQ, packed::XYZ2]), rgba, xyz]);
        assert_eq!(out[0], GifOutput::Register(reg::PRIM, 6));
        assert_eq!(out[1], GifOutput::Register(reg::RGBAQ, 0x3f80_0000_8030_2010), "Q = 1.0");
        assert_eq!(out[2], GifOutput::Register(reg::XYZ2, 0x1234_0200_0100));
    }

    #[test]
    fn ad_addresses_keep_seven_bits() {
        // TEST and XYOFFSET_1 written as 0xc7 and 0x98.
        let ad = |address: u128, value: u128| value | (address << 64);
        let out =
            run(&[tag(2, true, None, 0, &[packed::AD]), ad(0xc7, 0x3_0000), ad(0x98, 0x6c00)]);
        assert_eq!(
            out,
            [
                GifOutput::Register(reg::TEST_1, 0x3_0000),
                GifOutput::Register(reg::XYOFFSET_1, 0x6c00)
            ]
        );
    }

    #[test]
    fn packed_xyz2_adc_bit_selects_xyz3_and_ad_names_the_register() {
        let xyz_no_kick = 1u128 << 111;
        let ad = 0xabcdu128 | (u128::from(reg::FRAME_1) << 64);
        let out = run(&[tag(1, true, None, 0, &[packed::XYZ2, packed::AD]), xyz_no_kick, ad]);
        assert_eq!(
            out,
            [GifOutput::Register(reg::XYZ3, 0), GifOutput::Register(reg::FRAME_1, 0xabcd)]
        );
    }

    #[test]
    fn q_restarts_at_one_and_prim_needs_a_packed_tag_with_data() {
        let st = 0x1111u128 | (u128::from(2.0f32.to_bits()) << 64);
        let out = run(&[
            tag(1, false, None, 0, &[packed::ST, packed::RGBAQ]),
            st,
            0,
            // Q from the tag above does not carry over.
            tag(1, false, None, 0, &[packed::RGBAQ]),
            0,
            // PRE is ignored without data and in REGLIST tags.
            tag(0, false, Some(3), 0, &[packed::RGBAQ]),
            tag(1, true, Some(4), 1, &[reg::RGBAQ]),
            7,
        ]);
        assert_eq!(
            out,
            [
                GifOutput::Register(reg::ST, 0x1111),
                GifOutput::Register(reg::RGBAQ, u64::from(2.0f32.to_bits()) << 32),
                GifOutput::Register(reg::RGBAQ, u64::from(ONE) << 32),
                GifOutput::Register(reg::RGBAQ, 7),
            ]
        );
    }

    #[test]
    fn reglist_packs_two_registers_per_quadword() {
        let data = 0x11u128 | (0x22u128 << 64);
        let out = run(&[tag(1, true, None, 1, &[reg::RGBAQ, reg::XYZ2]), data]);
        assert_eq!(
            out,
            [GifOutput::Register(reg::RGBAQ, 0x11), GifOutput::Register(reg::XYZ2, 0x22)]
        );
    }

    #[test]
    fn image_data_and_tag_sequencing() {
        let out =
            run(&[tag(2, false, None, 2, &[]), 7, 8, tag(1, true, None, 1, &[reg::RGBAQ]), 9]);
        assert_eq!(
            out,
            [GifOutput::Image(7), GifOutput::Image(8), GifOutput::Register(reg::RGBAQ, 9)]
        );
    }
}
