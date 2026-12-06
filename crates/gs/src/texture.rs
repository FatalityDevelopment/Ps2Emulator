//! Texture mapping: `TEX0`/`TEX1`/`CLAMP`/`TEXA` decoding, the CLUT, texel
//! fetch with wrap modes and filtering, and the texture function (`TFX`).
//!
//! Only the base level is sampled: mipmapping (`MXL` > 0) is not emulated
//! yet, but the LOD still selects the magnification or minification filter.
//!
//! Colours are packed RGBA words (red in the low byte) and filtering is
//! integer arithmetic with 8 fractional bits: this runs per pixel.

use crate::memory::{Buffer, HalfRow, LocalMemory, Row, Scanline, Texels, WordRow, Words, psm};

/// How a texture's texels are read and become colours. The common formats
/// have their own implementation, so that the pixel loops compiled for
/// them decide nothing per texel; [`AnyFormat`] handles every format.
pub(crate) trait Fetch {
    /// The colour of the texel at wrapped coordinates (`u`, `v`).
    fn fetch(texture: &Texture, u: u32, v: u32) -> u32;
}

/// Every format, decided per texel from the [`Sampler`].
pub(crate) struct AnyFormat;

/// `T8` through the expanded palette.
pub(crate) struct Indexed8;

/// `CT32`: the stored word is the colour.
pub(crate) struct Rgba32;

/// `CT16`, alpha from `TEXA`.
pub(crate) struct Rgba16;

impl Fetch for AnyFormat {
    #[inline(always)]
    fn fetch(texture: &Texture, u: u32, v: u32) -> u32 {
        texture.fetch(u, v)
    }
}

impl Fetch for Indexed8 {
    #[inline(always)]
    fn fetch(texture: &Texture, u: u32, v: u32) -> u32 {
        let index = Texels::Byte.read(texture.words, texture.sampler.buffer, u, v);
        texture.clut.palette[(index & 0xff) as usize]
    }
}

impl Fetch for Rgba32 {
    #[inline(always)]
    fn fetch(texture: &Texture, u: u32, v: u32) -> u32 {
        let layout = Texels::Word { shift: 0, mask: u32::MAX };
        layout.read(texture.words, texture.sampler.buffer, u, v)
    }
}

impl Fetch for Rgba16 {
    #[inline(always)]
    fn fetch(texture: &Texture, u: u32, v: u32) -> u32 {
        let raw = Texels::CT16.read(texture.words, texture.sampler.buffer, u, v);
        expand(raw, psm::CT16, texture.sampler.texa)
    }
}

/// Which [`Fetch`] implementation a [`Sampler`] can use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Format {
    Any,
    Indexed8,
    Rgba32,
    Rgba16,
}

/// A decoded `TEX0` register.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Tex0(pub(crate) u64);

impl Tex0 {
    /// Wraps the raw register value.
    pub const fn new(bits: u64) -> Self {
        Self(bits)
    }

    /// The raw register value.
    pub const fn bits(self) -> u64 {
        self.0
    }

    /// Bits a `TEX2` write replaces: `PSM` and the CLUT fields.
    pub(crate) const TEX2_BITS: u64 = (0x3f << 20) | (!0 << 37);
    /// Bits that select how CLUT entries become colours: `PSM` (index
    /// width), `CPSM` and `CSA`.
    const PALETTE_BITS: u64 = (0x3f << 20) | (0xf << 51) | (0x1f << 56);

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
    pub(crate) fn indexed(self) -> bool {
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
    /// The colour of every index as RGBA for the texture in
    /// `palette_key`, so indexed texels cost one lookup while drawing.
    palette: Box<[u32; 256]>,
    /// The `TEX0` fields and `TEXA` that `palette` was expanded for;
    /// `None` after a CLUT load.
    palette_key: Option<(u64, u64)>,
    /// Counts palette expansions, so a renderer holding copies can tell
    /// when `palette` changed.
    generation: u64,
}

impl Default for Clut {
    fn default() -> Self {
        Self {
            ram: Box::new([0; 512]),
            cbp: [0; 2],
            palette: Box::new([0; 256]),
            palette_key: None,
            generation: 0,
        }
    }
}

impl std::fmt::Debug for Clut {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Clut").field("cbp", &self.cbp).finish_non_exhaustive()
    }
}

