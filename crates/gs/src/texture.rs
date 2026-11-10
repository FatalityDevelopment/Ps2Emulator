//! Texture mapping: `TEX0`/`TEX1`/`CLAMP`/`TEXA` decoding, the CLUT, texel
//! fetch with wrap modes and filtering, and the texture function (`TFX`).
//!
//! Only the base level is sampled: mipmapping (`MXL` > 0) is not emulated
//! yet, but the LOD still selects the magnification or minification filter.

use crate::memory::{Buffer, LocalMemory, psm};

/// A decoded `TEX0` register.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Tex0(pub(crate) u64);

impl Tex0 {
    /// Bits a `TEX2` write replaces: `PSM` and the CLUT fields.
    pub(crate) const TEX2_BITS: u64 = (0x3f << 20) | (!0 << 37);

    fn field(self, shift: u32, bits: u32) -> u32 {
        ((self.0 >> shift) & ((1 << bits) - 1)) as u32
    }

    /// The texture buffer (`TBP0`, `TBW`, `PSM`).
    pub(crate) fn buffer(self) -> Buffer {
        Buffer { base: self.field(0, 14), width: self.field(14, 6), psm: self.field(20, 6) as u8 }
    }

    /// Texture size in texels (`TW`/`TH`; values above 10 act as 10).
    pub(crate) fn size(self) -> (u32, u32) {
        (1 << self.field(26, 4).min(10), 1 << self.field(30, 4).min(10))
    }

    /// `TCC`: the texture supplies alpha.
    fn tcc(self) -> bool {
        self.field(34, 1) != 0
    }

    /// `TFX`: the texture function.
    fn tfx(self) -> u32 {
        self.field(35, 2)
    }

    fn cbp(self) -> u32 {
        self.field(37, 14)
    }

    fn cpsm(self) -> u8 {
        self.field(51, 4) as u8
    }

    fn csm2(self) -> bool {
        self.field(55, 1) != 0
    }

    fn csa(self) -> u32 {
        self.field(56, 5)
    }

    fn cld(self) -> u32 {
        self.field(61, 3)
    }

    /// Indexed (CLUT) texture formats: `T8`, `T4`, `T8H`, `T4HL`, `T4HH`.
    fn indexed(self) -> bool {
        self.buffer().psm & 7 >= 3
    }

    /// 256-entry index formats.
    fn eight_bit(self) -> bool {
        matches!(self.buffer().psm, psm::T8 | psm::T8H)
    }

    /// The CLUT holds 32-bit colours (`CPSM` = CT32/CT24) rather than 16-bit.
    fn clut_32(self) -> bool {
        self.cpsm() & 2 == 0
    }
}

/// The colour lookup table: 1 KiB of 16-bit entries. 32-bit colours keep
/// their low halves in entries 0..256 and their high halves in 256..512.
#[derive(Clone)]
pub(crate) struct Clut {
    ram: Box<[u16; 512]>,
    /// `CBP0`/`CBP1`, compared by `CLD` 4 and 5.
    cbp: [u32; 2],
}

impl Default for Clut {
    fn default() -> Self {
        Self { ram: Box::new([0; 512]), cbp: [0; 2] }
    }
}

impl std::fmt::Debug for Clut {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Clut").field("cbp", &self.cbp).finish_non_exhaustive()
    }
}

impl Clut {
    /// Applies a `TEX0`/`TEX2` write: loads the CLUT from local memory if
    /// `CLD` asks for it (only for indexed formats, as PCSX2 checks).
    pub(crate) fn write_tex0(&mut self, tex0: Tex0, texclut: u64, memory: &LocalMemory) {
        if !tex0.indexed() {
            return;
        }
        let cbp = tex0.cbp();
        match tex0.cld() {
            1 => {}
            2 => self.cbp[0] = cbp,
            3 => self.cbp[1] = cbp,
            4 | 5 => {
                let slot = (tex0.cld() - 4) as usize;
                if self.cbp[slot] == cbp {
                    return;
                }
                self.cbp[slot] = cbp;
            }
            // 0: no load; 6 and 7 are undefined and load nothing.
            _ => return,
        }
        self.load(tex0, texclut, memory);
    }

