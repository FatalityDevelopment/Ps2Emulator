//! Texture state and sampling: `TEX0`/`TEX2`, `CLAMP`, `TEXA`, `TEXCLUT`
//! and the CLUT buffer.
//!
//! Textures are sampled nearest-neighbour (`TEX1` filtering and mipmaps
//! are not implemented). Indexed textures (T8/T4 and the high-bit modes)
//! look colours up in the GS's internal CLUT buffer, which `TEX0`/`TEX2`
//! writes load from local memory according to `CLD`, in CSM1 (swizzled
//! 16×16 or 8×2 block) or CSM2 (`TEXCLUT` row) layout. 24- and 16-bit
//! colours get alpha from `TEXA`. Behaviour follows the GS User's Manual
//! and PCSX2.

use crate::memory::{Buffer, LocalMemory, psm};

/// Texture register addresses.
pub(crate) mod reg {
    pub(crate) const TEX0_1: u8 = 0x06;
    pub(crate) const TEX0_2: u8 = 0x07;
    pub(crate) const CLAMP_1: u8 = 0x08;
    pub(crate) const CLAMP_2: u8 = 0x09;
    pub(crate) const TEX2_1: u8 = 0x16;
    pub(crate) const TEX2_2: u8 = 0x17;
    pub(crate) const TEXCLUT: u8 = 0x1c;
    pub(crate) const TEXA: u8 = 0x3b;
}

/// `TEX2` only writes the format and CLUT fields of `TEX0` (bits 20–25
/// and 37–63).
const TEX2_FIELDS: u64 = (0x3f << 20) | (!0 << 37);

/// Texture function (`TEX0.TFX`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Function {
    Modulate,
    Decal,
    Highlight,
    Highlight2,
}

/// Decoded `TEX0` of one context.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Tex0 {
    buffer: Buffer,
    /// log2 of the texture size.
    tw: u32,
    th: u32,
    /// Texel alpha is used (`TCC`).
    pub(crate) alpha: bool,
    pub(crate) function: Function,
    cbp: u32,
    cpsm: u8,
    csm2: bool,
    csa: u32,
    cld: u32,
}

impl Tex0 {
    fn decode(value: u64) -> Self {
        let field = |shift: u32, bits: u32| ((value >> shift) & ((1 << bits) - 1)) as u32;
        Self {
            buffer: Buffer { base: field(0, 14), width: field(14, 6), psm: field(20, 6) as u8 },
            tw: field(26, 4).min(10),
            th: field(30, 4).min(10),
            alpha: field(34, 1) != 0,
            function: match field(35, 2) {
                0 => Function::Modulate,
                1 => Function::Decal,
                2 => Function::Highlight,
                _ => Function::Highlight2,
            },
            cbp: field(37, 14),
            cpsm: field(51, 4) as u8,
            csm2: field(55, 1) != 0,
            csa: field(56, 5),
            cld: field(61, 3),
        }
    }

    /// Texture size in texels.
    pub(crate) fn size(&self) -> (u32, u32) {
        (1 << self.tw, 1 << self.th)
    }
}

/// Texture registers and the CLUT buffer.
#[derive(Debug, Clone)]
pub(crate) struct TextureState {
    tex0: [u64; 2],
    clamp: [u64; 2],
    texa: u64,
    texclut: u64,
    /// CLUT entries as loaded (raw 32- or 16-bit colours).
    clut: Box<[u32; 256]>,
    /// CLUT base pointers remembered by `CLD` 2–5.
    cbp0: u32,
    cbp1: u32,
}

impl Default for TextureState {
    fn default() -> Self {
        Self {
            tex0: [0; 2],
            clamp: [0; 2],
            texa: 0,
            texclut: 0,
            clut: Box::new([0; 256]),
            cbp0: u32::MAX,
            cbp1: u32::MAX,
        }
    }
}