/// The CLUT's RAM and `CBP`s; the expanded palette is a cache, rebuilt
/// after a load under a new generation.
impl ps2_state::State for Clut {
    fn save(&self, w: &mut ps2_state::Writer) {
        self.ram.save(w);
        self.cbp.save(w);
    }

    fn load(&mut self, r: &mut ps2_state::Reader<'_>) -> Result<(), ps2_state::Error> {
        self.ram.load(r)?;
        self.cbp.load(r)?;
        self.palette_key = None;
        self.generation += 1;
        Ok(())
    }
}

impl Clut {
    /// Takes over from `previous`: a palette generation it has not used,
    /// so a renderer holding its palettes sees them change.
    pub(crate) fn follow(&mut self, previous: &Clut) {
        self.generation = self.generation.max(previous.generation) + 1;
        self.palette_key = None;
    }

    /// Encodes the CLUT (the expanded palette is rebuilt when needed).
    pub(crate) fn save(&self, w: &mut crate::trace::Writer) {
        for &entry in self.ram.iter() {
            w.u16(entry);
        }
        w.u32(self.cbp[0]);
        w.u32(self.cbp[1]);
    }

    pub(crate) fn restore(r: &mut crate::trace::Reader) -> Result<Self, String> {
        let mut clut = Self::default();
        for entry in clut.ram.iter_mut() {
            *entry = r.u16()?;
        }
        clut.cbp = [r.u32()?, r.u32()?];
        Ok(clut)
    }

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

    /// The pixels [`Clut::write_tex0`] would read from local memory for
    /// this write: the buffer and the rectangle (x, y, columns, rows), or
    /// `None` if it loads nothing. Changes nothing.
    pub(crate) fn load_region(
        &self,
        tex0: Tex0,
        texclut: u64,
    ) -> Option<(Buffer, u32, u32, u32, u32)> {
        if !tex0.indexed() {
            return None;
        }
        match tex0.cld() {
            1..=3 => {}
            4 | 5 if self.cbp[(tex0.cld() - 4) as usize] != tex0.cbp() => {}
            _ => return None,
        }
        let csm2 = tex0.csm2();
        let width = if csm2 { (texclut & 0x3f) as u32 } else { 1 };
        let buffer = Buffer { base: tex0.cbp(), width, psm: tex0.cpsm() };
        let count = if tex0.eight_bit() { 256 } else { 16 };
        Some(if csm2 {
            let (cou, cov) =
                (((texclut >> 6) & 0x3f) as u32 * 16, ((texclut >> 12) & 0x3ff) as u32);
            (buffer, cou, cov, count, 1)
        } else if tex0.eight_bit() {
            (buffer, 0, 0, 16, 16)
        } else {
            (buffer, 0, 0, 8, 2)
        })
    }

    fn load(&mut self, tex0: Tex0, texclut: u64, memory: &LocalMemory) {
        self.palette_key = None;
        // The format is chosen once a load, each line's addressing once a
        // line.
        match tex0.cpsm() {
            psm::CT32 | psm::CT24 => self.load_as::<WordRow>(tex0, texclut, memory.as_words()),
            psm::CT16 | psm::CT16S => self.load_as::<HalfRow>(tex0, texclut, memory.as_words()),
            _ => self.load_as::<Row>(tex0, texclut, memory.as_words()),
        }
    }