    fn load(&mut self, tex0: Tex0, texclut: u64, memory: &LocalMemory) {
        let count = if tex0.eight_bit() { 256 } else { 16 };
        let offset = if tex0.clut_32() { (tex0.csa() & 15) * 16 } else { tex0.csa() * 16 };
        // CSM1 stores 8-bit CLUTs as 16×16 pixels with index bits 3 and 4
        // swapped, 4-bit ones as 8×2; CSM2 stores a line at (COU×16, COV).
        let csm2 = tex0.csm2();
        let width = if csm2 { (texclut & 0x3f) as u32 } else { 1 };
        let buffer = Buffer { base: tex0.cbp(), width, psm: tex0.cpsm() };
        let (cou, cov) = (((texclut >> 6) & 0x3f) as u32 * 16, ((texclut >> 12) & 0x3ff) as u32);
        // An 8-bit CSM1 load with a CSA offset skips the groups below it.
        let first = if tex0.eight_bit() && !csm2 { offset } else { 0 };
        for i in first..count {
            let (x, y) = if csm2 {
                (cou + i, cov)
            } else if tex0.eight_bit() {
                let swapped = (i & !0x18) | ((i & 8) << 1) | ((i & 0x10) >> 1);
                (swapped & 15, swapped >> 4)
            } else {
                (i & 7, i >> 3)
            };
            let colour = memory.read(buffer, x, y);
            let entry = if tex0.eight_bit() && !csm2 { i } else { offset + i };
            if tex0.clut_32() {
                let entry = (entry & 0xff) as usize;
                self.ram[entry] = colour as u16;
                self.ram[entry + 256] = (colour >> 16) as u16;
            } else {
                self.ram[(entry & 0x1ff) as usize] = colour as u16;
            }
        }
    }

    /// The colour for `index`, in the CLUT's storage format.
    fn lookup(&self, tex0: Tex0, index: u32) -> u32 {
        if tex0.clut_32() {
            let offset = (tex0.csa() & 15) * 16;
            // 8-bit lookups clamp the group to the last one rather than wrap.
            let entry = ((index & 0xf0) + offset).min(240) + (index & 15);
            let entry = entry as usize;
            u32::from(self.ram[entry]) | (u32::from(self.ram[entry + 256]) << 16)
        } else {
            u32::from(self.ram[((tex0.csa() * 16 + index) & 0x1ff) as usize])
        }
    }
}

/// Texture registers of the drawing context in effect.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct TextureState {
    pub(crate) tex0: Tex0,
    pub(crate) tex1: u64,
    pub(crate) clamp: u64,
    pub(crate) texa: u64,
}

/// How a primitive picks between nearest and bilinear filtering.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Filter {
    /// The same filter for every pixel (`true` = bilinear).
    Fixed(bool),
    /// Chosen per pixel from the LOD, which depends on `Q`.
    ByLod,
}

/// Texture registers decoded once per primitive, so that sampling a
/// texel does no register decoding.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Sampler {
    tex0: Tex0,
    tex1: u64,
    texa: u64,
    buffer: Buffer,
    /// Texture size in texels.
    size: (i32, i32),
    /// `CLAMP` wrap mode, minimum and maximum, for U then V.
    wrap: [(u64, i32, i32); 2],
    /// Format of the colours texels expand from (the CLUT's when indexed).
    colour_format: u8,
    indexed: bool,
    filter: Filter,
}

impl Sampler {
    pub(crate) fn new(state: TextureState) -> Self {
        let TextureState { tex0, tex1, clamp, texa } = state;
        let (width, height) = tex0.size();
        let field = |shift: u32| ((clamp >> shift) & 0x3ff) as i32;
        let magnify = tex1 & (1 << 5) != 0;
        let minify = matches!((tex1 >> 6) & 7, 1 | 4 | 5);
        // With LCM the LOD is the constant K; otherwise it only matters
        // when magnification and minification filter differently.
        let filter = if tex1 & 1 != 0 {
            Filter::Fixed(if lod_k(tex1) <= 0.0 { magnify } else { minify })
        } else if magnify == minify {
            Filter::Fixed(magnify)
        } else {
            Filter::ByLod
        };
        let indexed = tex0.indexed();
        let colour_format = match (indexed, tex0.clut_32()) {
            (false, _) => tex0.buffer().psm,
            (true, true) => tex0.cpsm(),
            (true, false) => psm::CT16,
        };
        Self {
            tex0,
            tex1,
            texa,
            buffer: tex0.buffer(),
            size: (width as i32, height as i32),
            wrap: [(clamp & 3, field(4), field(14)), ((clamp >> 2) & 3, field(24), field(34))],
            colour_format,
            indexed,
            filter,
        }
    }