impl TextureState {
    /// Handles a texture register write; `false` for other registers.
    pub(crate) fn write(&mut self, register: u8, value: u64, memory: &LocalMemory) -> bool {
        match register {
            reg::TEX0_1 | reg::TEX0_2 => {
                let context = usize::from(register & 1 != 0);
                self.tex0[context] = value;
                self.load_clut(Tex0::decode(value), memory);
            }
            reg::TEX2_1 | reg::TEX2_2 => {
                let context = usize::from(register & 1 != 0);
                let merged = (self.tex0[context] & !TEX2_FIELDS) | (value & TEX2_FIELDS);
                self.tex0[context] = merged;
                self.load_clut(Tex0::decode(merged), memory);
            }
            reg::CLAMP_1 | reg::CLAMP_2 => self.clamp[usize::from(register & 1 != 0)] = value,
            reg::TEXA => self.texa = value,
            reg::TEXCLUT => self.texclut = value,
            _ => return false,
        }
        true
    }

    /// `TEX0` of `context`.
    pub(crate) fn tex0(&self, context: usize) -> Tex0 {
        Tex0::decode(self.tex0[context])
    }

    /// Loads the CLUT buffer if `CLD` asks for it (2–5 also remember or
    /// compare `CBP`).
    fn load_clut(&mut self, tex0: Tex0, memory: &LocalMemory) {
        let indexed =
            matches!(tex0.buffer.psm, psm::T8 | psm::T8H | psm::T4 | psm::T4HL | psm::T4HH);
        let load = match tex0.cld {
            1 => true,
            2 => {
                self.cbp0 = tex0.cbp;
                true
            }
            3 => {
                self.cbp1 = tex0.cbp;
                true
            }
            4 => std::mem::replace(&mut self.cbp0, tex0.cbp) != tex0.cbp,
            5 => std::mem::replace(&mut self.cbp1, tex0.cbp) != tex0.cbp,
            _ => false,
        };
        if !load || !indexed {
            return;
        }
        let entries = if matches!(tex0.buffer.psm, psm::T8 | psm::T8H) { 256 } else { 16 };
        // 4-bit palettes land at CSA × 16 (16-bit CLUTs use all 32 slots,
        // folded onto this 256-entry buffer).
        let offset = if entries == 16 { (tex0.csa * 16) as usize & 0xff } else { 0 };
        for i in 0..entries {
            let (x, y, width) = if tex0.csm2 {
                let field =
                    |shift: u32, bits: u32| ((self.texclut >> shift) & ((1 << bits) - 1)) as u32;
                (field(6, 6) * 16 + i, field(12, 10), field(0, 6))
            } else if entries == 256 {
                // CSM1: entry bits 3 and 4 are swapped in a 16×16 block.
                let position = (i & !0x18) | ((i & 0x08) << 1) | ((i & 0x10) >> 1);
                (position % 16, position / 16, 1)
            } else {
                (i % 8, i / 8, 1)
            };
            let buffer = Buffer { base: tex0.cbp, width, psm: tex0.cpsm };
            self.clut[(offset + i as usize) & 0xff] = memory.read(buffer, x, y);
        }
    }

    /// Samples texel (`u`, `v`) (integer texel coordinates before
    /// wrapping) of `context`'s texture as RGBA.
    pub(crate) fn sample(&self, context: usize, u: i32, v: i32, memory: &LocalMemory) -> [u8; 4] {
        let tex0 = self.tex0(context);
        let (width, height) = tex0.size();
        let clamp = self.clamp[context];
        let field = |shift: u32| ((clamp >> shift) & 0x3ff) as i32;
        let u = wrap(u, width, (clamp & 3) as u32, field(4), field(14));
        let v = wrap(v, height, ((clamp >> 2) & 3) as u32, field(24), field(34));
        let raw = memory.read(tex0.buffer, u, v);
        match tex0.buffer.psm {
            psm::T8 | psm::T8H => self.expand(self.clut[raw as usize & 0xff], tex0.cpsm),
            psm::T4 | psm::T4HL | psm::T4HH => {
                let index = (tex0.csa as usize * 16 + raw as usize) & 0xff;
                self.expand(self.clut[index], tex0.cpsm)
            }
            format => self.expand(raw, format),
        }
    }