    /// [`Clut::load`] through scanlines of type `R`.
    fn load_as<R: Scanline>(&mut self, tex0: Tex0, texclut: u64, words: &Words) {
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
        // The index stored at pixel (x, y) of the CLUT's area, from its
        // top left (swapping bits 3 and 4 is its own inverse).
        let (columns, rows, x0, y0) = if csm2 {
            (count, 1, cou, cov)
        } else if tex0.eight_bit() {
            (16, 16, 0, 0)
        } else {
            (8, 2, 0, 0)
        };
        for y in 0..rows {
            let row = R::new(buffer, y0 + y);
            for x in 0..columns {
                let i = if csm2 {
                    x
                } else if tex0.eight_bit() {
                    let at = y * 16 + x;
                    (at & !0x18) | ((at & 8) << 1) | ((at & 0x10) >> 1)
                } else {
                    y * 8 + x
                };
                if i < first {
                    continue;
                }
                let colour = row.read(words, x0 + x);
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
    }

    /// Expands the palette of the indexed texture `tex0` unless it is
    /// already current. Call before sampling an indexed texture.
    pub(crate) fn prepare(&mut self, tex0: Tex0, texa: u64) {
        if !tex0.indexed() {
            return;
        }
        let key = (tex0.0 & Tex0::PALETTE_BITS, texa);
        if self.palette_key == Some(key) {
            return;
        }
        let format = if tex0.clut_32() { tex0.cpsm() } else { psm::CT16 };
        let count = if tex0.eight_bit() { 256 } else { 16 };
        for index in 0..count {
            self.palette[index as usize] = expand(self.lookup(tex0, index), format, texa);
        }
        self.palette_key = Some(key);
        self.generation += 1;
    }

    /// The expanded palette of `tex0` (see [`Clut::prepare`]) and a number
    /// that changes whenever the palette does.
    pub(crate) fn palette(&mut self, tex0: Tex0, texa: u64) -> (u64, &[u32; 256]) {
        self.prepare(tex0, texa);
        (self.generation, &self.palette)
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
#[derive(Debug, Clone, Copy, PartialEq)]
enum Filter {
    /// The same filter for every pixel (`true` = bilinear).
    Fixed(bool),
    /// Chosen per pixel from the LOD `log2(1 / |Q|) << L + K`: a LOD of
    /// zero or less magnifies, which is `|Q| >= threshold`.
    ByLod { threshold: f64, magnify: bool, minify: bool },
}

/// Texture registers decoded once per primitive, so that sampling a
/// texel does no register decoding.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Sampler {
    texa: u64,
    /// `TEX0.TFX`: the texture function.
    tfx: u32,
    /// `TEX0.TCC`: the texture supplies alpha.
    tcc: bool,
    buffer: Buffer,
    /// How `buffer` stores its texels.
    texels: Texels,
    /// Texture size in texels.
    size: (i32, i32),
    /// `CLAMP` wrap mode, minimum and maximum, for U then V.
    wrap: [(u64, i32, i32); 2],
    /// How stored texels become colours.
    source: Source,
    filter: Filter,
}

/// How a stored texel becomes an RGBA colour.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Source {
    /// `CT32`: the stored word is the colour.
    Rgba,
    /// An index into the expanded palette ([`Clut::prepare`]).
    Indexed,
    /// A 24- or 16-bit colour in this format; `TEXA` supplies alpha.
    Expand(u8),
}

/// How a stored texel becomes a colour (see [`TextureSetup`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextureSource {
    /// The stored value is the RGBA colour (`CT32`, and any other format
    /// that is neither indexed nor 16 or 24 bits).
    Raw,
    /// An index into the expanded palette.
    Indexed,
    /// A 16-bit 5:5:5:1 colour, alpha from `TEXA`.
    Expand16,
    /// A 24-bit colour, alpha from `TEXA`.
    Expand24,
}

/// One axis of `CLAMP`: the wrap mode (0 repeat, 1 clamp, 2 region clamp,
/// 3 region repeat) and its `MIN` and `MAX` values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WrapSetup {
    /// The mode.
    pub mode: u8,
    /// `MINU`/`MINV`.
    pub min: i32,
    /// `MAXU`/`MAXV`.
    pub max: i32,
}

/// Which filter a pixel uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FilterSetup {
    /// The same for every pixel (`true` = bilinear).
    Fixed(bool),
    /// Bilinear if `|Q|` (the fixed-point plane value shifted down by 16
    /// bits) reaches `threshold` (`magnify`), else `minify`.
    ByQ {
        /// The least `|Q|` that magnifies.
        threshold: i64,
        /// The magnification filter is bilinear.
        magnify: bool,
        /// The minification filter is bilinear.
        minify: bool,
    },
}

/// Texel indices read along one axis, inclusive: one range, or two when
/// the primitive wraps around the texture's edge.
pub type TexelRanges = [Option<(u32, u32)>; 2];

/// A primitive's texture, decoded for per-pixel evaluation.
#[derive(Debug, Clone, Copy)]
pub struct TextureSetup {
    /// Where the texels are.
    pub buffer: Buffer,
    /// How they become colours.
    pub source: TextureSource,
    /// `TEXA`.
    pub texa: u64,
    /// `TEX0.TFX`.
    pub tfx: u8,
    /// `TEX0.TCC`.
    pub tcc: bool,
    /// Size in texels.
    pub size: (u32, u32),
    /// `CLAMP` for U and V.
    pub wrap: [WrapSetup; 2],
    /// Coordinates are `UV` texels, not `STQ`.
    pub fst: bool,
    /// The filter choice.
    pub filter: FilterSetup,
    /// Texels the primitive can read, for U then V (a superset; the whole
    /// texture or wrap region when that is all that can be said).
    pub region: [TexelRanges; 2],
}

