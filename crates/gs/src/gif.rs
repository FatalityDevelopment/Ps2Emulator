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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Format {
    Packed,
    Reglist,
    Image,
}

#[derive(Debug, Clone, Copy)]
struct Tag {
    loops: u32,
    format: Format,
    registers: u64,
    count: u32,
}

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

/// Parser state carried across quadwords.
#[derive(Debug, Clone, Default)]
pub(crate) struct Gif {
    tag: Option<Tag>,
    /// Register index within the current loop.
    index: u32,
    /// `Q` from the last PACKED ST, folded into RGBAQ.
    q: u32,
    /// The current (or last) tag had `EOP` set.
    eop: bool,
}

impl Gif {
    /// Feeds one quadword, appending the resulting writes to `out`.
    pub(crate) fn write(&mut self, qword: u128, out: &mut Vec<GifOutput>) {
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
                        out.push(GifOutput::Register(register, half));
                    }
                    self.advance(&mut tag, 1);
                }
            }
            Format::Image => {
                out.push(GifOutput::Image(qword));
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

    fn start(&mut self, qword: u128, out: &mut Vec<GifOutput>) {
        let low = qword as u64;
        self.eop = (low >> 15) & 1 != 0;
        let loops = (low & 0x7fff) as u32;
        if (low >> 46) & 1 != 0 {
            out.push(GifOutput::Register(reg::PRIM, (low >> 47) & 0x7ff));
        }
        let format = match (low >> 58) & 3 {
            0 => Format::Packed,
            1 => Format::Reglist,
            _ => Format::Image,
        };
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
    fn packed(&mut self, descriptor: u8, qword: u128, out: &mut Vec<GifOutput>) {
        let word = |n: u32| (qword >> (32 * n)) as u32;
        let bits = |value: u32, shift: u32, mask: u32| u64::from((value >> shift) & mask);
        match descriptor {
            packed::PRIM => out.push(GifOutput::Register(reg::PRIM, qword as u64 & 0x7ff)),
            packed::RGBAQ => {
                let rgba = (0..4).fold(0u64, |acc, n| acc | (bits(word(n), 0, 0xff) << (8 * n)));
                out.push(GifOutput::Register(reg::RGBAQ, rgba | (u64::from(self.q) << 32)));
            }
            packed::ST => {
                self.q = word(2);
                out.push(GifOutput::Register(reg::ST, qword as u64));
            }
            packed::UV => {
                let uv = bits(word(0), 0, 0x3fff) | (bits(word(1), 0, 0x3fff) << 16);
                out.push(GifOutput::Register(reg::UV, uv));
            }
            packed::XYZF2 => {
                let value = bits(word(0), 0, 0xffff)
                    | (bits(word(1), 0, 0xffff) << 16)
                    | (bits(word(2), 4, 0xff_ffff) << 32)
                    | (bits(word(3), 4, 0xff) << 56);
                let register = if word(3) & (1 << 15) != 0 { reg::XYZF3 } else { reg::XYZF2 };
                out.push(GifOutput::Register(register, value));
            }
            packed::XYZ2 => {
                let value = bits(word(0), 0, 0xffff)
                    | (bits(word(1), 0, 0xffff) << 16)
                    | (u64::from(word(2)) << 32);
                let register = if word(3) & (1 << 15) != 0 { reg::XYZ3 } else { reg::XYZ2 };
                out.push(GifOutput::Register(register, value));
            }
            packed::FOG => out.push(GifOutput::Register(reg::FOG, bits(word(3), 4, 0xff) << 56)),
            packed::AD => {
                let register = (qword >> 64) as u8;
                out.push(GifOutput::Register(register, qword as u64));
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
                out.push(GifOutput::Register(register, qword as u64));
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
            gif.write(qword, &mut out);
        }
        out
    }

    #[test]
    fn packed_rgbaq_and_xyz2_with_pre() {
        let rgba = 0x10u128 | (0x20 << 32) | (0x30 << 64) | (0x80 << 96);
        let xyz = 0x100u128 | (0x200 << 32) | (0x1234 << 64);
        let out = run(&[tag(1, true, Some(6), 0, &[packed::RGBAQ, packed::XYZ2]), rgba, xyz]);
        assert_eq!(out[0], GifOutput::Register(reg::PRIM, 6));
        assert_eq!(out[1], GifOutput::Register(reg::RGBAQ, 0x8030_2010));
        assert_eq!(out[2], GifOutput::Register(reg::XYZ2, 0x1234_0200_0100));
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