    /// Converts a stored colour in `format` to RGBA, taking missing alpha
    /// from `TEXA` (`AEM` makes black transparent).
    fn expand(&self, raw: u32, format: u8) -> [u8; 4] {
        let ta0 = self.texa as u8;
        let ta1 = (self.texa >> 32) as u8;
        let aem = self.texa & (1 << 15) != 0;
        match format {
            psm::CT24 | psm::Z24 => {
                let [r, g, b, _] = raw.to_le_bytes();
                let a = if aem && raw & 0xff_ffff == 0 { 0 } else { ta0 };
                [r, g, b, a]
            }
            psm::CT16 | psm::CT16S | psm::Z16 | psm::Z16S => {
                let channel = |shift: u32| (((raw >> shift) & 0x1f) << 3) as u8;
                let a = if raw & 0x8000 != 0 {
                    ta1
                } else if aem && raw & 0x7fff == 0 {
                    0
                } else {
                    ta0
                };
                [channel(0), channel(5), channel(10), a]
            }
            _ => raw.to_le_bytes(),
        }
    }
}

/// Applies a `CLAMP` wrap mode to a texel coordinate.
fn wrap(coordinate: i32, size: u32, mode: u32, min: i32, max: i32) -> u32 {
    let size = size as i32;
    let wrapped = match mode {
        // Repeat.
        0 => coordinate & (size - 1),
        // Clamp to the texture.
        1 => coordinate.clamp(0, size - 1),
        // Region clamp.
        2 => coordinate.clamp(min, max),
        // Region repeat: MINU is a mask, MAXU a fixed part.
        _ => (coordinate & min) | max,
    };
    wrapped.max(0) as u32
}