impl TextureSetup {
    /// The texels a primitive reads, from the texel indices it reaches on
    /// each axis before wrapping (inclusive, the bilinear neighbour
    /// included; `None` when nothing is known), through the wrap modes.
    pub fn wrap_texels(&self, texels: Option<[(i64, i64); 2]>) -> [TexelRanges; 2] {
        wrap_texels(self.size, self.wrap, texels)
    }
}

/// [`TextureSetup::wrap_texels`] for a texture of `size` wrapping as `wrap`.
fn wrap_texels(
    size: (u32, u32),
    wrap: [WrapSetup; 2],
    texels: Option<[(i64, i64); 2]>,
) -> [TexelRanges; 2] {
    let axis = |n: usize| -> TexelRanges {
        let size = i64::from(if n == 0 { size.0 } else { size.1 });
        let WrapSetup { mode, min, max } = wrap[n];
        let (min, max) = (i64::from(min), i64::from(max));
        let whole = match mode {
            0 | 1 => (0, size - 1),
            2 => (min, max.max(min)),
            // `(coord & MIN) | MAX` lies between MAX and MIN | MAX.
            _ => (max, min | max),
        };
        let range = |(lo, hi): (i64, i64)| Some((lo as u32, hi as u32));
        let Some((lo, hi)) = texels.map(|t| t[n]) else { return [range(whole), None] };
        match mode {
            0 if hi - lo + 1 < size => {
                let (a, b) = (lo.rem_euclid(size), hi.rem_euclid(size));
                if a <= b { [range((a, b)), None] } else { [range((a, size - 1)), range((0, b))] }
            }
            1 | 2 => [range((lo.clamp(whole.0, whole.1), hi.clamp(whole.0, whole.1))), None],
            _ => [range(whole), None],
        }
    };
    [axis(0), axis(1)]
}

impl Sampler {
    /// The sampler as per-pixel evaluation needs it; `lod` is the
    /// primitive's filter choice.
    pub(crate) fn setup(&self, fst: bool, lod: Lod, region: [TexelRanges; 2]) -> TextureSetup {
        let wrap = self.wrap.map(|(mode, min, max)| WrapSetup { mode: mode as u8, min, max });
        TextureSetup {
            buffer: self.buffer,
            source: match self.source {
                Source::Rgba => TextureSource::Raw,
                Source::Indexed => TextureSource::Indexed,
                Source::Expand(format) => match psm::bits_per_pixel(format) {
                    16 => TextureSource::Expand16,
                    24 => TextureSource::Expand24,
                    _ => TextureSource::Raw,
                },
            },
            texa: self.texa,
            tfx: self.tfx as u8,
            tcc: self.tcc,
            size: (self.size.0 as u32, self.size.1 as u32),
            wrap,
            fst,
            region,
            filter: match lod {
                Lod::Fixed(linear) => FilterSetup::Fixed(linear),
                Lod::ByQ { threshold, magnify, minify } => {
                    FilterSetup::ByQ { threshold, magnify, minify }
                }
            },
        }
    }

    /// The texels a primitive reads (see [`TextureSetup::wrap_texels`]).
    pub(crate) fn region(&self, texels: Option<[(i64, i64); 2]>) -> [TexelRanges; 2] {
        let wrap = self.wrap.map(|(mode, min, max)| WrapSetup { mode: mode as u8, min, max });
        wrap_texels((self.size.0 as u32, self.size.1 as u32), wrap, texels)
    }