    /// Texture size in texels, for scaling normalised `S`/`T`.
    pub(crate) fn size(&self) -> (f64, f64) {
        (f64::from(self.size.0), f64::from(self.size.1))
    }

    /// Whether the LOD selects a linear filter (`TEX1.MMAG`/`MMIN`).
    fn linear(&self, q: f64) -> bool {
        match self.filter {
            Filter::Fixed(linear) => linear,
            Filter::ByLod => {
                let tex1 = self.tex1;
                let l = ((tex1 >> 19) & 3) as i32;
                let lod = (1.0 / q.abs()).log2() * f64::from(1 << l) + lod_k(tex1);
                if lod <= 0.0 { tex1 & (1 << 5) != 0 } else { matches!((tex1 >> 6) & 7, 1 | 4 | 5) }
            }
        }
    }
}

/// `TEX1.K`, the LOD bias (signed 7.4 fixed point).
fn lod_k(tex1: u64) -> f64 {
    f64::from((((tex1 >> 32) & 0xfff) as i32) << 20 >> 20) / 16.0
}

/// A texture ready to be sampled.
pub(crate) struct Texture<'a> {
    pub(crate) memory: &'a LocalMemory,
    pub(crate) clut: &'a Clut,
    pub(crate) sampler: Sampler,
}

impl Texture<'_> {
    /// Samples at texel coordinates (`u`, `v`), `q` being the perspective
    /// divisor used for the LOD (1 for `UV` coordinates), and applies the
    /// texture function to the vertex colour.
    #[inline]
    pub(crate) fn shade(&self, u: f64, v: f64, q: f64, vertex: [u8; 4]) -> [u8; 4] {
        let linear = self.sampler.linear(q);
        let texel = if linear { self.bilinear(u, v) } else { self.nearest(u, v) };
        function(texel, vertex, self.sampler.tex0)
    }

    fn nearest(&self, u: f64, v: f64) -> [u8; 4] {
        self.texel(u.floor() as i32, v.floor() as i32)
    }

    fn bilinear(&self, u: f64, v: f64) -> [u8; 4] {
        let (u, v) = (u - 0.5, v - 0.5);
        let (u0, v0) = (u.floor(), v.floor());
        let (fu, fv) = (u - u0, v - v0);
        let (u0, v0) = (u0 as i32, v0 as i32);
        let [a, b, c, d] =
            [(u0, v0), (u0 + 1, v0), (u0, v0 + 1), (u0 + 1, v0 + 1)].map(|(u, v)| self.texel(u, v));
        std::array::from_fn(|k| {
            let top = f64::from(a[k]) + (f64::from(b[k]) - f64::from(a[k])) * fu;
            let bottom = f64::from(c[k]) + (f64::from(d[k]) - f64::from(c[k])) * fu;
            (top + (bottom - top) * fv) as u8
        })
    }

    /// The texel at integer coordinates after the `CLAMP` wrap modes.
    #[inline]
    fn texel(&self, u: i32, v: i32) -> [u8; 4] {
        let sampler = &self.sampler;
        let [(mode_u, min_u, max_u), (mode_v, min_v, max_v)] = sampler.wrap;
        let u = wrap(u, sampler.size.0, mode_u, min_u, max_u);
        let v = wrap(v, sampler.size.1, mode_v, min_v, max_v);
        let raw = self.memory.read(sampler.buffer, u as u32, v as u32);
        let colour = if sampler.indexed { self.clut.lookup(sampler.tex0, raw) } else { raw };
        expand(colour, sampler.colour_format, sampler.texa)
    }
}

/// Applies a `CLAMP` wrap mode to one coordinate.
fn wrap(coord: i32, size: i32, mode: u64, min: i32, max: i32) -> i32 {
    match mode {
        0 => coord & (size - 1),
        1 => coord.clamp(0, size - 1),
        2 => coord.clamp(min, max.max(min)),
        // Region repeat: MINU is a mask, MAXU a fixed offset.
        _ => (coord & min) | max,
    }
}