/// Combines a texel with the vertex colour per `function`; `alpha` says
/// whether the texel's alpha is used (`TCC`).
pub(crate) fn combine(function: Function, alpha: bool, texel: [u8; 4], colour: [u8; 4]) -> [u8; 4] {
    let modulate = |k: usize| ((u32::from(texel[k]) * u32::from(colour[k])) >> 7).min(255);
    let add_alpha = |value: u32| (value + u32::from(colour[3])).min(255) as u8;
    let rgb: [u8; 3] = match function {
        Function::Modulate => std::array::from_fn(|k| modulate(k) as u8),
        Function::Decal => [texel[0], texel[1], texel[2]],
        Function::Highlight | Function::Highlight2 => {
            std::array::from_fn(|k| add_alpha(modulate(k)))
        }
    };
    let a = match (function, alpha) {
        (_, false) => colour[3],
        (Function::Modulate, true) => modulate(3) as u8,
        (Function::Highlight, true) => add_alpha(u32::from(texel[3])),
        (Function::Decal | Function::Highlight2, true) => texel[3],
    };
    [rgb[0], rgb[1], rgb[2], a]
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `TEX0` for a `psm` texture at block `base`, width `tbw`, 2^tw × 2^th.
    fn tex0(base: u64, tbw: u64, format: u8, tw: u64, th: u64) -> u64 {
        base | tbw << 14 | u64::from(format) << 20 | tw << 26 | th << 30
    }

    #[test]
    fn clamp_registers_select_their_context() {
        let memory = LocalMemory::default();
        let mut state = TextureState::default();
        state.write(reg::CLAMP_1, 1, &memory);
        state.write(reg::CLAMP_2, 2, &memory);
        assert_eq!(state.clamp, [1, 2]);
    }

    #[test]
    fn wrap_modes() {
        assert_eq!(wrap(-1, 16, 0, 0, 0), 15, "repeat");
        assert_eq!(wrap(20, 16, 1, 0, 0), 15, "clamp");
        assert_eq!(wrap(2, 16, 2, 4, 9), 4, "region clamp");
        assert_eq!(wrap(13, 64, 3, 0b0111, 0b1000), 0b1101, "region repeat");
    }

    #[test]
    fn samples_ct32_with_repeat() {
        let mut memory = LocalMemory::default();
        let buffer = Buffer { base: 0x200, width: 1, psm: psm::CT32 };
        memory.write(buffer, 3, 1, 0x8011_2233);
        let mut state = TextureState::default();
        state.write(reg::TEX0_1, tex0(0x200, 1, psm::CT32, 2, 2), &memory);
        assert_eq!(state.sample(0, 3, 1, &memory), [0x33, 0x22, 0x11, 0x80]);
        assert_eq!(state.sample(0, 7, 5, &memory), [0x33, 0x22, 0x11, 0x80], "wraps at 4");
    }

    #[test]
    fn ct16_and_ct24_take_alpha_from_texa() {
        let mut memory = LocalMemory::default();
        let mut state = TextureState::default();
        state.write(reg::TEXA, 0x40 << 32 | 1 << 15 | 0x20, &memory);
        let ct16 = Buffer { base: 0, width: 1, psm: psm::CT16 };
        memory.write(ct16, 0, 0, 0x8000 | 0x1f); // red, A=1
        memory.write(ct16, 1, 0, 0x0000); // black, A=0: transparent with AEM
        state.write(reg::TEX0_1, tex0(0, 1, psm::CT16, 3, 3), &memory);
        assert_eq!(state.sample(0, 0, 0, &memory), [0xf8, 0, 0, 0x40]);
        assert_eq!(state.sample(0, 1, 0, &memory), [0, 0, 0, 0]);
        let ct24 = Buffer { base: 0x40, width: 1, psm: psm::CT24 };
        memory.write(ct24, 0, 0, 0x0001_0203);
        state.write(reg::TEX0_1, tex0(0x40, 1, psm::CT24, 3, 3), &memory);
        assert_eq!(state.sample(0, 0, 0, &memory), [3, 2, 1, 0x20]);
    }

    #[test]
    fn t8_loads_a_csm1_clut_with_swapped_entry_bits() {
        let mut memory = LocalMemory::default();
        // Palette block at 0x300 in raster order: position p holds p.
        let palette = Buffer { base: 0x300, width: 1, psm: psm::CT32 };
        for p in 0..256u32 {
            memory.write(palette, p % 16, p / 16, 0xff00_0000 | p);
        }
        let texture = Buffer { base: 0x100, width: 2, psm: psm::T8 };
        for (x, index) in [(0, 8), (1, 16), (2, 7), (3, 0x8a)] {
            memory.write(texture, x, 0, index);
        }
        let mut state = TextureState::default();
        let value = tex0(0x100, 2, psm::T8, 4, 4) | 0x300 << 37 | 1 << 61;
        state.write(reg::TEX0_1, value, &memory);
        let red = |x| state.sample(0, x, 0, &memory)[0];
        // Entries 8..16 and 16..24 trade places; 0..8 stay.
        assert_eq!([red(0), red(1), red(2), red(3)], [16, 8, 7, 0x92]);
    }

    #[test]
    fn t4_palettes_use_csa_and_cld_4_reloads_only_on_change() {
        let mut memory = LocalMemory::default();
        let palette = Buffer { base: 0x300, width: 1, psm: psm::CT32 };
        for i in 0..16u32 {
            memory.write(palette, i % 8, i / 8, 0x100 + i);
        }
        let texture = Buffer { base: 0x100, width: 2, psm: psm::T4 };
        memory.write(texture, 0, 0, 3);
        let mut state = TextureState::default();
        let value = tex0(0x100, 2, psm::T4, 4, 4) | 0x300 << 37 | 2 << 56 | 4 << 61;
        state.write(reg::TEX0_1, value, &memory);
        assert_eq!(state.sample(0, 0, 0, &memory)[..2], [0x03, 0x01], "entry 32 + 3");

        memory.write(palette, 3, 0, 0x999);
        state.write(reg::TEX0_1, value, &memory);
        assert_eq!(state.sample(0, 0, 0, &memory)[..2], [0x03, 0x01], "same CBP: no reload");
    }

    #[test]
    fn tex2_replaces_only_format_and_clut_fields() {
        let memory = LocalMemory::default();
        let mut state = TextureState::default();
        state.write(reg::TEX0_2, tex0(0x123, 4, psm::CT32, 5, 6), &memory);
        state.write(reg::TEX2_2, u64::from(psm::T8) << 20 | 0x55 << 37, &memory);
        let tex0 = state.tex0(1);
        assert_eq!((tex0.buffer.base, tex0.buffer.psm, tex0.size()), (0x123, psm::T8, (32, 64)));
        assert_eq!(tex0.cbp, 0x55);
    }

    #[test]
    fn texture_functions() {
        let (texel, colour) = ([200, 100, 50, 128], [128, 64, 255, 64]);
        assert_eq!(combine(Function::Modulate, true, texel, colour), [200, 50, 99, 64]);
        assert_eq!(combine(Function::Modulate, false, texel, colour)[3], 64);
        assert_eq!(combine(Function::Decal, true, texel, colour), texel);
        assert_eq!(combine(Function::Highlight, true, texel, colour), [255, 114, 163, 192]);
        assert_eq!(combine(Function::Highlight2, true, texel, colour)[3], 128);
    }
}