    /// The most specialised [`Fetch`] that reads this texture exactly as
    /// [`Texture::fetch`] does.
    pub(crate) fn format(&self) -> Format {
        match (self.buffer.psm, self.source) {
            (psm::T8, Source::Indexed) => Format::Indexed8,
            (psm::CT32, Source::Rgba) => Format::Rgba32,
            (psm::CT16, Source::Expand(psm::CT16)) => Format::Rgba16,
            _ => Format::Any,
        }
    }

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
            let l = ((tex1 >> 19) & 3) as i32;
            let threshold = (lod_k(tex1) / f64::from(1 << l)).exp2();
            Filter::ByLod { threshold, magnify, minify }
        };
        let format = tex0.buffer().psm;
        let source = if tex0.indexed() {
            Source::Indexed
        } else if psm::bits_per_pixel(format) == 32 {
            Source::Rgba
        } else {
            Source::Expand(format)
        };
        Self {
            texa,
            tfx: tex0.tfx(),
            tcc: tex0.tcc(),
            buffer: tex0.buffer(),
            texels: Texels::of(format),
            size: (width as i32, height as i32),
            wrap: [(clamp & 3, field(4), field(14)), ((clamp >> 2) & 3, field(24), field(34))],
            source,
            filter,
        }
    }

    /// Texture size in texels, for scaling normalised `S`/`T`.
    pub(crate) fn size(&self) -> (i64, i64) {
        (i64::from(self.size.0), i64::from(self.size.1))
    }

    /// The filter choice for a primitive whose `Q` values are scaled by
    /// `scale` into integers (see `draw::Coordinates`): the LOD threshold
    /// becomes the least integer `|Q|` that magnifies.
    pub(crate) fn lod(&self, scale: f64) -> Lod {
        match self.filter {
            Filter::Fixed(linear) => Lod::Fixed(linear),
            Filter::ByLod { threshold, magnify, minify } => {
                let threshold = (threshold * scale).ceil();
                // Saturating; NaN (a zero scale times infinity) magnifies.
                let threshold = if threshold.is_nan() { 0 } else { threshold as i64 };
                Lod::ByQ { threshold, magnify, minify }
            }
        }
    }

    /// Whether the LOD selects a linear filter (`TEX1.MMAG`/`MMIN`).
    #[inline(always)]
    pub(crate) fn linear(&self, q: f64) -> bool {
        match self.filter {
            Filter::Fixed(linear) => linear,
            Filter::ByLod { threshold, magnify, minify } => {
                if q.abs() >= threshold {
                    magnify
                } else {
                    minify
                }
            }
        }
    }
}

/// `TEX1.K`, the LOD bias (signed 7.4 fixed point).
fn lod_k(tex1: u64) -> f64 {
    f64::from((((tex1 >> 32) & 0xfff) as i32) << 20 >> 20) / 16.0
}

/// One texture coordinate of a sample: the texel (nearest), or the two
/// neighbouring texels and the weight of the second in 1/256ths
/// (bilinear).
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Tap {
    pub(crate) first: u32,
    pub(crate) second: u32,
    pub(crate) weight: u32,
}

/// A texture ready to be sampled. Indexed textures read the palette
/// expanded by [`Clut::prepare`].
pub(crate) struct Texture<'a> {
    /// The words of local memory.
    pub(crate) words: &'a Words,
    pub(crate) clut: &'a Clut,
    pub(crate) sampler: &'a Sampler,
}