/// Expands a stored colour to RGBA, taking missing alpha from `TEXA`.
fn expand(colour: u32, format: u8, texa: u64) -> [u8; 4] {
    let ta0 = texa as u8;
    let ta1 = (texa >> 32) as u8;
    let aem = texa & (1 << 15) != 0;
    match psm::bits_per_pixel(format) {
        16 => {
            let channel = |shift: u32| (((colour >> shift) & 0x1f) << 3) as u8;
            let alpha = if colour & 0x8000 != 0 {
                ta1
            } else if aem && colour & 0x7fff == 0 {
                0
            } else {
                ta0
            };
            [channel(0), channel(5), channel(10), alpha]
        }
        24 => {
            let [r, g, b, _] = colour.to_le_bytes();
            let alpha = if aem && colour & 0x00ff_ffff == 0 { 0 } else { ta0 };
            [r, g, b, alpha]
        }
        _ => colour.to_le_bytes(),
    }
}

/// The texture function: combines texel and vertex colour (`TFX`, `TCC`).
fn function(texel: [u8; 4], vertex: [u8; 4], tex0: Tex0) -> [u8; 4] {
    let modulate = |k: usize| ((u32::from(texel[k]) * u32::from(vertex[k])) >> 7).min(255);
    let highlight = |k: usize| (modulate(k) + u32::from(vertex[3])).min(255) as u8;
    let (rgb, alpha): ([u8; 3], u8) = match tex0.tfx() {
        0 => ([0, 1, 2].map(|k| modulate(k) as u8), modulate(3) as u8),
        1 => ([texel[0], texel[1], texel[2]], texel[3]),
        2 => {
            ([0, 1, 2].map(highlight), (u32::from(texel[3]) + u32::from(vertex[3])).min(255) as u8)
        }
        _ => ([0, 1, 2].map(highlight), texel[3]),
    };
    let alpha = if tex0.tcc() { alpha } else { vertex[3] };
    [rgb[0], rgb[1], rgb[2], alpha]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tex0(psm: u8, tw: u64, th: u64) -> u64 {
        (2 << 14) | (u64::from(psm) << 20) | (tw << 26) | (th << 30)
    }

    #[test]
    fn wrap_modes() {
        assert_eq!(wrap(17, 16, 0, 0, 0), 1, "repeat");
        assert_eq!(wrap(-1, 16, 1, 0, 0), 0, "clamp low");
        assert_eq!(wrap(40, 16, 1, 0, 0), 15, "clamp high");
        assert_eq!(wrap(40, 64, 2, 4, 20), 20, "region clamp");
        assert_eq!(wrap(0x35, 64, 3, 0x0f, 0x20), 0x25, "region repeat");
    }

    #[test]
    fn texa_supplies_missing_alpha() {
        let texa = 0x40 | (1 << 15) | (0x90 << 32);
        assert_eq!(expand(0x8000 | 0x1f, psm::CT16, texa), [0xf8, 0, 0, 0x90], "TA1");
        assert_eq!(expand(0x1f, psm::CT16, texa), [0xf8, 0, 0, 0x40], "TA0");
        assert_eq!(expand(0, psm::CT16, texa), [0, 0, 0, 0], "AEM: black is clear");
        assert_eq!(expand(0x1234_5678, psm::CT24, texa)[3], 0x40);
        assert_eq!(expand(0x1234_5678, psm::CT32, texa)[3], 0x12);
    }

    #[test]
    fn texture_functions() {
        let texel = [0x80, 0x40, 0xff, 0x80];
        let vertex = [0x80, 0x80, 0x80, 0x40];
        let tfx = |tfx: u64, tcc: bool| Tex0((tfx << 35) | (u64::from(tcc) << 34));
        assert_eq!(function(texel, vertex, tfx(0, true)), [0x80, 0x40, 0xff, 0x40], "modulate");
        assert_eq!(function(texel, vertex, tfx(0, false))[3], 0x40, "vertex alpha");
        assert_eq!(function(texel, vertex, tfx(1, true)), texel, "decal");
        assert_eq!(function(texel, vertex, tfx(2, true)), [0xc0, 0x80, 0xff, 0xc0], "highlight");
        assert_eq!(function(texel, vertex, tfx(3, true))[3], 0x80, "highlight2 keeps alpha");
    }

    #[test]
    fn csm1_clut_swaps_index_bits_3_and_4() {
        let mut memory = LocalMemory::default();
        let clut = Buffer { base: 64, width: 1, psm: psm::CT32 };
        for y in 0..16 {
            for x in 0..16 {
                memory.write(clut, x, y, 0x8000_0000 | (y << 8) | x, 0);
            }
        }
        let tex0 = Tex0(tex0(psm::T8, 4, 4) | (64 << 37) | (1 << 61));
        let mut table = Clut::default();
        table.write_tex0(tex0, 0, &memory);
        assert_eq!(table.lookup(tex0, 7), 0x8000_0007);
        assert_eq!(table.lookup(tex0, 8), 0x8000_0100, "index 8 is (0, 1)");
        assert_eq!(table.lookup(tex0, 16), 0x8000_0008, "index 16 is (8, 0)");
        assert_eq!(table.lookup(tex0, 255), 0x8000_0f0f);
    }

    #[test]
    fn clut_loads_follow_cld() {
        let mut memory = LocalMemory::default();
        let clut = Buffer { base: 64, width: 1, psm: psm::CT16 };
        memory.write(clut, 1, 0, 0x1111, 0);
        let base = tex0(psm::T4, 4, 4) | (64 << 37) | (u64::from(psm::CT16) << 51);
        let mut table = Clut::default();
        table.write_tex0(Tex0(base), 0, &memory); // CLD 0: no load
        assert_eq!(table.lookup(Tex0(base), 1), 0);
        table.write_tex0(Tex0(base | (4 << 61)), 0, &memory); // CBP0 differs: load
        assert_eq!(table.lookup(Tex0(base), 1), 0x1111);
        memory.write(clut, 1, 0, 0x2222, 0);
        table.write_tex0(Tex0(base | (4 << 61)), 0, &memory); // same CBP0: kept
        assert_eq!(table.lookup(Tex0(base), 1), 0x1111);
        // CSA selects a 16-entry palette.
        table.write_tex0(Tex0(base | (1 << 61) | (3 << 56)), 0, &memory);
        assert_eq!(table.lookup(Tex0(base | (3 << 56)), 1), 0x2222);
        assert_eq!(table.lookup(Tex0(base), 1), 0x1111, "palette 0 untouched");
    }

    #[test]
    fn csm2_loads_a_line_at_cou_cov() {
        let mut memory = LocalMemory::default();
        let clut = Buffer { base: 0, width: 2, psm: psm::CT16 };
        memory.write(clut, 16 + 3, 5, 0x7fff, 0);
        let tex0 = tex0(psm::T4, 4, 4) | (u64::from(psm::CT16) << 51) | (1 << 55) | (1 << 61);
        let texclut = 2 | (1 << 6) | (5 << 12);
        let mut table = Clut::default();
        table.write_tex0(Tex0(tex0), texclut, &memory);
        assert_eq!(table.lookup(Tex0(tex0), 3), 0x7fff);
    }

    #[test]
    fn sampling_wraps_filters_and_reads_through_the_clut() {
        let mut memory = LocalMemory::default();
        let image = Buffer { base: 0, width: 2, psm: psm::CT32 };
        memory.write(image, 0, 0, 0xff00_0000, 0);
        memory.write(image, 1, 0, 0xff00_00ff, 0);
        let clut = Clut::default();
        let state = TextureState {
            tex0: Tex0(tex0(psm::CT32, 1, 1) | (1 << 34) | (1 << 35)),
            ..TextureState::default()
        };
        let texture = Texture { memory: &memory, clut: &clut, sampler: Sampler::new(state) };
        let white = [0x80; 4];
        assert_eq!(texture.shade(1.5, 0.5, 1.0, white), [0xff, 0, 0, 0xff], "nearest");
        assert_eq!(texture.shade(3.5, 0.5, 1.0, white)[0], 0xff, "repeat across 2 texels");

        let linear = TextureState { tex1: 1 << 5, ..state };
        let texture = Texture { memory: &memory, clut: &clut, sampler: Sampler::new(linear) };
        let red = texture.shade(1.0, 0.5, 1.0, white)[0];
        assert!((0x7e..=0x80).contains(&red), "halfway between texels: {red:#x}");

        let mut memory = LocalMemory::default();
        memory.write(Buffer { psm: psm::T4, ..image }, 0, 0, 1, 0);
        memory.write(Buffer { base: 64, width: 1, psm: psm::CT32 }, 1, 0, 0x8012_3456, 0);
        let mut clut = Clut::default();
        let indexed = Tex0(tex0(psm::T4, 2, 2) | (1 << 34) | (1 << 35) | (64 << 37) | (1 << 61));
        clut.write_tex0(indexed, 0, &memory);
        let state = TextureState { tex0: indexed, ..TextureState::default() };
        let texture = Texture { memory: &memory, clut: &clut, sampler: Sampler::new(state) };
        assert_eq!(texture.shade(0.0, 0.0, 1.0, white), [0x56, 0x34, 0x12, 0x80]);
    }
}