impl Texture<'_> {
    /// Samples at texel coordinates (`u`, `v`, with 8 fraction bits) with
    /// the bilinear filter if `linear`, and applies the texture function to
    /// the vertex colour. `K` reads the texels.
    #[inline(always)]
    pub(crate) fn shade<K: Fetch>(&self, u: i64, v: i64, linear: bool, vertex: u32) -> u32 {
        let texel = if linear {
            self.bilinear_as::<K>(self.tap(0, u, true), self.tap(1, v, true))
        } else {
            K::fetch(self, self.tap(0, u, false).first, self.tap(1, v, false).first)
        };
        self.apply(texel, vertex)
    }

    /// Resolves coordinate `coord` on `axis` (0 = U, 1 = V; texels with 8
    /// fraction bits) to wrapped texel positions for the nearest or the
    /// bilinear filter.
    #[inline(always)]
    pub(crate) fn tap(&self, axis: usize, coord: i64, linear: bool) -> Tap {
        let sampler = self.sampler;
        let size = if axis == 0 { sampler.size.0 } else { sampler.size.1 };
        let (mode, min, max) = sampler.wrap[axis];
        let wrapped = |texel: i32| wrap(texel, size, mode, min, max) as u32;
        if linear {
            // Texel centres sit at half coordinates.
            let fixed = saturate(coord.saturating_sub(128));
            let texel = fixed >> 8;
            Tap {
                first: wrapped(texel),
                second: wrapped(texel.wrapping_add(1)),
                weight: (fixed & 0xff) as u32,
            }
        } else {
            let texel = wrapped(saturate(coord >> 8));
            Tap { first: texel, second: texel, weight: 0 }
        }
    }

    /// Bilinear blend of the four texels around a sample.
    #[inline(always)]
    pub(crate) fn bilinear(&self, u: Tap, v: Tap) -> u32 {
        self.bilinear_as::<AnyFormat>(u, v)
    }

    /// [`Texture::bilinear`] for a texture `K` reads.
    #[inline(always)]
    fn bilinear_as<K: Fetch>(&self, u: Tap, v: Tap) -> u32 {
        let fetch = |u, v| K::fetch(self, u, v);
        let top = mix(fetch(u.first, v.first), fetch(u.second, v.first), u.weight);
        let bottom = mix(fetch(u.first, v.second), fetch(u.second, v.second), u.weight);
        mix(top, bottom, v.weight)
    }

    /// The colour of the texel at wrapped coordinates (`u`, `v`).
    #[inline(always)]
    pub(crate) fn fetch(&self, u: u32, v: u32) -> u32 {
        let sampler = self.sampler;
        let raw = sampler.texels.read(self.words, sampler.buffer, u, v);
        match sampler.source {
            Source::Rgba => raw,
            Source::Indexed => self.clut.palette[(raw & 0xff) as usize],
            Source::Expand(format) => expand(raw, format, sampler.texa),
        }
    }

    /// Applies the texture function to a sampled texel.
    #[inline(always)]
    pub(crate) fn apply(&self, texel: u32, vertex: u32) -> u32 {
        function(texel, vertex, self.sampler.tfx, self.sampler.tcc)
    }
}

/// `value` clamped to the `i32` range (texel positions far outside the
/// texture wrap or clamp the same as the nearest representable one).
#[inline(always)]
fn saturate(value: i64) -> i32 {
    value.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32
}

/// The filter choice of a primitive (see [`Sampler::lod`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Lod {
    /// The same filter for every pixel (`true` = bilinear).
    Fixed(bool),
    /// Bilinear or not by whether `|Q|` (scaled) reaches `threshold`.
    ByQ { threshold: i64, magnify: bool, minify: bool },
}

impl Lod {
    /// Whether a pixel with scaled `q` is filtered bilinearly.
    #[inline(always)]
    pub(crate) fn linear(self, q: i64) -> bool {
        match self {
            Self::Fixed(linear) => linear,
            Self::ByQ { threshold, magnify, minify } => {
                if q.saturating_abs() >= threshold {
                    magnify
                } else {
                    minify
                }
            }
        }
    }
}

/// Linear blend of two packed colours: `a + (b - a) × weight / 256`,
/// two channels at a time.
#[inline(always)]
fn mix(a: u32, b: u32, weight: u32) -> u32 {
    const PAIR: u32 = 0x00ff_00ff;
    let keep = 256 - weight;
    let red_blue = (((a & PAIR) * keep + (b & PAIR) * weight) >> 8) & PAIR;
    let green_alpha = (((a >> 8) & PAIR) * keep + ((b >> 8) & PAIR) * weight) & !PAIR;
    red_blue | green_alpha
}

/// Applies a `CLAMP` wrap mode to one coordinate.
#[inline(always)]
fn wrap(coord: i32, size: i32, mode: u64, min: i32, max: i32) -> i32 {
    match mode {
        0 => coord & (size - 1),
        1 => coord.clamp(0, size - 1),
        2 => coord.clamp(min, max.max(min)),
        // Region repeat: MINU is a mask, MAXU a fixed offset.
        _ => (coord & min) | max,
    }
}

/// Expands a stored colour to packed RGBA, taking missing alpha from
/// `TEXA`.
#[inline(always)]
fn expand(colour: u32, format: u8, texa: u64) -> u32 {
    let ta0 = texa as u8;
    let ta1 = (texa >> 32) as u8;
    let aem = texa & (1 << 15) != 0;
    match psm::bits_per_pixel(format) {
        16 => {
            let alpha = if colour & 0x8000 != 0 {
                ta1
            } else if aem && colour & 0x7fff == 0 {
                0
            } else {
                ta0
            };
            ((colour & 0x1f) << 3)
                | ((colour & 0x3e0) << 6)
                | ((colour & 0x7c00) << 9)
                | (u32::from(alpha) << 24)
        }
        24 => {
            let alpha = if aem && colour & 0x00ff_ffff == 0 { 0 } else { ta0 };
            (colour & 0x00ff_ffff) | (u32::from(alpha) << 24)
        }
        _ => colour,
    }
}

/// The texture function: combines texel and vertex colour (`TFX`, `TCC`).
#[inline(always)]
fn function(texel: u32, vertex: u32, tfx: u32, tcc: bool) -> u32 {
    let vertex_alpha = vertex >> 24;
    let modulate =
        |shift: u32| ((((texel >> shift) & 0xff) * ((vertex >> shift) & 0xff)) >> 7).min(255);
    // Modulated colour plus the vertex alpha (HIGHLIGHT and HIGHLIGHT2).
    let highlight = || {
        let channel = |shift: u32| (modulate(shift) + vertex_alpha).min(255) << shift;
        channel(0) | channel(8) | channel(16)
    };
    let (rgb, alpha) = match tfx {
        0 => (modulate(0) | (modulate(8) << 8) | (modulate(16) << 16), modulate(24)),
        1 => (texel & 0x00ff_ffff, texel >> 24),
        2 => (highlight(), ((texel >> 24) + vertex_alpha).min(255)),
        _ => (highlight(), texel >> 24),
    };
    rgb | ((if tcc { alpha } else { vertex_alpha }) << 24)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tex0(psm: u8, tw: u64, th: u64) -> u64 {
        (2 << 14) | (u64::from(psm) << 20) | (tw << 26) | (th << 30)
    }

    #[test]
    fn lod_thresholds_scale_with_q() {
        // MMAG linear, MMIN nearest, L = 0, K = 1.0: |Q| >= 2 magnifies.
        let tex1 = (1 << 5) | (16 << 32);
        let sampler = Sampler::new(TextureState { tex1, ..TextureState::default() });
        let lod = sampler.lod(4.0);
        assert_eq!(lod, Lod::ByQ { threshold: 8, magnify: true, minify: false });
        assert!(lod.linear(8) && lod.linear(-9) && !lod.linear(7));
        assert_eq!(
            [saturate(-1), saturate(1 << 40), saturate(-(1 << 40))],
            [-1, i32::MAX, i32::MIN]
        );
    }

    #[test]
    fn mix_blends_each_channel() {
        assert_eq!(mix(0x1020_3040, 0x5060_7080, 0), 0x1020_3040);
        assert_eq!(mix(0x0000_0000, 0xff80_4020, 128), 0x7f40_2010);
        assert_eq!(mix(0xffff_ffff, 0xffff_ffff, 255), 0xffff_ffff, "no carry between channels");
    }

    #[test]
    fn lod_picks_the_filter_at_the_k_threshold() {
        // MMAG linear, MMIN nearest, L = 0, K = 1.0: LOD = -log2(|Q|) + 1.
        let tex1 = (1 << 5) | (16 << 32);
        let sampler = Sampler::new(TextureState { tex1, ..TextureState::default() });
        assert!(sampler.linear(2.0), "LOD 0 magnifies");
        assert!(sampler.linear(-4.0), "the sign of Q does not matter");
        assert!(!sampler.linear(1.9), "LOD above 0 minifies");
        assert!(!sampler.linear(0.0));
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
        assert_eq!(expand(0x8000 | 0x1f, psm::CT16, texa), 0x9000_00f8, "TA1");
        assert_eq!(expand(0x1f, psm::CT16, texa), 0x4000_00f8, "TA0");
        assert_eq!(expand(0x7fff, psm::CT16, texa), 0x40f8_f8f8, "every channel");
        assert_eq!(expand(0, psm::CT16, texa), 0, "AEM: black is clear");
        assert_eq!(expand(0x1234_5678, psm::CT24, texa), 0x4034_5678);
        assert_eq!(expand(0x1234_5678, psm::CT32, texa), 0x1234_5678);
    }

    #[test]
    fn texture_functions() {
        let rgba = u32::from_le_bytes;
        let texel = rgba([0x80, 0x40, 0xff, 0x80]);
        let vertex = rgba([0x80, 0x80, 0x80, 0x40]);
        assert_eq!(function(texel, vertex, 0, true), rgba([0x80, 0x40, 0xff, 0x40]), "modulate");
        assert_eq!(function(texel, vertex, 0, false) >> 24, 0x40, "vertex alpha");
        assert_eq!(function(texel, vertex, 1, true), texel, "decal");
        assert_eq!(function(texel, vertex, 2, true), rgba([0xc0, 0x80, 0xff, 0xc0]), "highlight");
        assert_eq!(function(texel, vertex, 3, true) >> 24, 0x80, "highlight2 keeps alpha");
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

    /// The CLUT `tex0` loads, worked out a pixel at a time.
    fn reference_load(tex0: Tex0, texclut: u64, memory: &LocalMemory, ram: &mut [u16; 512]) {
        let count = if tex0.eight_bit() { 256 } else { 16 };
        let offset = if tex0.clut_32() { (tex0.csa() & 15) * 16 } else { tex0.csa() * 16 };
        let csm2 = tex0.csm2();
        let width = if csm2 { (texclut & 0x3f) as u32 } else { 1 };
        let buffer = Buffer { base: tex0.cbp(), width, psm: tex0.cpsm() };
        let (cou, cov) = (((texclut >> 6) & 0x3f) as u32 * 16, ((texclut >> 12) & 0x3ff) as u32);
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
                ram[entry] = colour as u16;
                ram[entry + 256] = (colour >> 16) as u16;
            } else {
                ram[(entry & 0x1ff) as usize] = colour as u16;
            }
        }
    }

    #[test]
    fn clut_loads_match_reading_each_pixel() {
        let mut memory = LocalMemory::default();
        let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for word in memory.raw_words_mut() {
            *word = next() as u32;
        }
        for case in 0..2000 {
            let psm = [psm::T8, psm::T4, psm::T8H, psm::T4HL, psm::T4HH][case % 5];
            let cpsm = [psm::CT32, psm::CT16, psm::CT16S, psm::CT24][(case / 5) % 4];
            let bits = next();
            let tex0 = Tex0(
                (u64::from(psm) << 20)
                    | ((bits & 0x3fff) << 37)
                    | (u64::from(cpsm) << 51)
                    | (((bits >> 14) & 1) << 55)
                    | (((bits >> 15) & 0x1f) << 56)
                    | (1 << 61),
            );
            let texclut = next() & 0x3f_ffff;
            let mut clut = Clut::default();
            clut.ram.iter_mut().for_each(|entry| *entry = next() as u16);
            let mut expected = *clut.ram;
            reference_load(tex0, texclut, &memory, &mut expected);
            clut.write_tex0(tex0, texclut, &memory);
            assert!(*clut.ram == expected, "TEX0 {:#x}, TEXCLUT {texclut:#x}", tex0.0);
        }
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
        let texture =
            Texture { words: memory.as_words(), clut: &clut, sampler: &Sampler::new(state) };
        let white = 0x8080_8080;
        assert_eq!(texture.shade::<AnyFormat>(384, 128, false, white), 0xff00_00ff, "nearest");
        assert_eq!(
            texture.shade::<AnyFormat>(896, 128, false, white) & 0xff,
            0xff,
            "repeat across 2 texels"
        );

        let linear = TextureState { tex1: 1 << 5, ..state };
        let texture =
            Texture { words: memory.as_words(), clut: &clut, sampler: &Sampler::new(linear) };
        let red = texture.shade::<AnyFormat>(256, 128, true, white) & 0xff;
        assert!((0x7e..=0x80).contains(&red), "halfway between texels: {red:#x}");

        let mut memory = LocalMemory::default();
        memory.write(Buffer { psm: psm::T4, ..image }, 0, 0, 1, 0);
        memory.write(Buffer { base: 64, width: 1, psm: psm::CT32 }, 1, 0, 0x8012_3456, 0);
        let mut clut = Clut::default();
        let indexed = Tex0(tex0(psm::T4, 2, 2) | (1 << 34) | (1 << 35) | (64 << 37) | (1 << 61));
        clut.write_tex0(indexed, 0, &memory);
        clut.prepare(indexed, 0);
        let state = TextureState { tex0: indexed, ..TextureState::default() };
        let texture =
            Texture { words: memory.as_words(), clut: &clut, sampler: &Sampler::new(state) };
        assert_eq!(texture.shade::<AnyFormat>(0, 0, false, white), 0x8012_3456);
    }
}
