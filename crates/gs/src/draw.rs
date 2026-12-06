//! GS drawing: general-purpose registers, the vertex queue and a reference
//! software rasterizer.
//!
//! Implemented: points, lines, triangles (flat and Gouraud), strips, fans
//! and sprites into PSMCT32/24/16/16S frame buffers, with XYOFFSET, the
//! scissor, FBMSK, texture mapping (see [`crate::texture`]) and the pixel
//! operations of [`crate::pixel`]: fog, alpha and destination alpha tests,
//! depth test, alpha blending and FBA. Not yet: dithering, antialiasing,
//! mipmapping and other frame formats (such draws are counted in
//! [`DrawState::skipped`]).

use crate::memory::{Buffer, HalfRow, LocalMemory, Row, Scanline, WordRow, Words, psm};
use crate::pixel::{self, AlphaFail};
use crate::renderer::{CpuRenderer, Renderer};
use crate::texture::{
    AnyFormat, Clut, Fetch, Format, Indexed8, Lod, Rgba16, Rgba32, Sampler, Tap, Tex0, Texture,
    TextureSetup, TextureState,
};

/// General-purpose register addresses (A+D / REGLIST).
pub mod reg {
    #![allow(missing_docs)]
    pub const PRIM: u8 = 0x00;
    pub const RGBAQ: u8 = 0x01;
    pub const ST: u8 = 0x02;
    pub const UV: u8 = 0x03;
    pub const XYZF2: u8 = 0x04;
    pub const XYZ2: u8 = 0x05;
    pub const TEX0_1: u8 = 0x06;
    pub const TEX0_2: u8 = 0x07;
    pub const CLAMP_1: u8 = 0x08;
    pub const CLAMP_2: u8 = 0x09;
    pub const FOG: u8 = 0x0a;
    pub const XYZF3: u8 = 0x0c;
    pub const XYZ3: u8 = 0x0d;
    pub const TEX1_1: u8 = 0x14;
    pub const TEX1_2: u8 = 0x15;
    pub const TEX2_1: u8 = 0x16;
    pub const TEX2_2: u8 = 0x17;
    pub const XYOFFSET_1: u8 = 0x18;
    pub const XYOFFSET_2: u8 = 0x19;
    pub const PRMODECONT: u8 = 0x1a;
    pub const PRMODE: u8 = 0x1b;
    pub const TEXCLUT: u8 = 0x1c;
    pub const TEXA: u8 = 0x3b;
    pub const FOGCOL: u8 = 0x3d;
    pub const TEXFLUSH: u8 = 0x3f;
    pub const SCISSOR_1: u8 = 0x40;
    pub const SCISSOR_2: u8 = 0x41;
    pub const ALPHA_1: u8 = 0x42;
    pub const ALPHA_2: u8 = 0x43;
    pub const COLCLAMP: u8 = 0x46;
    pub const TEST_1: u8 = 0x47;
    pub const TEST_2: u8 = 0x48;
    pub const PABE: u8 = 0x49;
    pub const FBA_1: u8 = 0x4a;
    pub const FBA_2: u8 = 0x4b;
    pub const FRAME_1: u8 = 0x4c;
    pub const FRAME_2: u8 = 0x4d;
    pub const ZBUF_1: u8 = 0x4e;
    pub const ZBUF_2: u8 = 0x4f;
    pub const BITBLTBUF: u8 = 0x50;
    pub const TRXPOS: u8 = 0x51;
    pub const TRXREG: u8 = 0x52;
    pub const TRXDIR: u8 = 0x53;
    pub const HWREG: u8 = 0x54;
    pub const SIGNAL: u8 = 0x60;
    pub const FINISH: u8 = 0x61;
    pub const LABEL: u8 = 0x62;
}

/// Primitive types (`PRIM.PRIM`).
mod prim {
    pub(super) const POINT: u8 = 0;
    pub(super) const LINE: u8 = 1;
    pub(super) const LINE_STRIP: u8 = 2;
    pub(super) const TRIANGLE: u8 = 3;
    pub(super) const TRIANGLE_STRIP: u8 = 4;
    pub(super) const TRIANGLE_FAN: u8 = 5;
    pub(super) const SPRITE: u8 = 6;
}

/// `PRIM`/`PRMODE` attribute bits.
mod attr {
    pub(super) const IIP: u64 = 1 << 3;
    pub(super) const TME: u64 = 1 << 4;
    pub(super) const FGE: u64 = 1 << 5;
    pub(super) const ABE: u64 = 1 << 6;
    pub(super) const FST: u64 = 1 << 8;
    pub(super) const CTXT: u64 = 1 << 9;
}

/// Indices into [`Vertex::values`], the attributes interpolated across a
/// primitive.
mod value {
    pub(super) const A: usize = 3;
    /// `S`, or `U` in texels with `FST`.
    pub(super) const S: usize = 4;
    /// `T`, or `V` in texels with `FST`.
    pub(super) const T: usize = 5;
    /// `Q` (1 with `FST`).
    pub(super) const Q: usize = 6;
    pub(super) const Z: usize = 7;
    /// Fog coefficient (255 = no fog).
    pub(super) const F: usize = 8;
    pub(super) const COUNT: usize = 9;
}

/// Fraction bits of interpolated attributes.
const FRACTION: u32 = 16;

/// The interpolated attributes, by index into [`Vertex::values`]: R, G,
/// B, A, Z, fog, then the texture coordinates S, T, Q (or U, V).
const FIXED: [usize; 9] = [0, 1, 2, 3, value::Z, value::F, value::S, value::T, value::Q];
/// Positions in [`FIXED`].
const FIXED_Z: usize = 4;
const FIXED_F: usize = 5;
const FIXED_S: usize = 6;
const FIXED_T: usize = 7;
const FIXED_Q: usize = 8;
/// Bits of the largest texture coordinate of a primitive once scaled to
/// an integer (see [`Coordinates`]).
const COORDINATE_BITS: i32 = 30;

/// How a primitive's texture coordinates become integers for its planes.
///
/// `UV` texels are 12.4 fixed point already. `S`, `T` and `Q` are floats
/// with a wide range; for each primitive they are all multiplied by the
/// same power of two, chosen so that the largest is below
/// 2^[`COORDINATE_BITS`], and rounded down. The scale cancels in `S/Q` and
/// `T/Q`, which are then exact integer divisions per pixel.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Coordinates {
    Uv,
    Stq { scale: f64 },
}

impl Coordinates {
    /// The coordinates of a primitive with `vertices`.
    fn of(fst: bool, vertices: &[Vertex]) -> Self {
        if fst {
            return Self::Uv;
        }
        let largest = vertices
            .iter()
            .flat_map(|v| [v.values[value::S], v.values[value::T], v.values[value::Q]])
            .filter(|x| x.is_finite())
            .fold(0.0, |largest: f64, x| largest.max(x.abs()));
        let scale = if largest == 0.0 {
            1.0
        } else {
            // `largest` < 2^exponent (it is a normal f64: it came from f32).
            let exponent = ((largest.to_bits() >> 52) & 0x7ff) as i32 - 1022;
            let biased = (COORDINATE_BITS - exponent + 1023).clamp(1, 2046);
            f64::from_bits((biased as u64) << 52)
        };
        Self::Stq { scale }
    }

    /// `S`, `T` and `Q` of `vertex` as fixed-point integers.
    fn convert(self, vertex: &Vertex) -> [i64; 3] {
        let v = &vertex.values;
        match self {
            // U and V are texels (12.4 / 16); Q is not used.
            Self::Uv => [
                ((v[value::S] * 16.0) as i64) << FRACTION,
                ((v[value::T] * 16.0) as i64) << FRACTION,
                1 << FRACTION,
            ],
            Self::Stq { scale } => [value::S, value::T, value::Q].map(|k| {
                let x = v[k];
                // Exact: a power-of-two scale of an f32 value.
                if x.is_finite() { ((x * scale).floor() as i64) << FRACTION } else { 0 }
            }),
        }
    }
}

/// `floor(a / b)` exactly, for `|a|`, `|b|` below 2^53 (texture
/// coordinates); a zero `b` gives the extreme of `a`'s sign. One `f64`
/// division gets within one of the answer, integer products fix it.
#[inline(always)]
fn floor_quotient(a: i64, b: i64) -> i64 {
    if b == 0 {
        return a.signum().saturating_mul(i64::MAX);
    }
    let (a, b) = if b < 0 { (-a, -b) } else { (a, b) };
    let mut q = (a as f64 / b as f64).floor() as i64;
    if q * b > a {
        q -= 1;
    } else if (q + 1) * b <= a {
        q += 1;
    }
    q
}

/// An attribute over a primitive, in [`FRACTION`]-bit fixed point: at
/// pixel (`x`, `y`) it is `origin + dx·(x − x0) + dy·(y − y0)` for the
/// primitive's reference pixel (`x0`, `y0`), computed with wrapping `i64`
/// arithmetic. The plane is set up once per primitive (with exact `i128`
/// division); per pixel there are only integer additions, so any renderer
/// evaluating it gets the same bits.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Plane {
    origin: i64,
    dx: i64,
    dy: i64,
}

impl Plane {
    /// The value `x` pixels right of and `y` pixels below the reference.
    #[inline(always)]
    fn at(&self, x: i32, y: i32) -> i64 {
        self.origin
            .wrapping_add(self.dx.wrapping_mul(i64::from(x)))
            .wrapping_add(self.dy.wrapping_mul(i64::from(y)))
    }
}

/// `numerator / denominator` rounded down, as `i64` (saturating; only
/// degenerate slivers come near the limits).
///
/// Most operands fit 64 bits, whose division is far cheaper than a
/// 128-bit one (a library call); the result is the same.
#[inline]
fn floor_div(numerator: i128, denominator: i128) -> i64 {
    match (i64::try_from(numerator), i64::try_from(denominator)) {
        // `i64::MIN / -1` is the one quotient of two `i64` that is not one.
        (Ok(n), Ok(d)) if n != i64::MIN => n.div_euclid(d),
        _ => numerator.div_euclid(denominator).clamp(i128::from(i64::MIN), i128::from(i64::MAX))
            as i64,
    }
}

/// The integer part of a fixed-point attribute, clamped to `0..=max`.
#[inline(always)]
fn whole(fixed: i64, max: i64) -> i64 {
    (fixed >> FRACTION).clamp(0, max)
}

/// A vertex in window coordinates (12.4 fixed point) with its attributes.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Vertex {
    x: i32,
    y: i32,
    /// R, G, B, A, S, T, Q, Z and fog.
    values: [f64; value::COUNT],
}

ps2_state::fields!(Vertex { x, y, values });

impl Vertex {
    /// Window X, 12.4 fixed point (the drawing offset already removed).
    pub fn x(&self) -> i32 {
        self.x
    }

    /// Window Y, 12.4 fixed point.
    pub fn y(&self) -> i32 {
        self.y
    }

    /// R, G, B, A, S (or U), T (or V), Q, Z and fog, as the rasterizer
    /// interpolates them.
    pub fn values(&self) -> &[f64; value::COUNT] {
        &self.values
    }

    /// The colour as packed RGBA (red in the low byte).
    fn rgba(&self) -> u32 {
        pack_colour(|k| self.values[k])
    }

    /// The attributes in fixed point ([`FIXED`] order): colours, depth and
    /// fog exactly (they are integers), texture coordinates as `coordinates`
    /// says.
    fn fixed(&self, coordinates: Coordinates) -> [i64; FIXED.len()] {
        let [s, t, q] = coordinates.convert(self);
        let whole = |k: usize| (self.values[k] as i64) << FRACTION;
        [whole(0), whole(1), whole(2), whole(3), whole(value::Z), whole(value::F), s, t, q]
    }

    /// The same vertex with another vertex's colour (flat shading).
    fn with_colour_of(mut self, other: &Vertex) -> Self {
        self.values[..=value::A].copy_from_slice(&other.values[..=value::A]);
        self
    }
}

/// Per-context drawing registers.
#[derive(Debug, Clone, Copy, Default)]
struct Context {
    xyoffset: u64,
    scissor: u64,
    frame: u64,
    tex0: u64,
    tex1: u64,
    clamp: u64,
    test: u64,
    alpha: u64,
    zbuf: u64,
    fba: bool,
}

ps2_state::fields!(Context { xyoffset, scissor, frame, tex0, tex1, clamp, test, alpha, zbuf, fba });

impl Context {
    fn save(&self, w: &mut crate::trace::Writer) {
        let Self { xyoffset, scissor, frame, tex0, tex1, clamp, test, alpha, zbuf, fba } = *self;
        for value in [xyoffset, scissor, frame, tex0, tex1, clamp, test, alpha, zbuf] {
            w.u64(value);
        }
        w.bool(fba);
    }

    fn load(r: &mut crate::trace::Reader) -> Result<Self, String> {
        Ok(Self {
            xyoffset: r.u64()?,
            scissor: r.u64()?,
            frame: r.u64()?,
            tex0: r.u64()?,
            tex1: r.u64()?,
            clamp: r.u64()?,
            test: r.u64()?,
            alpha: r.u64()?,
            zbuf: r.u64()?,
            fba: r.bool()?,
        })
    }

    /// The frame buffer (`FBP` is in 2048-word pages = 32 blocks).
    fn frame_buffer(&self) -> Buffer {
        Buffer {
            base: (self.frame & 0x1ff) as u32 * 32,
            width: ((self.frame >> 16) & 0x3f) as u32,
            psm: ((self.frame >> 24) & 0x3f) as u8,
        }
    }
    fn frame_mask(&self) -> u32 {
        (self.frame >> 32) as u32
    }
    /// The depth buffer: same width as the frame, `PSM` among the Z formats.
    fn depth_buffer(&self) -> Buffer {
        Buffer {
            base: (self.zbuf & 0x1ff) as u32 * 32,
            width: self.frame_buffer().width,
            psm: psm::Z32 | ((self.zbuf >> 24) & 0xf) as u8,
        }
    }
    fn depth_masked(&self) -> bool {
        self.zbuf & (1 << 32) != 0
    }
    /// Inclusive scissor rectangle in pixels: (x0, x1, y0, y1).
    fn scissor(&self) -> (i32, i32, i32, i32) {
        let field = |shift: u32| ((self.scissor >> shift) & 0x7ff) as i32;
        (field(0), field(16), field(32), field(48))
    }
    fn offset(&self) -> (i32, i32) {
        ((self.xyoffset & 0xffff) as i32, ((self.xyoffset >> 32) & 0xffff) as i32)
    }
}

/// GS drawing state.
#[derive(Debug, Clone, Default)]
pub struct DrawState {
    prim: u64,
    prmode: u64,
    prmodecont: u64,
    rgbaq: u64,
    st: u64,
    uv: u64,
    texclut: u64,
    texa: u64,
    /// Fog coefficient of the next vertex (`FOG`, or `XYZF2/3`).
    fog: u8,
    fogcol: u64,
    pabe: bool,
    colclamp: bool,
    contexts: [Context; 2],
    /// Vertices since the last kick (strips/fans keep history).
    queue: Vec<Vertex>,
    /// First vertex of a fan.
    fan_origin: Option<Vertex>,
    /// Draws skipped because they need unimplemented features.
    pub skipped: u64,
    /// Primitives drawn.
    pub drawn: u64,
}

ps2_state::fields!(DrawState {
    prim,
    prmode,
    prmodecont,
    rgbaq,
    st,
    uv,
    texclut,
    texa,
    fog,
    fogcol,
    pabe,
    colclamp,
    contexts,
    queue,
    fan_origin,
    skipped,
    drawn,
});

impl DrawState {
    /// No vertices waiting for the rest of a primitive.
    pub(crate) fn quiet(&self) -> bool {
        self.queue.is_empty() && self.fan_origin.is_none()
    }

    /// Encodes a quiet `DrawState`, with the renderer's `clut` where the
    /// format has always kept it.
    pub(crate) fn save(&self, w: &mut crate::trace::Writer, clut: &Clut) {
        let values = [self.prim, self.prmode, self.prmodecont, self.rgbaq, self.st, self.uv];
        for value in values.into_iter().chain([self.texclut, self.texa, self.fogcol]) {
            w.u64(value);
        }
        w.u8(self.fog);
        w.bool(self.pabe);
        w.bool(self.colclamp);
        for context in &self.contexts {
            context.save(w);
        }
        clut.save(w);
        w.u64(self.skipped);
        w.u64(self.drawn);
    }

    /// Decodes what [`DrawState::save`] wrote, and the CLUT.
    pub(crate) fn load(r: &mut crate::trace::Reader) -> Result<(Self, Clut), String> {
        let mut state = Self {
            prim: r.u64()?,
            prmode: r.u64()?,
            prmodecont: r.u64()?,
            rgbaq: r.u64()?,
            st: r.u64()?,
            uv: r.u64()?,
            texclut: r.u64()?,
            texa: r.u64()?,
            fogcol: r.u64()?,
            ..Self::default()
        };
        state.fog = r.u8()?;
        state.pabe = r.bool()?;
        state.colclamp = r.bool()?;
        state.contexts = [Context::load(r)?, Context::load(r)?];
        let clut = crate::texture::Clut::restore(r)?;
        state.skipped = r.u64()?;
        state.drawn = r.u64()?;
        Ok((state, clut))
    }

    /// Handles a general-purpose register write that affects drawing.
    /// Returns `false` for registers this module does not own.
    pub(crate) fn write(&mut self, register: u8, value: u64, renderer: &mut dyn Renderer) -> bool {
        let context = usize::from(register & 1);
        match register {
            reg::PRIM => {
                self.prim = value & 0x7ff;
                self.queue.clear();
                self.fan_origin = None;
            }
            reg::RGBAQ => self.rgbaq = value,
            reg::ST => self.st = value,
            reg::UV => self.uv = value,
            reg::XYZ2 | reg::XYZF2 => self.vertex(value, register == reg::XYZF2, true, renderer),
            reg::XYZ3 | reg::XYZF3 => self.vertex(value, register == reg::XYZF3, false, renderer),
            reg::TEX0_1 | reg::TEX0_2 => {
                self.contexts[context].tex0 = value;
                renderer.write_tex0(Tex0(value), self.texclut);
            }
            reg::TEX2_1 | reg::TEX2_2 => {
                // TEX2 sits at odd/even like TEX0 but starts at 0x16.
                let context = usize::from(register == reg::TEX2_2);
                let tex0 = &mut self.contexts[context].tex0;
                *tex0 = (*tex0 & !Tex0::TEX2_BITS) | (value & Tex0::TEX2_BITS);
                renderer.write_tex0(Tex0(*tex0), self.texclut);
            }
            reg::CLAMP_1 | reg::CLAMP_2 => self.contexts[context].clamp = value,
            reg::TEX1_1 | reg::TEX1_2 => self.contexts[context].tex1 = value,
            reg::TEXCLUT => self.texclut = value,
            reg::TEXA => self.texa = value,
            reg::FOG => self.fog = (value >> 56) as u8,
            reg::FOGCOL => self.fogcol = value & 0xff_ffff,
            reg::PABE => self.pabe = value & 1 != 0,
            reg::COLCLAMP => self.colclamp = value & 1 != 0,
            reg::ALPHA_1 | reg::ALPHA_2 => self.contexts[context].alpha = value,
            // TEST, FBA and ZBUF sit at odd/even in the opposite sense.
            reg::TEST_1 | reg::TEST_2 => {
                self.contexts[usize::from(register == reg::TEST_2)].test = value;
            }
            reg::FBA_1 | reg::FBA_2 => {
                self.contexts[usize::from(register == reg::FBA_2)].fba = value & 1 != 0;
            }
            reg::ZBUF_1 | reg::ZBUF_2 => self.contexts[context].zbuf = value,
            // There is no texture cache to flush.
            reg::TEXFLUSH => {}
            reg::XYOFFSET_1 | reg::XYOFFSET_2 => self.contexts[context].xyoffset = value,
            reg::PRMODECONT => self.prmodecont = value & 1,
            reg::PRMODE => self.prmode = value & 0x7f8,
            reg::SCISSOR_1 | reg::SCISSOR_2 => self.contexts[context].scissor = value,
            reg::FRAME_1 | reg::FRAME_2 => self.contexts[context].frame = value,
            _ => return false,
        }
        true
    }

    /// Attribute bits in effect (`PRIM` itself, or `PRMODE`).
    fn attributes(&self) -> u64 {
        if self.prmodecont & 1 != 0 { self.prim } else { self.prmode }
    }

    fn context(&self) -> Context {
        self.contexts[usize::from(self.attributes() & attr::CTXT != 0)]
    }

    /// Adds a vertex from `XYZ(F)2/3`; `kick` draws when a primitive is
    /// complete.
    fn vertex(&mut self, value: u64, fog: bool, kick: bool, renderer: &mut dyn Renderer) {
        let (ofx, ofy) = self.context().offset();
        let x = (value & 0xffff) as i32 - ofx;
        let y = ((value >> 16) & 0xffff) as i32 - ofy;
        let z = if fog {
            self.fog = (value >> 56) as u8;
            (value >> 32) & 0xff_ffff
        } else {
            value >> 32
        };
        let c = self.rgbaq;
        let channel = |shift: u32| f64::from((c >> shift) as u8);
        let (s, t, q) = if self.attributes() & attr::FST != 0 {
            let fixed = |shift: u32| f64::from(((self.uv >> shift) & 0x3fff) as u32) / 16.0;
            (fixed(0), fixed(16), 1.0)
        } else {
            let float = |bits: u64| f64::from(f32::from_bits(bits as u32));
            (float(self.st), float(self.st >> 32), float(c >> 32))
        };
        let fog = f64::from(self.fog);
        let values = [channel(0), channel(8), channel(16), channel(24), s, t, q, z as f64, fog];
        let vertex = Vertex { x, y, values };

        let kind = (self.prim & 7) as u8;
        if kind == prim::TRIANGLE_FAN && self.fan_origin.is_none() {
            self.fan_origin = Some(vertex);
            return;
        }
        self.queue.push(vertex);
        let needed = match kind {
            prim::POINT => 1,
            prim::LINE | prim::LINE_STRIP | prim::SPRITE | prim::TRIANGLE_FAN => 2,
            prim::TRIANGLE | prim::TRIANGLE_STRIP => 3,
            _ => {
                // Reserved primitive type: ignored.
                self.queue.clear();
                return;
            }
        };
        if self.queue.len() < needed {
            return;
        }
        if kick {
            let mut vertices = [Vertex::default(); 3];
            let count = match kind {
                prim::TRIANGLE_FAN => {
                    let origin = self.fan_origin.expect("set above");
                    vertices = [origin, self.queue[0], self.queue[1]];
                    3
                }
                _ => {
                    vertices[..needed].copy_from_slice(&self.queue);
                    needed
                }
            };
            self.draw(kind, vertices, count, renderer);
        }
        // Keep history for strips and fans, start over otherwise.
        match kind {
            prim::LINE_STRIP | prim::TRIANGLE_FAN | prim::TRIANGLE_STRIP => {
                self.queue.remove(0);
            }
            _ => self.queue.clear(),
        }
    }

    /// Hands a complete primitive to the renderer.
    fn draw(&mut self, kind: u8, vertices: [Vertex; 3], count: usize, renderer: &mut dyn Renderer) {
        let draw = Draw {
            kind,
            vertices,
            count,
            context: self.context(),
            attributes: self.attributes(),
            texa: self.texa,
            fogcol: self.fogcol,
            pabe: self.pabe,
            colclamp: self.colclamp,
        };
        if renderer.draw(&draw) {
            self.drawn += 1;
        } else {
            self.skipped += 1;
        }
    }
}

/// A complete primitive with every register drawing it reads, as the
/// front end hands it to a [`Renderer`].
#[derive(Debug, Clone, Copy)]
pub struct Draw {
    /// `PRIM` type (`prim::POINT` ... `prim::SPRITE`).
    kind: u8,
    /// The first `count` are the primitive's (a fan's origin first).
    vertices: [Vertex; 3],
    count: usize,
    /// The context `PRIM.CTXT` selects.
    context: Context,
    /// `PRIM` or `PRMODE` attribute bits.
    attributes: u64,
    texa: u64,
    fogcol: u64,
    pabe: bool,
    colclamp: bool,
}

/// The raw registers a primitive is drawn with, as written by the game.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Registers {
    /// `XYOFFSET`.
    pub xyoffset: u64,
    /// `SCISSOR`.
    pub scissor: u64,
    /// `FRAME`.
    pub frame: u64,
    /// `TEX0`.
    pub tex0: u64,
    /// `TEX1`.
    pub tex1: u64,
    /// `CLAMP`.
    pub clamp: u64,
    /// `TEST`.
    pub test: u64,
    /// `ALPHA`.
    pub alpha: u64,
    /// `ZBUF`.
    pub zbuf: u64,
    /// `FBA`.
    pub fba: bool,
    /// `PRIM` or `PRMODE` attribute bits (`TME`, `FST`, `ABE`, ...).
    pub attributes: u64,
    /// `TEXA`.
    pub texa: u64,
    /// `FOGCOL`.
    pub fogcol: u64,
    /// `PABE`.
    pub pabe: bool,
    /// `COLCLAMP`.
    pub colclamp: bool,
}

impl Draw {
    /// `PRIM` type: 0 point, 1 line, 2 line strip, 3 triangle, 4 triangle
    /// strip, 5 triangle fan, 6 sprite.
    pub fn kind(&self) -> u8 {
        self.kind
    }

    /// The primitive's vertices (a fan's origin first).
    pub fn vertices(&self) -> &[Vertex] {
        &self.vertices[..self.count]
    }

    /// Every register the primitive reads.
    pub fn registers(&self) -> Registers {
        let c = &self.context;
        Registers {
            xyoffset: c.xyoffset,
            scissor: c.scissor,
            frame: c.frame,
            tex0: c.tex0,
            tex1: c.tex1,
            clamp: c.clamp,
            test: c.test,
            alpha: c.alpha,
            zbuf: c.zbuf,
            fba: c.fba,
            attributes: self.attributes,
            texa: self.texa,
            fogcol: self.fogcol,
            pabe: self.pabe,
            colclamp: self.colclamp,
        }
    }
}

/// An attribute plane (see [`Plane`]) for renderers that evaluate pixels
/// themselves: at pixel (`x`, `y`) of a primitive whose reference pixel is
/// (`left`, `top`) of [`Primitive::bounds`], the value in 16-bit fixed point
/// is `origin + dx·(x − left) + dy·(y − top)` in wrapping `i64` arithmetic.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PlaneSetup {
    /// Value at the reference pixel.
    pub origin: i64,
    /// Change per pixel to the right.
    pub dx: i64,
    /// Change per pixel down.
    pub dy: i64,
}

impl From<Plane> for PlaneSetup {
    fn from(plane: Plane) -> Self {
        Self { origin: plane.origin, dx: plane.dx, dy: plane.dy }
    }
}

/// A triangle edge in the form the pixel test needs: the edge value
/// `w = start + step_x·(x − left) + step_y·(y − top)` is positive inside;
/// zero counts as inside only when `top_left`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EdgeSetup {
    /// Edge value at the reference pixel.
    pub start: i64,
    /// Change per pixel to the right.
    pub step_x: i64,
    /// Change per pixel down.
    pub step_y: i64,
    /// Pixels exactly on the edge are inside.
    pub top_left: bool,
}

/// The tests and blending a pixel goes through, decoded from the registers
/// (see [`Primitive`]).
#[derive(Debug, Clone, Copy)]
pub struct PixelOps {
    /// The frame buffer.
    pub frame: Buffer,
    /// The depth buffer (only used with `depth`).
    pub depth_buffer: Buffer,
    /// `FBMSK`: frame bits left unchanged.
    pub frame_mask: u32,
    /// The alpha test, when `TEST.ATE` is set: (`ATST`, `AREF`, `AFAIL`).
    pub alpha_test: Option<(u8, u8, u8)>,
    /// `DATE`: the stored alpha bit pixels must match (`DATM`).
    pub destination_alpha: Option<bool>,
    /// The depth test, when `TEST.ZTE` is set: (largest depth, `ZTST`,
    /// writes enabled).
    pub depth: Option<(u32, u8, bool)>,
    /// `ALPHA`.
    pub alpha: u64,
    /// `FBA`.
    pub fba: bool,
    /// `FOGCOL` when fogging.
    pub fogcol: Option<u64>,
    /// Alpha blending (`ABE`).
    pub blend: bool,
    /// `PABE`.
    pub pabe: bool,
    /// `COLCLAMP`.
    pub colclamp: bool,
}

/// A line, set up as the CPU's DDA walks it: step `k` of `steps` is at
/// `start + floor(delta·k / steps)` (12.4 positions, `k` from 0, once when
/// `steps` is 0) and plots the pixel `(x + 8) >> 4` of it, with the
/// [`Primitive::planes`] values `origin + floor(dx·k / steps)`. Two steps may
/// plot the same pixel; the second then blends over the first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LineSetup {
    /// 12.4 position of the first step.
    pub start: (i32, i32),
    /// 12.4 distance from the first to the last point.
    pub delta: (i32, i32),
    /// Steps (pixels along the major axis, rounded up).
    pub steps: i32,
}

/// A triangle or sprite set up so that every pixel can be
/// evaluated on its own: coverage from [`Primitive::edges`] (or the bounds
/// alone for a sprite), attributes from planes — the same integer
/// arithmetic as the CPU rasterizer, so any renderer following it writes
/// the same pixels.
#[derive(Debug, Clone, Copy)]
pub struct Primitive {
    /// Pixels to visit, inclusive and inside the scissor: left, top, right,
    /// bottom.
    pub bounds: [i32; 4],
    /// The three edges of a triangle; `None` for a sprite or point, which
    /// covers its whole bounds, and for a line.
    pub edges: Option<[EdgeSetup; 3]>,
    /// The walk of a line.
    pub line: Option<LineSetup>,
    /// R, G, B, A, Z, fog coefficient, then S, T and Q (or U and V, in
    /// 12.4 texels shifted to 16 fraction bits, with `Q` unused).
    pub planes: [PlaneSetup; 9],
    /// The texture, if the primitive is textured.
    pub texture: Option<TextureSetup>,
    /// For an indexed texture, the `TEX0` and `TEXA` its palette is
    /// expanded for (see `CpuRenderer::palette`).
    pub palette: Option<(Tex0, u64)>,
    /// What happens to each pixel.
    pub ops: PixelOps,
}

/// What [`Draw::setup`] makes of a primitive.
// Returned once per primitive and matched at once: boxing the large
// variant would cost a heap allocation per primitive instead.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone)]
pub enum Setup {
    /// It draws no pixels.
    Nothing,
    /// It needs something not emulated at all (the frame format).
    Unsupported,
    /// Pixels to evaluate.
    Primitive(Primitive),
}

impl Draw {
    /// Sets the primitive up for per-pixel evaluation, doing the work the
    /// CPU rasterizer does once per primitive: the edge and attribute
    /// planes with exact division, the scissor clipping and the decoded
    /// pixel operations.
    pub fn setup(&self) -> Setup {
        let Draw { kind, vertices, count, context, attributes, .. } = *self;
        if !matches!(context.frame_buffer().psm, psm::CT32 | psm::CT24 | psm::CT16 | psm::CT16S)
            || kind > prim::SPRITE
        {
            return Setup::Unsupported;
        }
        let vertices = &vertices[..count];
        let settings = Settings {
            fst: attributes & attr::FST != 0,
            fogcol: (attributes & attr::FGE != 0).then_some(self.fogcol),
            blend: attributes & attr::ABE != 0,
            pabe: self.pabe,
            colclamp: self.colclamp,
        };
        let ops = Ops::new(context, settings);
        let (sx0, sx1, sy0, sy1) = context.scissor();
        let sampler = (attributes & attr::TME != 0).then(|| {
            Sampler::new(TextureState {
                tex0: Tex0(context.tex0),
                tex1: context.tex1,
                clamp: context.clamp,
                texa: self.texa,
            })
        });
        let tex0 = Tex0(context.tex0);
        let palette = (sampler.is_some() && tex0.indexed()).then_some((tex0, self.texa));
        // The texture setup for vertices whose coordinates scale together.
        // The texture setup of primitive `p`, whose vertices' coordinates
        // scale together as `coordinates`.
        let texture = |p: &Primitive, coordinates: Coordinates, vertices: &[Vertex]| {
            sampler.map(|sampler| {
                let lod = match coordinates {
                    Coordinates::Uv => Lod::Fixed(sampler.linear(1.0)),
                    Coordinates::Stq { scale } => sampler.lod(scale),
                };
                // Coordinates with 8 fraction bits each axis reaches: exactly
                // from the planes for `UV`; from the vertices with two texels
                // of margin for `STQ` (float bounds of an integer division).
                let texels = match coordinates {
                    Coordinates::Uv => Some(uv_texels(p, lod == Lod::Fixed(true))),
                    Coordinates::Stq { .. } => {
                        let extent = texel_range(false, vertices, sampler.size());
                        let fixed = |(lo, hi): (f64, f64)| {
                            (
                                ((lo - 2.0) * 256.0).floor() as i64,
                                ((hi + 2.0) * 256.0).floor() as i64,
                            )
                        };
                        extent.map(|e| e.map(|range| tap_texels(fixed(range), true)))
                    }
                };
                let region = sampler.region(texels);
                sampler.setup(settings.fst, lod, region)
            })
        };
        let pixel_ops = PixelOps {
            frame: ops.frame,
            depth_buffer: ops.depth_buffer,
            frame_mask: ops.frame_mask,
            alpha_test: ops.alpha_test.map(|test| {
                let fail = match test.fail {
                    AlphaFail::Keep => 0,
                    AlphaFail::FrameOnly => 1,
                    AlphaFail::DepthOnly => 2,
                    AlphaFail::RgbOnly => 3,
                };
                (test.method as u8, test.reference, fail)
            }),
            destination_alpha: ops.destination_alpha,
            depth: ops.depth.map(|depth| (depth.max as u32, depth.method as u8, depth.write)),
            alpha: ops.alpha,
            fba: ops.fba,
            fogcol: ops.fogcol,
            blend: ops.blend,
            pabe: ops.pabe,
            colclamp: ops.colclamp,
        };
        // Flat shading takes the colour of the last vertex.
        let last = vertices[vertices.len() - 1];
        let flat = |v: Vertex| {
            if attributes & attr::IIP != 0 { v } else { v.with_colour_of(&last) }
        };
        if kind == prim::POINT {
            let v = vertices[0];
            let (x, y) = (round(v.x), round(v.y));
            if x < sx0 || x > sx1 || y < sy0 || y > sy1 {
                return Setup::Nothing;
            }
            let coordinates = Coordinates::of(settings.fst, &[v]);
            let fixed = v.fixed(coordinates);
            let mut primitive = Primitive {
                bounds: [x, y, x, y],
                edges: None,
                line: None,
                planes: std::array::from_fn(|k| PlaneSetup { origin: fixed[k], dx: 0, dy: 0 }),
                texture: None,
                palette,
                ops: pixel_ops,
            };
            primitive.texture = texture(&primitive, coordinates, &[v]);
            return Setup::Primitive(primitive);
        }
        if matches!(kind, prim::LINE | prim::LINE_STRIP) {
            let (a, b) = (flat(vertices[0]), flat(vertices[1]));
            let (dx, dy) = (b.x - a.x, b.y - a.y);
            let steps = (dx.abs().max(dy.abs()) + 15) / 16;
            let left = round(a.x.min(b.x)).max(sx0);
            let right = round(a.x.max(b.x)).min(sx1);
            let top = round(a.y.min(b.y)).max(sy0);
            let bottom = round(a.y.max(b.y)).min(sy1);
            if left > right || top > bottom {
                return Setup::Nothing;
            }
            let coordinates = Coordinates::of(settings.fst, &[a, b]);
            let (from, to) = (a.fixed(coordinates), b.fixed(coordinates));
            let mut primitive = Primitive {
                bounds: [left, top, right, bottom],
                edges: None,
                line: Some(LineSetup { start: (a.x, a.y), delta: (dx, dy), steps }),
                planes: std::array::from_fn(|k| PlaneSetup {
                    origin: from[k],
                    dx: to[k] - from[k],
                    dy: 0,
                }),
                texture: None,
                palette,
                ops: pixel_ops,
            };
            primitive.texture = texture(&primitive, coordinates, &[a, b]);
            return Setup::Primitive(primitive);
        }
        if kind == prim::SPRITE {
            let (a, b) = (vertices[0], vertices[1]);
            let (x0, x1) = (a.x.min(b.x), a.x.max(b.x));
            let (y0, y1) = (a.y.min(b.y), a.y.max(b.y));
            let (left, right) = (ceil(x0).max(sx0), ceil(x1).min(sx1 + 1) - 1);
            let (top, bottom) = (ceil(y0).max(sy0), ceil(y1).min(sy1 + 1) - 1);
            if left > right || top > bottom {
                return Setup::Nothing;
            }
            // The second vertex's colour, depth and fog, everywhere. Only its
            // Q is valid and it divides both corners' coordinates.
            let mut a = a;
            a.values[value::Q] = b.values[value::Q];
            let coordinates = Coordinates::of(settings.fst, &[a, b]);
            let (from, to) = (a.fixed(coordinates), b.fixed(coordinates));
            let mut planes: [PlaneSetup; 9] =
                std::array::from_fn(|k| PlaneSetup { origin: to[k], dx: 0, dy: 0 });
            // S (or U) changes along a line and T (or V) from line to line.
            let s = ramp(from[FIXED_S], to[FIXED_S], a.x, b.x, left);
            let t = ramp(from[FIXED_T], to[FIXED_T], a.y, b.y, top);
            planes[FIXED_S] = PlaneSetup { origin: s.origin, dx: s.dx, dy: 0 };
            planes[FIXED_T] = PlaneSetup { origin: t.origin, dx: 0, dy: t.dx };
            let mut primitive = Primitive {
                bounds: [left, top, right, bottom],
                edges: None,
                line: None,
                planes,
                texture: None,
                palette,
                ops: pixel_ops,
            };
            primitive.texture = texture(&primitive, coordinates, &[a, b]);
            return Setup::Primitive(primitive);
        }
        let (a, b, c) = (flat(vertices[0]), flat(vertices[1]), flat(vertices[2]));
        let area = edge(a, b, c.x, c.y);
        if area == 0 {
            return Setup::Nothing;
        }
        // Counter-clockwise, as `Target::triangle` does.
        let (b, c, area) = if area < 0 { (c, b, -area) } else { (b, c, area) };
        let (x0, x1) = (a.x.min(b.x).min(c.x), a.x.max(b.x).max(c.x));
        let (y0, y1) = (a.y.min(b.y).min(c.y), a.y.max(b.y).max(c.y));
        let (left, right) = (ceil(x0).max(sx0), (ceil(x1) - 1).min(sx1));
        let (top, bottom) = (ceil(y0).max(sy0), (ceil(y1) - 1).min(sy1));
        if left > right || top > bottom {
            return Setup::Nothing;
        }
        let edges = [Edge::new(b, c), Edge::new(c, a), Edge::new(a, b)].map(|e| EdgeSetup {
            start: e.at(left * 16, top * 16),
            step_x: e.step_x,
            step_y: e.step_y,
            top_left: e.top_left,
        });
        let coordinates = Coordinates::of(settings.fst, &[a, b, c]);
        let all = planes(a, b, c, area, left, top, coordinates);
        let mut primitive = Primitive {
            bounds: [left, top, right, bottom],
            edges: Some(edges),
            line: None,
            planes: all.map(Into::into),
            texture: None,
            palette,
            ops: pixel_ops,
        };
        primitive.texture = texture(&primitive, coordinates, &[a, b, c]);
        Setup::Primitive(primitive)
    }
}

/// The texels the taps of coordinates `lo..=hi` (8 fraction bits) fetch,
/// with the bilinear neighbour if `linear`.
fn tap_texels((lo, hi): (i64, i64), linear: bool) -> (i64, i64) {
    if linear {
        (lo.saturating_sub(128) >> 8, (hi.saturating_sub(128) >> 8) + 1)
    } else {
        (lo >> 8, hi >> 8)
    }
}

/// The texels a `UV`-textured primitive fetches on each axis, before
/// wrapping.
fn uv_texels(p: &Primitive, linear: bool) -> [(i64, i64); 2] {
    uv_extent(p).map(|range| tap_texels(range, linear))
}

impl Primitive {
    /// The rows `top..=bottom` of the primitive (inside its bounds) as a
    /// primitive of its own that draws exactly those pixels the same way:
    /// the planes and edges are moved to the new reference pixel with the
    /// same wrapping arithmetic, and a `UV` texture's region narrows to
    /// what those rows read. `None` for a line, whose steps are not rows.
    pub fn rows(&self, top: i32, bottom: i32) -> Option<Primitive> {
        if self.line.is_some() {
            return None;
        }
        let [left, old_top, right, old_bottom] = self.bounds;
        assert!(old_top <= top && top <= bottom && bottom <= old_bottom, "rows inside the bounds");
        let down = i64::from(top - old_top);
        let mut p = *self;
        p.bounds = [left, top, right, bottom];
        for plane in &mut p.planes {
            plane.origin = plane.origin.wrapping_add(plane.dy.wrapping_mul(down));
        }
        if let Some(edges) = &mut p.edges {
            for edge in edges {
                edge.start = edge.start.wrapping_add(edge.step_y.wrapping_mul(down));
            }
        }
        if let Some(mut texture) = p.texture
            && texture.fst
        {
            let linear = texture.filter == crate::texture::FilterSetup::Fixed(true);
            texture.region = texture.wrap_texels(Some(uv_texels(&p, linear)));
            p.texture = Some(texture);
        }
        Some(p)
    }
}

/// The `UV` coordinates (with 8 fraction bits) primitive `p` reaches on
/// each axis: its S and T planes are affine over its bounds, so the extremes
/// are at the corners (for a line, at its two ends).
fn uv_extent(p: &Primitive) -> [(i64, i64); 2] {
    let [left, top, right, bottom] = p.bounds;
    let (w, h) = (i64::from(right - left), i64::from(bottom - top));
    let extent = |plane: PlaneSetup| {
        let values: [i64; 4] = if p.line.is_some() {
            [plane.origin, plane.origin.wrapping_add(plane.dx), plane.origin, plane.origin]
        } else {
            let at = |x: i64, y: i64| {
                plane
                    .origin
                    .wrapping_add(plane.dx.wrapping_mul(x))
                    .wrapping_add(plane.dy.wrapping_mul(y))
            };
            [at(0, 0), at(w, 0), at(0, h), at(w, h)]
        };
        // 12.4 texels with 16 fraction bits to 8 fraction bits.
        let values = values.map(|v| v >> 12);
        (*values.iter().min().expect("four"), *values.iter().max().expect("four"))
    };
    [extent(p.planes[FIXED_S]), extent(p.planes[FIXED_T])]
}

/// The range of texel coordinates (U and V, divided by `Q` and scaled by
/// the texture `size` for `STQ`) over `vertices`, or `None` where the
/// division can go anywhere (a `Q` that is zero, changes sign or is not
/// finite). Between the vertices `S/Q` stays inside this range because
/// `S`, `T` and `Q` are interpolated linearly and `Q` keeps its sign.
fn texel_range(fst: bool, vertices: &[Vertex], size: (i64, i64)) -> Option<[(f64, f64); 2]> {
    let mut range = [(f64::INFINITY, f64::NEG_INFINITY); 2];
    let (mut positive, mut negative) = (false, false);
    for v in vertices {
        let (u, w) = if fst {
            (v.values[value::S], v.values[value::T])
        } else {
            let q = v.values[value::Q];
            if !q.is_finite() || q == 0.0 {
                return None;
            }
            (positive, negative) = (positive || q > 0.0, negative || q < 0.0);
            let (w, h) = (size.0 as f64, size.1 as f64);
            (v.values[value::S] / q * w, v.values[value::T] / q * h)
        };
        if !u.is_finite() || !w.is_finite() {
            return None;
        }
        range[0] = (range[0].0.min(u), range[0].1.max(u));
        range[1] = (range[1].0.min(w), range[1].1.max(w));
    }
    (!(positive && negative)).then_some(range)
}

/// Draws `draw` into `renderer`'s local memory. Returns `false` if the
/// primitive needs something not emulated yet.
pub(crate) fn rasterize(renderer: &mut CpuRenderer, draw: &Draw) -> bool {
    let Draw { kind, vertices, count, context, attributes, texa, .. } = *draw;
    if !matches!(context.frame_buffer().psm, psm::CT32 | psm::CT24 | psm::CT16 | psm::CT16S) {
        return false;
    }
    let vertices = &vertices[..count];
    let texture = (attributes & attr::TME != 0).then(|| {
        renderer.clut.prepare(Tex0(context.tex0), texa);
        Sampler::new(TextureState {
            tex0: Tex0(context.tex0),
            tex1: context.tex1,
            clamp: context.clamp,
            texa,
        })
    });
    let settings = Settings {
        fst: attributes & attr::FST != 0,
        fogcol: (attributes & attr::FGE != 0).then_some(draw.fogcol),
        blend: attributes & attr::ABE != 0,
        pabe: draw.pabe,
        colclamp: draw.colclamp,
    };
    let CpuRenderer { memory, clut, taps, .. } = renderer;
    let mut target = Target::new(memory, clut, context, texture, settings, taps);
    // Flat shading takes the colour of the last vertex.
    let last = vertices[vertices.len() - 1];
    let flat = |v: Vertex| {
        if attributes & attr::IIP != 0 { v } else { v.with_colour_of(&last) }
    };
    match kind {
        prim::POINT => target.point(vertices[0]),
        prim::LINE | prim::LINE_STRIP => target.line(flat(vertices[0]), flat(vertices[1])),
        prim::SPRITE => target.sprite(vertices[0], vertices[1]),
        _ => target.triangle(flat(vertices[0]), flat(vertices[1]), flat(vertices[2])),
    }
    true
}

/// The depth test of a primitive with `TEST.ZTE` set.
#[derive(Debug, Clone, Copy)]
struct Depth {
    /// Largest storable depth; interpolated Z is clamped to it.
    max: i64,
    /// `TEST.ZTST`.
    method: u64,
    /// Depth writes enabled (`ZBUF.ZMSK` clear).
    write: bool,
}

/// The alpha test of a primitive with `TEST.ATE` set.
#[derive(Debug, Clone, Copy)]
struct AlphaTest {
    method: u64,
    reference: u8,
    fail: AlphaFail,
}

/// Drawing state that comes from `PRIM`/`PRMODE` and the registers shared
/// by both contexts.
#[derive(Debug, Clone, Copy)]
struct Settings {
    /// Texture coordinates are `UV` texels rather than `STQ`.
    fst: bool,
    /// `FOGCOL` when fogging (`FGE`).
    fogcol: Option<u64>,
    /// Alpha blending enabled (`ABE`).
    blend: bool,
    /// `PABE`: blend only pixels whose source alpha has bit 7 set.
    pabe: bool,
    /// `COLCLAMP`: clamp blended colours rather than wrap them.
    colclamp: bool,
}

/// The `MODE` parameter of the pixel loops: which operations a shaded
/// pixel goes through, fixed at compile time.
///
/// Deciding these per pixel from [`Ops`] costs about 8 ns a pixel; a loop
/// compiled for one combination writes a pixel in under 1 ns. The loops
/// are therefore instantiated once per combination of the four common
/// operations, plus [`mode::GENERAL`] for everything else.
mod mode {
    /// Compare with the stored depth (`GEQUAL` or `GREATER`).
    pub(super) const DEPTH_TEST: u8 = 1;
    /// Store the depth.
    pub(super) const DEPTH_WRITE: u8 = 2;
    /// Blend with the stored colour.
    pub(super) const BLEND: u8 = 4;
    /// Drop pixels that fail the alpha test (`AFAIL` = `KEEP`).
    pub(super) const ALPHA_TEST: u8 = 8;
    /// Every operation, decided per pixel.
    pub(super) const GENERAL: u8 = 16;
}

/// Calls pixel loop `$function` instantiated for the scanline types and
/// operations `$ops` needs.
macro_rules! dispatch {
    ($ops:expr, $function:ident[$fetch:ty]($($argument:expr),* $(,)?)) => {
        match $ops.rows {
            Rows::Words => {
                dispatch_mode!($ops.mode, WordRow, WordRow, $function[$fetch]($($argument),*))
            }
            Rows::HalfDepth => {
                dispatch_mode!($ops.mode, WordRow, HalfRow, $function[$fetch]($($argument),*))
            }
            Rows::Any => $function::<Row, Row, { mode::GENERAL }, $fetch>($($argument),*),
        }
    };
    ($ops:expr, $function:ident($($argument:expr),* $(,)?)) => {
        match $ops.rows {
            Rows::Words => {
                dispatch_mode!($ops.mode, WordRow, WordRow, $function($($argument),*))
            }
            Rows::HalfDepth => {
                dispatch_mode!($ops.mode, WordRow, HalfRow, $function($($argument),*))
            }
            Rows::Any => $function::<Row, Row, { mode::GENERAL }>($($argument),*),
        }
    };
}

/// [`dispatch`] for frame lines `$frame` and depth lines `$depth`: one
/// instance per combination of the [`mode`] bits.
macro_rules! dispatch_mode {
    ($mode:expr, $frame:ty, $depth:ty, $function:ident[$fetch:ty]($($argument:expr),*)) => {
        match $mode {
            0 => $function::<$frame, $depth, 0, $fetch>($($argument),*),
            1 => $function::<$frame, $depth, 1, $fetch>($($argument),*),
            2 => $function::<$frame, $depth, 2, $fetch>($($argument),*),
            3 => $function::<$frame, $depth, 3, $fetch>($($argument),*),
            4 => $function::<$frame, $depth, 4, $fetch>($($argument),*),
            5 => $function::<$frame, $depth, 5, $fetch>($($argument),*),
            6 => $function::<$frame, $depth, 6, $fetch>($($argument),*),
            7 => $function::<$frame, $depth, 7, $fetch>($($argument),*),
            8 => $function::<$frame, $depth, 8, $fetch>($($argument),*),
            9 => $function::<$frame, $depth, 9, $fetch>($($argument),*),
            10 => $function::<$frame, $depth, 10, $fetch>($($argument),*),
            11 => $function::<$frame, $depth, 11, $fetch>($($argument),*),
            12 => $function::<$frame, $depth, 12, $fetch>($($argument),*),
            13 => $function::<$frame, $depth, 13, $fetch>($($argument),*),
            14 => $function::<$frame, $depth, 14, $fetch>($($argument),*),
            15 => $function::<$frame, $depth, 15, $fetch>($($argument),*),
            _ => $function::<$frame, $depth, { mode::GENERAL }, $fetch>($($argument),*),
        }
    };
    ($mode:expr, $frame:ty, $depth:ty, $function:ident($($argument:expr),*)) => {
        match $mode {
            0 => $function::<$frame, $depth, 0>($($argument),*),
            1 => $function::<$frame, $depth, 1>($($argument),*),
            2 => $function::<$frame, $depth, 2>($($argument),*),
            3 => $function::<$frame, $depth, 3>($($argument),*),
            4 => $function::<$frame, $depth, 4>($($argument),*),
            5 => $function::<$frame, $depth, 5>($($argument),*),
            6 => $function::<$frame, $depth, 6>($($argument),*),
            7 => $function::<$frame, $depth, 7>($($argument),*),
            8 => $function::<$frame, $depth, 8>($($argument),*),
            9 => $function::<$frame, $depth, 9>($($argument),*),
            10 => $function::<$frame, $depth, 10>($($argument),*),
            11 => $function::<$frame, $depth, 11>($($argument),*),
            12 => $function::<$frame, $depth, 12>($($argument),*),
            13 => $function::<$frame, $depth, 13>($($argument),*),
            14 => $function::<$frame, $depth, 14>($($argument),*),
            15 => $function::<$frame, $depth, 15>($($argument),*),
            _ => $function::<$frame, $depth, { mode::GENERAL }>($($argument),*),
        }
    };
}

/// The scanline types a primitive's pixel loops are compiled for: the
/// storage layouts of its frame and depth buffers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Rows {
    /// Both store one pixel per word.
    Words,
    /// A one-pixel-per-word frame with a 16-bit depth buffer.
    HalfDepth,
    /// Any formats, through the general [`Row`].
    Any,
}

impl Rows {
    fn of(frame: u8, depth: u8) -> Self {
        match (WordRow::supports(frame), WordRow::supports(depth), HalfRow::supports(depth)) {
            (true, true, _) => Self::Words,
            (true, _, true) => Self::HalfDepth,
            _ => Self::Any,
        }
    }
}

/// What happens to a shaded pixel, decoded once per primitive: fog, the
/// tests, blending and the frame format.
#[derive(Debug, Clone, Copy)]
struct Ops {
    frame: Buffer,
    /// The depth buffer (unused unless depth testing is on).
    depth_buffer: Buffer,
    /// The frame holds 16-bit colours.
    sixteen: bool,
    /// `FBMSK`: frame bits left unchanged.
    frame_mask: u32,
    alpha_test: Option<AlphaTest>,
    /// `DATE`: the stored alpha bit pixels must match (`DATM`).
    destination_alpha: Option<bool>,
    /// Depth test and write, when `ZTE` is set. `ZTE` = 0 is prohibited;
    /// like PCSX2, it disables both.
    depth: Option<Depth>,
    /// The depth test is `GREATER` rather than `GEQUAL`.
    depth_greater: bool,
    /// `ALPHA`: the blend equation.
    alpha: u64,
    /// `FBA`: force bit 7 of the written alpha.
    fba: bool,
    /// `FOGCOL` when fogging (`FGE`).
    fogcol: Option<u64>,
    /// Alpha blending enabled (`ABE`).
    blend: bool,
    /// `PABE`: blend only pixels whose source alpha has bit 7 set.
    pabe: bool,
    /// `COLCLAMP`: clamp blended colours rather than wrap them.
    colclamp: bool,
    /// The [`mode`] bits of the pixel loop to run.
    mode: u8,
    /// How the frame and depth buffers are accessed.
    rows: Rows,
}

/// The frame and depth buffer lines a pixel loop is writing to.
#[derive(Debug, Clone, Copy)]
struct Lines<F, D> {
    frame: F,
    /// Only read or written when depth testing is on.
    depth: D,
}

impl Ops {
    fn new(context: Context, settings: Settings) -> Self {
        let test = context.test;
        let frame = context.frame_buffer();
        let depth_buffer = context.depth_buffer();
        let depth = (test & (1 << 16) != 0).then(|| {
            let max = match psm::bits_per_pixel(depth_buffer.psm) {
                32 => i64::from(u32::MAX),
                24 => 0xff_ffff,
                _ => 0xffff,
            };
            Depth { max, method: (test >> 17) & 3, write: !context.depth_masked() }
        });
        let mut ops = Self {
            frame,
            depth_buffer,
            sixteen: psm::bits_per_pixel(frame.psm) == 16,
            frame_mask: context.frame_mask(),
            alpha_test: (test & 1 != 0).then(|| AlphaTest {
                method: test >> 1,
                reference: (test >> 4) as u8,
                fail: AlphaFail::from_test(test),
            }),
            // CT24 frames have no alpha bit to test.
            destination_alpha: (test & (1 << 14) != 0 && frame.psm != psm::CT24)
                .then_some(test & (1 << 15) != 0),
            depth,
            depth_greater: depth.is_some_and(|depth| depth.method == 3),
            alpha: context.alpha,
            fba: context.fba,
            fogcol: settings.fogcol,
            blend: settings.blend,
            pabe: settings.pabe,
            colclamp: settings.colclamp,
            mode: mode::GENERAL,
            rows: Rows::of(frame.psm, depth_buffer.psm),
        };
        #[cfg(test)]
        if tests::FORCE_GENERAL.get() {
            ops.rows = Rows::Any;
        }
        ops.mode = ops.select_mode();
        ops
    }

    /// The [`mode`] bits for these operations: the specialised loops cover
    /// an alpha test that drops pixels, an optional `GEQUAL`/`GREATER`
    /// depth test, depth writes and
    /// blending into a frame of whole-word pixels, with a depth buffer of
    /// whole-word or 16-bit pixels.
    fn select_mode(&self) -> u8 {
        // A failed alpha test that only drops the pixel has a loop; the
        // other `AFAIL` actions write part of it and stay general.
        let alpha_test = match self.alpha_test {
            None => Some(0),
            Some(test) if test.fail == AlphaFail::Keep => Some(mode::ALPHA_TEST),
            Some(_) => None,
        };
        let plain = alpha_test.is_some()
            && self.destination_alpha.is_none()
            && !self.fba
            && self.frame_mask == 0
            && !(self.blend && self.pabe);
        let depth = match self.depth {
            None => Some(0),
            Some(depth) => {
                let write = if depth.write { mode::DEPTH_WRITE } else { 0 };
                match depth.method {
                    1 => Some(write),
                    2 | 3 => Some(mode::DEPTH_TEST | write),
                    // NEVER draws nothing; not worth a loop of its own.
                    _ => None,
                }
            }
        };
        match depth {
            Some(depth) if plain && self.rows != Rows::Any => {
                depth | alpha_test.unwrap_or(0) | if self.blend { mode::BLEND } else { 0 }
            }
            _ => mode::GENERAL,
        }
    }

    /// The buffer lines of scanline `y`.
    #[inline(always)]
    fn lines<F: Scanline, D: Scanline>(&self, y: i32) -> Lines<F, D> {
        Lines { frame: F::new(self.frame, y as u32), depth: D::new(self.depth_buffer, y as u32) }
    }

    /// Applies fog with coefficient `f`, if fogging is on.
    #[inline(always)]
    fn fogged(&self, rgba: u32, f: u8) -> u32 {
        match self.fogcol {
            Some(fogcol) => pixel::fog(rgba, f, fogcol),
            None => rgba,
        }
    }

    /// An interpolated Z as stored in the depth buffer (0 without one).
    #[inline(always)]
    fn depth_value(&self, z: i64) -> u32 {
        match self.depth {
            Some(depth) => whole(z, depth.max) as u32,
            None => 0,
        }
    }

    /// Whether depth `z` at pixel `x` fails the depth test (`GEQUAL` or
    /// `GREATER` against the stored depth).
    #[inline(always)]
    fn depth_fails<F: Scanline, D: Scanline>(
        &self,
        words: &Words,
        lines: &Lines<F, D>,
        x: u32,
        z: u32,
    ) -> bool {
        let stored = lines.depth.read(words, x);
        z < stored || (self.depth_greater && z == stored)
    }

    /// Runs the per-pixel operations selected by `MODE` on shaded pixel
    /// `x` of `lines` (inside the scissor) and writes it. `colour` is
    /// packed RGBA; `z` comes from [`Ops::depth_value`].
    #[inline(always)]
    fn write<F: Scanline, D: Scanline, const MODE: u8>(
        &self,
        words: &mut Words,
        lines: &Lines<F, D>,
        x: u32,
        mut colour: u32,
        z: u32,
    ) {
        if MODE & mode::GENERAL != 0 {
            return self.write_general(words, lines, x, colour, z);
        }
        if MODE & mode::ALPHA_TEST != 0
            && let Some(test) = self.alpha_test
            && !pixel::alpha_test(test.method, (colour >> 24) as u8, test.reference)
        {
            return;
        }
        if MODE & mode::DEPTH_TEST != 0 && self.depth_fails(words, lines, x, z) {
            return;
        }
        if MODE & mode::DEPTH_WRITE != 0 {
            lines.depth.write(words, x, z, 0);
        }
        if MODE & mode::BLEND != 0 {
            let destination = expand_frame(lines.frame.read(words, x), self.frame.psm);
            colour = pixel::blend(colour, destination, self.alpha, self.colclamp);
        }
        lines.frame.write(words, x, colour, 0);
    }

    /// Every per-pixel operation in hardware order: alpha test,
    /// destination alpha test, depth test, alpha blending and `FBA`.
    #[inline(always)]
    fn write_general<F: Scanline, D: Scanline>(
        &self,
        words: &mut Words,
        lines: &Lines<F, D>,
        x: u32,
        mut colour: u32,
        z: u32,
    ) {
        let alpha = (colour >> 24) as u8;
        let (mut write_frame, mut write_depth) = (true, true);
        let mut keep = self.frame_mask;
        if let Some(test) = self.alpha_test
            && !pixel::alpha_test(test.method, alpha, test.reference)
        {
            match test.fail {
                AlphaFail::Keep => return,
                AlphaFail::FrameOnly => write_depth = false,
                AlphaFail::DepthOnly => write_frame = false,
                AlphaFail::RgbOnly => {
                    write_depth = false;
                    keep |= 0xff00_0000;
                }
            }
        }

        let blend = self.blend && !(self.pabe && alpha < 0x80);
        // The stored pixel is only needed for DATE and blending.
        let stored = if self.destination_alpha.is_some() || (write_frame && blend) {
            lines.frame.read(words, x)
        } else {
            0
        };
        // Destination alpha test (DATE/DATM) on the stored alpha bit.
        if let Some(datm) = self.destination_alpha {
            let bit = if self.sixteen { stored & 0x8000 != 0 } else { stored & 0x8000_0000 != 0 };
            if bit != datm {
                return;
            }
        }
        if let Some(depth) = self.depth {
            // ALWAYS needs no stored depth; the others read it.
            if depth.method != 1 && !pixel::depth_test(depth.method, z, lines.depth.read(words, x))
            {
                return;
            }
            if write_depth && depth.write {
                lines.depth.write(words, x, z, 0);
            }
        }
        if !write_frame {
            return;
        }

        if blend {
            let destination = expand_frame(stored, self.frame.psm);
            colour = pixel::blend(colour, destination, self.alpha, self.colclamp);
        }
        if self.fba {
            colour |= 0x8000_0000;
        }
        let (colour, keep) =
            if self.sixteen { (to_16(colour), to_16(keep)) } else { (colour, keep) };
        lines.frame.write(words, x, colour, keep);
    }
}

/// How a primitive's pixels get their colour before [`Ops`]: the vertex
/// colour alone or combined with a texture.
#[derive(Clone, Copy)]
struct Shading<'a> {
    clut: &'a Clut,
    /// The texture when `TME` is set.
    sampler: Option<&'a Sampler>,
    /// Texture coordinates are `UV` texels rather than `STQ`.
    fst: bool,
    /// The primitive's filter choice.
    lod: Lod,
}

impl Shading<'_> {
    /// The vertex colour combined with the texture at fixed-point `S`, `T`,
    /// `Q` (or `U`, `V` with `FST`), if texturing is on.
    #[inline(always)]
    fn shade<K: Fetch>(&self, words: &Words, vertex: u32, s: i64, t: i64, q: i64) -> u32 {
        let Some(sampler) = self.sampler else { return vertex };
        let (u, v, linear) = if self.fst {
            // 12.4 texels to 8 fraction bits.
            let shift = FRACTION + 4 - 8;
            (s >> shift, t >> shift, self.lod.linear(0))
        } else {
            let (s, t, q) = (s >> FRACTION, t >> FRACTION, q >> FRACTION);
            let (width, height) = sampler.size();
            let u = floor_quotient(s * width * 256, q);
            (u, floor_quotient(t * height * 256, q), self.lod.linear(q))
        };
        Texture { words, clut: self.clut, sampler }.shade::<K>(u, v, linear, vertex)
    }
}

/// A run of pixels on one line whose attributes change linearly.
#[derive(Debug, Clone, Copy)]
struct Span {
    /// Scanline, first pixel and number of pixels.
    y: i32,
    x: i32,
    count: i32,
    /// Attributes ([`FIXED`]) at the first pixel and their change per
    /// pixel.
    fixed: [i64; FIXED.len()],
    fixed_step: [i64; FIXED.len()],
    /// Colour, depth and fog coefficient when they are the same for every
    /// pixel, so they are not interpolated.
    colour: Option<u32>,
    z: Option<u32>,
    fog: Option<u8>,
}

/// One line of a sprite textured with `UV` coordinates.
#[derive(Clone, Copy)]
struct SpriteLine<'a> {
    y: i32,
    /// First pixel; `taps` holds the texels of each column from there on.
    x: i32,
    taps: &'a [Tap],
    /// The texels of the line.
    v: Tap,
    /// Bilinear rather than nearest filtering.
    linear: bool,
    /// Vertex colour, fog coefficient and depth of the sprite.
    vertex: u32,
    fog: u8,
    z: u32,
}

// The pixel loops are never inlined: each is compiled once per `MODE` on
// its own, where the compiler has registers to spare. Inlined into their
// callers they shared one huge stack frame and every pixel shuffled its
// state through memory.

/// Writes one colour and depth to pixels `columns` of scanline `y`.
#[inline(never)]
fn fill_span<F: Scanline, D: Scanline, const MODE: u8>(
    ops: &Ops,
    words: &mut Words,
    y: i32,
    columns: std::ops::Range<i32>,
    colour: u32,
    z: u32,
) {
    let lines = ops.lines::<F, D>(y);
    for x in columns {
        ops.write::<F, D, MODE>(words, &lines, x as u32, colour, z);
    }
}

/// Draws a line of a sprite textured with `UV` coordinates.
#[inline(never)]
fn sprite_span<F: Scanline, D: Scanline, const MODE: u8>(
    ops: &Ops,
    clut: &Clut,
    sampler: &Sampler,
    words: &mut Words,
    line: &SpriteLine,
) {
    let lines = ops.lines::<F, D>(line.y);
    let SpriteLine { v, linear, vertex, fog, z, .. } = *line;
    for (x, &u) in (line.x..).zip(line.taps) {
        let texture = Texture { words, clut, sampler };
        let texel = if linear { texture.bilinear(u, v) } else { texture.fetch(u.first, v.first) };
        let rgba = ops.fogged(texture.apply(texel, vertex), fog);
        ops.write::<F, D, MODE>(words, &lines, x as u32, rgba, z);
    }
}

/// Shades and writes the pixels of `span`.
#[inline(never)]
fn shaded_span<F: Scanline, D: Scanline, const MODE: u8, K: Fetch>(
    ops: &Ops,
    shading: &Shading,
    words: &mut Words,
    span: &Span,
) {
    let lines = ops.lines::<F, D>(span.y);
    let fixed_step = span.fixed_step;
    let mut next = span.fixed;
    let fogging = ops.fogcol.is_some();
    // A pixel failing the depth test is dropped whatever its colour, so
    // the test can come before the (costly) shading. The general loop
    // keeps the hardware order.
    let early_depth = MODE & mode::DEPTH_TEST != 0 && MODE & mode::GENERAL == 0;
    for x in span.x..span.x + span.count {
        let fixed = next;
        for (value, step) in next.iter_mut().zip(fixed_step) {
            *value = value.wrapping_add(step);
        }
        let z = span.z.unwrap_or_else(|| ops.depth_value(fixed[FIXED_Z]));
        if early_depth && ops.depth_fails(words, &lines, x as u32, z) {
            continue;
        }
        let mut rgba = match span.colour {
            Some(rgba) => rgba,
            None => pack_fixed(&fixed),
        };
        let [s, t, q] = [fixed[FIXED_S], fixed[FIXED_T], fixed[FIXED_Q]];
        rgba = shading.shade::<K>(words, rgba, s, t, q);
        if fogging {
            let fog = span.fog.unwrap_or_else(|| whole(fixed[FIXED_F], 255) as u8);
            rgba = ops.fogged(rgba, fog);
        }
        ops.write::<F, D, MODE>(words, &lines, x as u32, rgba, z);
    }
}

/// A frame buffer being drawn into, with every register a pixel needs
/// decoded once per primitive.
struct Target<'a> {
    memory: &'a mut LocalMemory,
    clut: &'a Clut,
    /// Inclusive scissor rectangle in pixels: (x0, x1, y0, y1).
    scissor: (i32, i32, i32, i32),
    ops: Ops,
    /// The texture when `TME` is set.
    texture: Option<Sampler>,
    /// Texture coordinates are `UV` texels rather than `STQ`.
    fst: bool,
    /// The filter choice for the primitive being drawn.
    lod: Lod,
    /// Scratch space for the per-column texture taps of a sprite.
    taps: &'a mut Vec<Tap>,
}

impl<'a> Target<'a> {
    fn new(
        memory: &'a mut LocalMemory,
        clut: &'a Clut,
        context: Context,
        texture: Option<Sampler>,
        settings: Settings,
        taps: &'a mut Vec<Tap>,
    ) -> Self {
        Self {
            memory,
            clut,
            scissor: context.scissor(),
            ops: Ops::new(context, settings),
            texture,
            fst: settings.fst,
            lod: Lod::Fixed(false),
            taps,
        }
    }

    /// How the texture coordinates of `vertices` become integers, and the
    /// filter choice that goes with it.
    fn coordinates(&mut self, vertices: &[Vertex]) -> Coordinates {
        let coordinates = Coordinates::of(self.fst, vertices);
        if let Some(sampler) = &self.texture {
            self.lod = match coordinates {
                Coordinates::Uv => Lod::Fixed(sampler.linear(1.0)),
                Coordinates::Stq { scale } => sampler.lod(scale),
            };
        }
        coordinates
    }

    /// Shades and writes the pixels of `span`.
    fn draw_span(&mut self, span: &Span) {
        let shading = Shading {
            clut: self.clut,
            sampler: self.texture.as_ref(),
            fst: self.fst,
            lod: self.lod,
        };
        let words = self.memory.words_mut();
        let ops = &self.ops;
        // Each common texture format gets loops of its own (see `Fetch`).
        match self.texture.as_ref().map_or(Format::Any, Sampler::format) {
            Format::Indexed8 => dispatch!(ops, shaded_span[Indexed8](ops, &shading, words, span)),
            Format::Rgba32 => dispatch!(ops, shaded_span[Rgba32](ops, &shading, words, span)),
            Format::Rgba16 => dispatch!(ops, shaded_span[Rgba16](ops, &shading, words, span)),
            Format::Any => dispatch!(ops, shaded_span[AnyFormat](ops, &shading, words, span)),
        }
    }

    /// Shades and writes one pixel with attributes `fixed` (points and
    /// lines).
    fn plot(&mut self, x: i32, y: i32, fixed: [i64; FIXED.len()]) {
        // The scissor's minimum is never negative, so this also rejects
        // pixels left of or above the frame.
        let (x0, x1, y0, y1) = self.scissor;
        if x < x0 || x > x1 || y < y0 || y > y1 {
            return;
        }
        self.draw_span(&Span {
            y,
            x,
            count: 1,
            fixed,
            fixed_step: [0; FIXED.len()],
            colour: None,
            z: None,
            fog: None,
        });
    }

    fn point(&mut self, v: Vertex) {
        let coordinates = self.coordinates(&[v]);
        self.plot(round(v.x), round(v.y), v.fixed(coordinates));
    }

    /// Sprites cover `[x0, x1) × [y0, y1)` in pixel centres with the colour
    /// and Z of the second vertex; texture coordinates are interpolated.
    /// Only pixels inside the scissor are visited.
    fn sprite(&mut self, a: Vertex, b: Vertex) {
        let (x0, x1) = (a.x.min(b.x), a.x.max(b.x));
        let (y0, y1) = (a.y.min(b.y), a.y.max(b.y));
        let (sx0, sx1, sy0, sy1) = self.scissor;
        let columns = ceil(x0).max(sx0)..ceil(x1).min(sx1 + 1);
        let rows = ceil(y0).max(sy0)..ceil(y1).min(sy1 + 1);
        if columns.is_empty() || rows.is_empty() {
            return;
        }
        let ops = self.ops;
        let vertex = b.rgba();
        let fog = b.values[value::F] as u8;
        let z = ops.depth_value(b.fixed(Coordinates::Uv)[FIXED_Z]);

        let Some(sampler) = self.texture else {
            let rgba = ops.fogged(vertex, fog);
            let words = self.memory.words_mut();
            for y in rows {
                dispatch!(ops, fill_span(&ops, words, y, columns.clone(), rgba, z));
            }
            return;
        };
        // A sprite has no perspective: only the second vertex's Q is valid
        // and it divides the coordinates of both corners (PCSX2's
        // `ConvertVertexBuffer`: "q(n) isn't valid, you need to take
        // q(n+1)").
        let mut a = a;
        a.values[value::Q] = b.values[value::Q];
        let coordinates = self.coordinates(&[a, b]);
        let (from, to) = (a.fixed(coordinates), b.fixed(coordinates));
        // S (or U) changes along a line and T (or V) from line to line.
        let s = ramp(from[FIXED_S], to[FIXED_S], a.x, b.x, columns.start);
        let t = ramp(from[FIXED_T], to[FIXED_T], a.y, b.y, rows.start);
        if !self.fst {
            let mut fixed_step = [0; FIXED.len()];
            fixed_step[FIXED_S] = s.dx;
            let mut span = Span {
                y: 0,
                x: columns.start,
                count: columns.len() as i32,
                fixed: to,
                fixed_step,
                colour: Some(vertex),
                z: Some(z),
                fog: Some(fog),
            };
            span.fixed[FIXED_S] = s.origin;
            for y in rows.clone() {
                span.y = y;
                span.fixed[FIXED_T] = t.at(y - rows.start, 0);
                self.draw_span(&span);
            }
            return;
        }
        // Texel coordinates (`UV`): U depends on the column only and V on
        // the line only, so each is resolved to texels once.
        let linear = sampler.linear(1.0);
        let shift = FRACTION + 4 - 8;
        let clut = self.clut;
        let words = self.memory.words_mut();
        let texture = Texture { words, clut, sampler: &sampler };
        self.taps.clear();
        let taps_of = |x: i32| texture.tap(0, s.at(x - columns.start, 0) >> shift, linear);
        self.taps.extend(columns.clone().map(taps_of));
        for y in rows.clone() {
            let v = t.at(y - rows.start, 0) >> shift;
            let v = Texture { words, clut, sampler: &sampler }.tap(1, v, linear);
            let line =
                SpriteLine { y, x: columns.start, taps: self.taps, v, linear, vertex, fog, z };
            dispatch!(ops, sprite_span(&ops, clut, &sampler, words, &line));
        }
    }

    /// DDA line with every attribute interpolated by exact integer
    /// division (rounded down).
    fn line(&mut self, a: Vertex, b: Vertex) {
        let (dx, dy) = (b.x - a.x, b.y - a.y);
        let steps = (dx.abs().max(dy.abs()) + 15) / 16;
        let coordinates = self.coordinates(&[a, b]);
        let (from, to) = (a.fixed(coordinates), b.fixed(coordinates));
        for step in 0..steps.max(1) {
            let lerp = |from: i64, change: i64| {
                if steps == 0 {
                    from
                } else {
                    from + floor_div(i128::from(change) * i128::from(step), i128::from(steps))
                }
            };
            let x = lerp(i64::from(a.x), i64::from(dx)) as i32;
            let y = lerp(i64::from(a.y), i64::from(dy)) as i32;
            let fixed = std::array::from_fn(|k| lerp(from[k], to[k] - from[k]));
            self.plot(round(x), round(y), fixed);
        }
    }

    /// Edge-function rasterizer sampling pixel centres (top-left rule).
    ///
    /// Attributes are affine in window space: each is a [`Plane`] set up
    /// once, evaluated at a line's first covered pixel and stepped by its
    /// constant per-pixel change.
    fn triangle(&mut self, a: Vertex, b: Vertex, c: Vertex) {
        let area = edge(a, b, c.x, c.y);
        if area == 0 {
            return;
        }
        // Orient counter-clockwise so all edge values are positive inside.
        let (b, c, area) = if area < 0 { (c, b, -area) } else { (b, c, area) };
        let (x0, x1) = (a.x.min(b.x).min(c.x), a.x.max(b.x).max(c.x));
        let (y0, y1) = (a.y.min(b.y).min(c.y), a.y.max(b.y).max(c.y));
        let (sx0, sx1, sy0, sy1) = self.scissor;
        let (left, right) = (ceil(x0).max(sx0), (ceil(x1) - 1).min(sx1));
        let (top, bottom) = (ceil(y0).max(sy0), (ceil(y1) - 1).min(sy1));
        if left > right || top > bottom {
            return;
        }
        let edges = [Edge::new(b, c), Edge::new(c, a), Edge::new(a, b)];
        let coordinates = self.coordinates(&[a, b, c]);
        let planes = planes(a, b, c, area, left, top, coordinates);
        // Attributes equal at all three vertices need no interpolation.
        let constant = |k: usize| a.values[k] == b.values[k] && a.values[k] == c.values[k];
        let mut span = Span {
            y: 0,
            x: 0,
            count: 0,
            fixed: [0; FIXED.len()],
            fixed_step: planes.map(|plane| plane.dx),
            colour: (0..=value::A).all(constant).then(|| a.rgba()),
            z: constant(value::Z).then(|| self.ops.depth_value(planes[FIXED_Z].origin)),
            fog: constant(value::F).then(|| a.values[value::F] as u8),
        };

        let covered =
            |w: &[i64; 3]| edges[0].covers(w[0]) && edges[1].covers(w[1]) && edges[2].covers(w[2]);
        let advance = |w: &mut [i64; 3]| {
            for (w, e) in w.iter_mut().zip(&edges) {
                *w += e.step_x;
            }
        };
        // Edge values at the first pixel of the line, stepped exactly.
        let mut row = edges.map(|e| e.at(left * 16, top * 16));
        for y in top..=bottom {
            let mut w = row;
            for (w, e) in row.iter_mut().zip(&edges) {
                *w += e.step_y;
            }
            // A line of a triangle is one run of pixels: find its ends.
            let mut x = left;
            while x <= right && !covered(&w) {
                advance(&mut w);
                x += 1;
            }
            if x > right {
                continue;
            }
            span.x = x;
            while x <= right && covered(&w) {
                advance(&mut w);
                x += 1;
            }
            span.y = y;
            span.count = x - span.x;
            span.fixed = planes.map(|plane| plane.at(span.x - left, y - top));
            self.draw_span(&span);
        }
    }
}

/// Packs the four colour channels given by `channel` (R, G, B, A as
/// 0..=255 values; out-of-range ones clamp) into an RGBA word.
#[inline(always)]
fn pack_colour(channel: impl Fn(usize) -> f64) -> u32 {
    let byte = |k: usize| u32::from(channel(k).clamp(0.0, 255.0) as u8);
    byte(0) | (byte(1) << 8) | (byte(2) << 16) | (byte(3) << 24)
}

/// A stored frame-buffer pixel as packed RGBA for blending: 16-bit
/// colours expand with zero low bits and alpha 0 or 0x80; 24-bit frames
/// read alpha 0x80.
#[inline(always)]
fn expand_frame(stored: u32, format: u8) -> u32 {
    match format {
        psm::CT32 => stored,
        psm::CT24 => (stored & 0x00ff_ffff) | 0x8000_0000,
        _ if psm::bits_per_pixel(format) == 16 => {
            ((stored & 0x1f) << 3)
                | ((stored & 0x3e0) << 6)
                | ((stored & 0x7c00) << 9)
                | ((stored & 0x8000) << 16)
        }
        _ => stored,
    }
}

/// Converts a 32-bit RGBA colour (or `FBMSK`) to 5:5:5:1.
#[inline(always)]
fn to_16(colour: u32) -> u32 {
    ((colour >> 3) & 0x1f)
        | ((colour >> 6) & 0x3e0)
        | ((colour >> 9) & 0x7c00)
        | ((colour >> 16) & 0x8000)
}

/// The [`FIXED`] attributes of triangle (`a`, `b`, `c`) as planes whose
/// reference pixel is (`left`, `top`); `area` is `edge(a, b, c)`, positive.
///
/// An attribute at point `p` is `a + (Δb·edge(c, a, p) + Δc·edge(a, b, p))
/// / area` (barycentric, Δ from `a`). Its change per pixel and its value at
/// the reference pixel are that, in fixed point, rounded down.
fn planes(
    a: Vertex,
    b: Vertex,
    c: Vertex,
    area: i64,
    left: i32,
    top: i32,
    coordinates: Coordinates,
) -> [Plane; FIXED.len()] {
    let wide = |value: i32| i128::from(value);
    let area = i128::from(area);
    let (from, to_b, to_c) = (a.fixed(coordinates), b.fixed(coordinates), c.fixed(coordinates));
    let (weight_b, weight_c) = (edge(c, a, left * 16, top * 16), edge(a, b, left * 16, top * 16));
    std::array::from_fn(|k| {
        let (db, dc) = (i128::from(to_b[k] - from[k]), i128::from(to_c[k] - from[k]));
        if db == 0 && dc == 0 {
            return Plane { origin: from[k], dx: 0, dy: 0 };
        }
        // One pixel is 16 units of 12.4.
        let dx = 16 * (db * wide(c.y - a.y) + dc * wide(a.y - b.y));
        let dy = 16 * (db * wide(a.x - c.x) + dc * wide(b.x - a.x));
        let offset = db * i128::from(weight_b) + dc * i128::from(weight_c);
        Plane {
            origin: from[k].wrapping_add(floor_div(offset, area)),
            dx: floor_div(dx, area),
            dy: floor_div(dy, area),
        }
    })
}

/// An attribute going from `from` at 12.4 position `a` to `to` at `b` along
/// one axis, as a plane whose `dx` is the change per pixel and whose
/// reference is pixel `start` (sprites).
fn ramp(from: i64, to: i64, a: i32, b: i32, start: i32) -> Plane {
    let (change, length) = (i128::from(to - from), i128::from(b - a));
    Plane {
        origin: from.wrapping_add(floor_div(change * i128::from(start * 16 - a), length)),
        dx: floor_div(change * 16, length),
        dy: 0,
    }
}

/// Packs fixed-point R, G, B, A ([`FIXED`] order) into an RGBA word.
#[inline(always)]
fn pack_fixed(fixed: &[i64; FIXED.len()]) -> u32 {
    let byte = |k: usize| whole(fixed[k], 255) as u32;
    byte(0) | (byte(1) << 8) | (byte(2) << 16) | (byte(3) << 24)
}

/// Twice the signed area of (a, b, p), in 12.4 units squared.
fn edge(a: Vertex, b: Vertex, px: i32, py: i32) -> i64 {
    i64::from(b.x - a.x) * i64::from(py - a.y) - i64::from(b.y - a.y) * i64::from(px - a.x)
}

/// A triangle edge from `a` to `b`, evaluated incrementally: [`edge`] is
/// linear in the pixel position, so stepping one pixel adds a constant.
#[derive(Debug, Clone, Copy)]
struct Edge {
    a: Vertex,
    b: Vertex,
    /// Change of the edge value one pixel to the right.
    step_x: i64,
    /// Change of the edge value one pixel down.
    step_y: i64,
    /// Top-left fill rule: pixels exactly on an edge belong to top/left
    /// edges. With the orientation chosen in `triangle` (interior positive,
    /// y down), a top edge is horizontal running right and a left edge
    /// runs upwards.
    top_left: bool,
}

impl Edge {
    fn new(a: Vertex, b: Vertex) -> Self {
        Self {
            a,
            b,
            step_x: -16 * i64::from(b.y - a.y),
            step_y: 16 * i64::from(b.x - a.x),
            top_left: (a.y == b.y && b.x > a.x) || b.y < a.y,
        }
    }

    /// The edge value at (`px`, `py`) in 12.4 fixed point.
    fn at(&self, px: i32, py: i32) -> i64 {
        edge(self.a, self.b, px, py)
    }

    /// Whether a pixel with edge value `w` is on the inner side.
    #[inline(always)]
    fn covers(&self, w: i64) -> bool {
        w > 0 || (w == 0 && self.top_left)
    }
}

fn ceil(fixed: i32) -> i32 {
    (fixed + 15) >> 4
}

fn round(fixed: i32) -> i32 {
    (fixed + 8) >> 4
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn floor_division_matches_the_wide_one() {
        let wide = |n: i128, d: i128| {
            n.div_euclid(d).clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64
        };
        let values = [
            0,
            1,
            -1,
            7,
            -7,
            1 << 40,
            -(1 << 40),
            i128::from(i64::MAX),
            i128::from(i64::MIN),
            i128::from(i64::MIN) + 1,
            i128::from(i64::MAX) + 1,
            i128::from(i64::MIN) - 1,
            1 << 100,
            -(1 << 100),
        ];
        for n in values {
            for d in values.iter().copied().filter(|&d| d != 0).chain([-1, 3, -3]) {
                assert_eq!(floor_div(n, d), wide(n, d), "{n} / {d}");
            }
        }
    }

    thread_local! {
        /// Makes every primitive use the general pixel loop, the reference
        /// the specialised ones are compared with.
        pub(super) static FORCE_GENERAL: std::cell::Cell<bool> =
            const { std::cell::Cell::new(false) };
    }

    const FRAME: u64 = 10 << 16; // FBP 0, FBW 10 (640 pixels), PSMCT32
    const SCISSOR_640X448: u64 = (639 << 16) | (447 << 48);

    fn state() -> (DrawState, CpuRenderer) {
        let mut state = DrawState::default();
        let mut memory = CpuRenderer::default();
        state.write(reg::FRAME_1, FRAME, &mut memory);
        state.write(reg::SCISSOR_1, SCISSOR_640X448, &mut memory);
        state.write(reg::PRMODECONT, 1, &mut memory);
        (state, memory)
    }

    fn xyz(x: i32, y: i32) -> u64 {
        (((y * 16) as u64) << 16) | (x * 16) as u64
    }

    fn pixel(memory: &CpuRenderer, x: u32, y: u32) -> u32 {
        memory.memory.read_32(0, 10, x, y)
    }

    #[test]
    fn sprite_fills_its_rectangle_exclusive_of_the_far_edges() {
        let (mut state, mut memory) = state();
        state.write(reg::PRIM, u64::from(prim::SPRITE), &mut memory);
        state.write(reg::RGBAQ, 0x8000_00ff, &mut memory);
        state.write(reg::XYZ2, xyz(10, 20), &mut memory);
        state.write(reg::XYZ2, xyz(14, 22), &mut memory);
        assert_eq!(pixel(&memory, 10, 20), 0x8000_00ff);
        assert_eq!(pixel(&memory, 13, 21), 0x8000_00ff);
        assert_eq!(pixel(&memory, 14, 21), 0, "right edge excluded");
        assert_eq!(pixel(&memory, 10, 22), 0, "bottom edge excluded");
        assert_eq!(state.drawn, 1);
    }

    #[test]
    fn xyoffset_and_scissor_apply() {
        let (mut state, mut memory) = state();
        state.write(reg::XYOFFSET_1, (100 * 16) | ((200 * 16) << 32), &mut memory);
        state.write(reg::SCISSOR_1, 5 << 16 | 5 << 48, &mut memory); // 0..=5
        state.write(reg::PRIM, u64::from(prim::SPRITE), &mut memory);
        state.write(reg::RGBAQ, 0xff, &mut memory);
        state.write(reg::XYZ2, xyz(100, 200), &mut memory);
        state.write(reg::XYZ2, xyz(110, 210), &mut memory);
        assert_eq!(pixel(&memory, 0, 0), 0xff);
        assert_eq!(pixel(&memory, 5, 5), 0xff);
        assert_eq!(pixel(&memory, 6, 5), 0, "scissored");
    }

    #[test]
    fn triangle_shares_edges_without_overdraw_gaps() {
        let (mut state, mut memory) = state();
        // Two triangles forming the square [0, 8) × [0, 8).
        state.write(reg::PRIM, u64::from(prim::TRIANGLE), &mut memory);
        state.write(reg::RGBAQ, 0x01, &mut memory);
        for (x, y) in [(0, 0), (8, 0), (0, 8)] {
            state.write(reg::XYZ2, xyz(x, y), &mut memory);
        }
        state.write(reg::RGBAQ, 0x02, &mut memory);
        for (x, y) in [(8, 0), (8, 8), (0, 8)] {
            state.write(reg::XYZ2, xyz(x, y), &mut memory);
        }
        let covered = (0..8).flat_map(|y| (0..8).map(move |x| (x, y)));
        let gaps: Vec<_> = covered.clone().filter(|&(x, y)| pixel(&memory, x, y) == 0).collect();
        assert!(gaps.is_empty(), "gaps at {gaps:?}");
        assert_eq!(pixel(&memory, 8, 0), 0);
        assert_eq!(pixel(&memory, 0, 8), 0);
    }

    #[test]
    fn gouraud_interpolates_and_flat_uses_last_vertex() {
        let (mut state, mut memory) = state();
        state.write(reg::PRIM, u64::from(prim::TRIANGLE) | attr::IIP, &mut memory);
        for (color, (x, y)) in [(0x00u64, (0, 0)), (0xff, (64, 0)), (0x00, (0, 64))] {
            state.write(reg::RGBAQ, color, &mut memory);
            state.write(reg::XYZ2, xyz(x, y), &mut memory);
        }
        let red = |x| pixel(&memory, x, 1) & 0xff;
        assert!(red(2) < red(30) && red(30) < red(60), "red grows towards the red vertex");

        state.write(reg::PRIM, u64::from(prim::TRIANGLE), &mut memory);
        for (color, (x, y)) in [(0x11u64, (100, 0)), (0x22, (120, 0)), (0x33, (100, 20))] {
            state.write(reg::RGBAQ, color, &mut memory);
            state.write(reg::XYZ2, xyz(x, y), &mut memory);
        }
        assert_eq!(pixel(&memory, 101, 1) & 0xff, 0x33);
    }

    #[test]
    fn strips_and_fans_reuse_vertices_and_xyz3_does_not_draw() {
        let (mut state, mut memory) = state();
        state.write(reg::PRIM, u64::from(prim::TRIANGLE_STRIP), &mut memory);
        state.write(reg::RGBAQ, 0xff, &mut memory);
        for (x, y) in [(0, 0), (0, 8), (8, 0), (8, 8)] {
            state.write(reg::XYZ2, xyz(x, y), &mut memory);
        }
        assert_eq!(state.drawn, 2);

        state.write(reg::PRIM, u64::from(prim::TRIANGLE_FAN), &mut memory);
        for (x, y) in [(50, 50), (60, 50), (60, 60), (50, 60)] {
            state.write(reg::XYZ2, xyz(x, y), &mut memory);
        }
        assert_eq!(state.drawn, 4);

        state.write(reg::PRIM, u64::from(prim::SPRITE), &mut memory);
        state.write(reg::XYZ3, xyz(200, 200), &mut memory);
        state.write(reg::XYZ3, xyz(210, 210), &mut memory);
        assert_eq!(state.drawn, 4, "XYZ3 queues without drawing");
    }

    #[test]
    fn unsupported_frame_formats_are_counted() {
        let (mut state, mut memory) = state();
        state.write(reg::FRAME_1, FRAME | (0x13 << 24), &mut memory); // PSMT8
        state.write(reg::PRIM, u64::from(prim::POINT), &mut memory);
        state.write(reg::XYZ2, xyz(1, 1), &mut memory);
        assert_eq!((state.drawn, state.skipped), (0, 1));
    }

    #[test]
    fn sixteen_bit_frames_store_5551_and_convert_fbmsk() {
        let (mut state, mut memory) = state();
        state.write(reg::FRAME_1, FRAME | (0x02 << 24) | (0x0000_00f8 << 32), &mut memory);
        state.write(reg::PRIM, u64::from(prim::POINT), &mut memory);
        state.write(reg::RGBAQ, 0x80ff_80ff, &mut memory);
        state.write(reg::XYZ2, xyz(1, 1), &mut memory);
        let buffer = Buffer { base: 0, width: 10, psm: psm::CT16 };
        assert_eq!(
            memory.memory.read(buffer, 1, 1),
            0x8000 | (0x1f << 10) | (0x10 << 5),
            "red masked"
        );
    }

    /// A 4×4 CT32 texture at block 0x1000 whose texel (x, y) is 0x80_yy_xx.
    fn checker(memory: &mut CpuRenderer, state: &mut DrawState) {
        let texture = Buffer { base: 0x1000, width: 1, psm: psm::CT32 };
        for y in 0..4 {
            for x in 0..4 {
                memory.memory.write(texture, x, y, 0x8000_0000 | (y << 8) | x, 0);
            }
        }
        // TBP0 0x1000, TBW 1, CT32, 4×4, TCC, decal.
        let tex0 = 0x1000 | (1 << 14) | (2 << 26) | (2 << 30) | (1 << 34) | (1 << 35);
        state.write(reg::TEX0_1, tex0, memory);
    }

    #[test]
    fn textured_sprite_with_uv_maps_texels_one_to_one() {
        let (mut state, mut memory) = state();
        checker(&mut memory, &mut state);
        state.write(reg::PRIM, u64::from(prim::SPRITE) | attr::TME | attr::FST, &mut memory);
        state.write(reg::UV, 0, &mut memory);
        state.write(reg::XYZ2, xyz(10, 10), &mut memory);
        state.write(reg::UV, (4 * 16) | ((4 * 16) << 16), &mut memory);
        state.write(reg::XYZ2, xyz(14, 14), &mut memory);
        assert_eq!(pixel(&memory, 10, 10), 0x8000_0000);
        assert_eq!(pixel(&memory, 13, 11), 0x8000_0103);
        assert_eq!(pixel(&memory, 12, 13), 0x8000_0302);
    }

    #[test]
    fn stq_coordinates_are_divided_by_q() {
        let (mut state, mut memory) = state();
        checker(&mut memory, &mut state);
        state.write(reg::PRIM, u64::from(prim::POINT) | attr::TME, &mut memory);
        // S = T = 1.5, Q = 2: texel (0.75 × 4, 0.75 × 4) = (3, 3).
        let st = u64::from(1.5f32.to_bits()) | (u64::from(1.5f32.to_bits()) << 32);
        state.write(reg::ST, st, &mut memory);
        state.write(reg::RGBAQ, u64::from(2.0f32.to_bits()) << 32, &mut memory);
        state.write(reg::XYZ2, xyz(0, 0), &mut memory);
        assert_eq!(pixel(&memory, 0, 0), 0x8000_0303);
    }

    #[test]
    fn stq_sprites_use_the_second_vertex_q_for_both_corners() {
        let (mut state, mut memory) = state();
        checker(&mut memory, &mut state);
        state.write(reg::PRIM, u64::from(prim::SPRITE) | attr::TME, &mut memory);
        let st = |s: f32, t: f32| u64::from(s.to_bits()) | (u64::from(t.to_bits()) << 32);
        let q = |q: f32| u64::from(q.to_bits()) << 32;
        // The first corner's Q (here 0, as games leave it) is ignored:
        // S, T run 0..2 over the sprite and Q = 2 maps that to 4 texels.
        state.write(reg::ST, st(0.0, 0.0), &mut memory);
        state.write(reg::RGBAQ, q(0.0), &mut memory);
        state.write(reg::XYZ2, xyz(10, 10), &mut memory);
        state.write(reg::ST, st(2.0, 2.0), &mut memory);
        state.write(reg::RGBAQ, q(2.0), &mut memory);
        state.write(reg::XYZ2, xyz(14, 14), &mut memory);
        assert_eq!(pixel(&memory, 10, 10), 0x8000_0000);
        assert_eq!(pixel(&memory, 13, 11), 0x8000_0103);
        assert_eq!(pixel(&memory, 12, 13), 0x8000_0302);
    }

    #[test]
    fn modulate_scales_texels_by_the_vertex_colour() {
        let (mut state, mut memory) = state();
        checker(&mut memory, &mut state);
        let tex0 = 0x1000 | (1 << 14) | (2 << 26) | (2 << 30) | (1 << 34); // TFX 0
        state.write(reg::TEX0_1, tex0, &mut memory);
        state.write(reg::PRIM, u64::from(prim::TRIANGLE) | attr::TME | attr::FST, &mut memory);
        state.write(reg::RGBAQ, 0x4040_4040, &mut memory); // half intensity
        for (x, y) in [(0, 0), (4, 0), (0, 4)] {
            state.write(reg::UV, (x * 16) | ((y * 16) << 16), &mut memory);
            state.write(reg::XYZ2, xyz(x as i32, y as i32), &mut memory);
        }
        // Texel (2, 1) = 0x80_01_02 → halved, alpha 0x80 × 0x40 >> 7.
        assert_eq!(pixel(&memory, 2, 1), 0x4000_0001);
    }

    /// Draws a 4×4 sprite at (`x`, `y`) with colour `rgba` and depth `z`.
    fn square(state: &mut DrawState, memory: &mut CpuRenderer, x: i32, y: i32, rgba: u64, z: u64) {
        state.write(reg::RGBAQ, rgba, memory);
        state.write(reg::XYZ2, xyz(x, y) | (z << 32), memory);
        state.write(reg::XYZ2, xyz(x + 4, y + 4) | (z << 32), memory);
    }

    #[test]
    fn depth_test_keeps_the_nearer_pixel_and_zmsk_freezes_depth() {
        let (mut state, mut memory) = state();
        let zbuf = 0x100; // ZBP page 0x100, PSMZ32
        state.write(reg::ZBUF_1, zbuf, &mut memory);
        state.write(reg::TEST_1, (1 << 16) | (2 << 17), &mut memory); // ZTE, GEQUAL
        state.write(reg::PRIM, u64::from(prim::SPRITE), &mut memory);
        square(&mut state, &mut memory, 0, 0, 0x11, 100);
        square(&mut state, &mut memory, 0, 0, 0x22, 50);
        assert_eq!(pixel(&memory, 1, 1), 0x11, "farther pixel rejected");
        square(&mut state, &mut memory, 0, 0, 0x33, 100);
        assert_eq!(pixel(&memory, 1, 1), 0x33, "GEQUAL passes on equal depth");
        let depth = Buffer { base: 0x100 * 32, width: 10, psm: psm::Z32 };
        assert_eq!(memory.memory.read(depth, 1, 1), 100);

        state.write(reg::ZBUF_1, zbuf | (1 << 32), &mut memory);
        square(&mut state, &mut memory, 0, 0, 0x44, 200);
        assert_eq!((pixel(&memory, 1, 1), memory.memory.read(depth, 1, 1)), (0x44, 100));
    }

    #[test]
    fn alpha_blending_mixes_with_the_frame_and_pabe_gates_it() {
        let (mut state, mut memory) = state();
        state.write(reg::PRIM, u64::from(prim::SPRITE), &mut memory);
        square(&mut state, &mut memory, 0, 0, 0x0000_0064, 0); // red 100
        state.write(reg::ALPHA_1, 0b01_00_01_00, &mut memory); // (Cs - Cd) × As + Cd
        state.write(reg::PRIM, u64::from(prim::SPRITE) | attr::ABE, &mut memory);
        square(&mut state, &mut memory, 0, 0, 0x4000_00c8, 0); // red 200, alpha 0x40
        assert_eq!(pixel(&memory, 0, 0), 0x4000_0096, "red 150");

        state.write(reg::PABE, 1, &mut memory);
        square(&mut state, &mut memory, 0, 0, 0x4000_0000, 0);
        assert_eq!(pixel(&memory, 0, 0), 0x4000_0000, "alpha < 0x80: written unblended");
    }

    #[test]
    fn alpha_test_failures_follow_afail() {
        let (mut state, mut memory) = state();
        state.write(reg::ZBUF_1, 0x100, &mut memory);
        let depth = Buffer { base: 0x100 * 32, width: 10, psm: psm::Z32 };
        state.write(reg::PRIM, u64::from(prim::SPRITE), &mut memory);
        square(&mut state, &mut memory, 0, 0, 0x8000_00ff, 0);
        // ATE, GEQUAL 0x80, ZTE ALWAYS; the source alpha 0x10 always fails.
        let test = |afail: u64| 1 | (5 << 1) | (0x80 << 4) | (afail << 12) | (1 << 16) | (1 << 17);
        state.write(reg::TEST_1, test(0), &mut memory);
        square(&mut state, &mut memory, 0, 0, 0x1000_0011, 7);
        assert_eq!(
            (pixel(&memory, 0, 0), memory.memory.read(depth, 0, 0)),
            (0x8000_00ff, 0),
            "KEEP"
        );
        state.write(reg::TEST_1, test(2), &mut memory);
        square(&mut state, &mut memory, 0, 0, 0x1000_0011, 7);
        assert_eq!(
            (pixel(&memory, 0, 0), memory.memory.read(depth, 0, 0)),
            (0x8000_00ff, 7),
            "ZB_ONLY"
        );
        state.write(reg::TEST_1, test(3), &mut memory);
        square(&mut state, &mut memory, 0, 0, 0x1000_0022, 9);
        assert_eq!(
            (pixel(&memory, 0, 0), memory.memory.read(depth, 0, 0)),
            (0x8000_0022, 7),
            "RGB_ONLY"
        );
        state.write(reg::TEST_1, test(1), &mut memory);
        square(&mut state, &mut memory, 0, 0, 0x1000_0033, 9);
        assert_eq!(
            (pixel(&memory, 0, 0), memory.memory.read(depth, 0, 0)),
            (0x1000_0033, 7),
            "FB_ONLY"
        );
    }

    #[test]
    fn destination_alpha_test_and_fba() {
        let (mut state, mut memory) = state();
        state.write(reg::PRIM, u64::from(prim::SPRITE), &mut memory);
        square(&mut state, &mut memory, 0, 0, 0x8000_0001, 0); // alpha bit 7 set
        square(&mut state, &mut memory, 4, 0, 0x0000_0001, 0); // clear
        state.write(reg::TEST_1, (1 << 14) | (1 << 15), &mut memory); // DATE, DATM = 1
        state.write(reg::FBA_1, 1, &mut memory);
        square(&mut state, &mut memory, 0, 0, 0x0000_0002, 0);
        square(&mut state, &mut memory, 4, 0, 0x0000_0002, 0);
        assert_eq!(pixel(&memory, 0, 0), 0x8000_0002, "passes; FBA sets alpha bit 7");
        assert_eq!(pixel(&memory, 4, 0), 0x0000_0001, "fails: stored bit clear");
    }

    #[test]
    fn fog_uses_the_vertex_coefficient() {
        let (mut state, mut memory) = state();
        state.write(reg::FOGCOL, 0x00ff_0000, &mut memory); // blue fog
        state.write(reg::PRIM, u64::from(prim::POINT) | attr::FGE, &mut memory);
        state.write(reg::RGBAQ, 0xff, &mut memory);
        state.write(reg::XYZF2, xyz(0, 0), &mut memory); // F = 0: all fog
        state.write(reg::FOG, 0xff << 56, &mut memory);
        state.write(reg::XYZ2, xyz(1, 0), &mut memory); // F = 255: no fog
        assert_eq!(pixel(&memory, 0, 0), 0x00ff_0000);
        assert_eq!(pixel(&memory, 1, 0), 0x0000_00fe);
    }

    /// FNV-1a over local memory.
    fn checksum(memory: &LocalMemory) -> u64 {
        memory.words().iter().fold(0xcbf2_9ce4_8422_2325, |hash, &word| {
            (hash ^ u64::from(word)).wrapping_mul(0x0100_0000_01b3)
        })
    }

    fn st(s: f32, t: f32) -> u64 {
        u64::from(s.to_bits()) | (u64::from(t.to_bits()) << 32)
    }

    /// Draws a scene through every rasterizer path: primitives crossing
    /// the scissor and the negative half plane, flat and Gouraud shading,
    /// UV and STQ texturing with LOD-selected filters, blending, depth,
    /// fog, lines, points, strips, fans and a 16-bit frame.
    fn scene() -> LocalMemory {
        scene_with(psm::Z32, 0)
    }

    /// `TEST` bits: pixels with alpha below 0x70 are dropped (`ATE`,
    /// `GEQUAL`, `AFAIL` = `KEEP`).
    const ALPHA_TEST: u64 = 1 | (5 << 1) | (0x70 << 4);

    /// [`scene`] with a depth buffer of format `depth` and `test` added to
    /// the `TEST` register of the depth-tested primitives.
    fn scene_with(depth: u8, test: u64) -> LocalMemory {
        let (mut state, mut memory) = state();
        let texture = Buffer { base: 0x1000, width: 1, psm: psm::CT32 };
        for y in 0..16 {
            for x in 0..16 {
                let texel = 0x8000_0000 | ((x ^ y) << 16) | ((y * 17) << 8) | (x * 13);
                memory.memory.write(texture, x, y, texel, 0);
            }
        }
        // TBP0 0x1000, TBW 1, CT32, 16×16, TCC, modulate.
        let tex0 = 0x1000 | (1 << 14) | (4 << 26) | (4 << 30) | (1 << 34);
        state.write(reg::TEX0_1, tex0, &mut memory);
        state.write(reg::ZBUF_1, 0x100 | (u64::from(depth & 0xf) << 24), &mut memory);
        state.write(reg::SCISSOR_1, 20 | (600 << 16) | (10 << 32) | (400 << 48), &mut memory);
        state.write(reg::XYOFFSET_1, (40 * 16) | ((30 * 16) << 32), &mut memory);

        // Sprites and triangles over the scissor edges.
        state.write(reg::PRIM, u64::from(prim::SPRITE), &mut memory);
        square(&mut state, &mut memory, 0, 0, 0x8020_4060, 0);
        state.write(reg::RGBAQ, 0x8011_2233, &mut memory);
        state.write(reg::XYZ2, xyz(-30, -20) | (5 << 32), &mut memory);
        state.write(reg::XYZ2, xyz(700, 500) | (5 << 32), &mut memory);
        state.write(reg::TEST_1, test | (1 << 16) | (2 << 17), &mut memory); // ZTE, GEQUAL
        state.write(reg::PRIM, u64::from(prim::TRIANGLE) | attr::IIP, &mut memory);
        let corners = [(0x80ff_0000, (-50, 0), 10), (0x4000_ff00, (500, 50), 900)];
        for (rgba, (x, y), z) in corners.into_iter().chain([(0xff00_00ff, (100, 480), 300)]) {
            state.write(reg::RGBAQ, rgba, &mut memory);
            state.write(reg::XYZ2, xyz(x, y) | (z << 32), &mut memory);
        }
        state.write(reg::PRIM, u64::from(prim::TRIANGLE_STRIP), &mut memory);
        for (x, y) in [(300, 100), (300, 150), (380, 90), (390, 170), (470, 120)] {
            state.write(reg::RGBAQ, ((x as u64) << 8) | 0x8000_0000, &mut memory);
            state.write(reg::XYZ2, xyz(x, y) | (950 << 32), &mut memory);
        }
        state.write(reg::PRIM, u64::from(prim::TRIANGLE_FAN) | attr::IIP | attr::FGE, &mut memory);
        state.write(reg::FOGCOL, 0x0030_6090, &mut memory);
        let fan = [(150, 300), (200, 260), (230, 320), (180, 380), (120, 350)];
        for (n, (x, y)) in (0u64..).zip(fan) {
            state.write(reg::RGBAQ, 0x8000_00ff | ((n * 40) << 8), &mut memory);
            state.write(reg::XYZF2, xyz(x, y) | (960 << 32) | ((n * 60) << 56), &mut memory);
        }

        // Textured, blended triangles: UV, then STQ with bilinear
        // magnification and nearest minification chosen by the LOD.
        state.write(reg::ALPHA_1, 0b01_00_01_00, &mut memory);
        let uv_prim = u64::from(prim::TRIANGLE) | attr::TME | attr::FST | attr::ABE | attr::IIP;
        state.write(reg::PRIM, uv_prim, &mut memory);
        for ((u, v), (x, y)) in [((0, 0), (10, 10)), ((16, 0), (200, 20)), ((0, 16), (30, 220))] {
            state.write(reg::RGBAQ, 0x6080_80c0, &mut memory);
            state.write(reg::UV, (u * 16) | ((v * 16) << 16), &mut memory);
            state.write(reg::XYZ2, xyz(x, y) | (970 << 32), &mut memory);
        }
        state.write(reg::TEX1_1, 1 << 5, &mut memory);
        state.write(reg::CLAMP_1, 1 | (1 << 2), &mut memory);
        state.write(reg::PRIM, u64::from(prim::TRIANGLE) | attr::TME | attr::IIP, &mut memory);
        let stq = [((0.0, 0.0, 1.0), (250, 200)), ((4.0, 0.0, 4.0), (560, 230))];
        for ((s, t, q), (x, y)) in stq.into_iter().chain([((0.0, 0.5, 0.5), (300, 390))]) {
            state.write(reg::ST, st(s, t), &mut memory);
            state.write(reg::RGBAQ, 0x8080_8080 | (u64::from(f32::to_bits(q)) << 32), &mut memory);
            state.write(reg::XYZ2, xyz(x, y) | (980 << 32), &mut memory);
        }
        state.write(reg::PRIM, u64::from(prim::SPRITE) | attr::TME | attr::FST, &mut memory);
        state.write(reg::UV, 0, &mut memory);
        state.write(reg::XYZ2, xyz(-10, 380) | (990 << 32), &mut memory);
        state.write(reg::UV, (16 * 16) | ((16 * 16) << 16), &mut memory);
        state.write(reg::XYZ2, xyz(90, 440) | (990 << 32), &mut memory);

        // Lines and points, then a blended sprite into a 16-bit frame.
        state.write(reg::TEST_1, 0, &mut memory);
        state.write(reg::PRIM, u64::from(prim::LINE_STRIP) | attr::IIP, &mut memory);
        for (x, y) in [(5, 5), (620, 40), (330, 470)] {
            state.write(reg::RGBAQ, 0x80ff_ffff ^ (x as u64), &mut memory);
            state.write(reg::XYZ2, xyz(x, y), &mut memory);
        }
        state.write(reg::PRIM, u64::from(prim::POINT), &mut memory);
        state.write(reg::XYZ2, xyz(41, 77), &mut memory);
        state.write(reg::FRAME_1, 0x80 | (10 << 16) | (0x02 << 24), &mut memory);
        state.write(reg::PRIM, u64::from(prim::SPRITE) | attr::ABE, &mut memory);
        square(&mut state, &mut memory, 30, 30, 0x40ff_8040, 0);
        memory.memory
    }

    #[test]
    fn specialised_pixel_loops_match_the_general_one() {
        for depth in [psm::Z32, psm::Z24, psm::Z16, psm::Z16S] {
            for test in [0, ALPHA_TEST] {
                let fast = scene_with(depth, test);
                FORCE_GENERAL.set(true);
                let reference = scene_with(depth, test);
                FORCE_GENERAL.set(false);
                let differing =
                    fast.words().iter().zip(reference.words()).filter(|(a, b)| a != b).count();
                assert_eq!(differing, 0, "depth format {depth:#x}, TEST {test:#x}");
            }
        }
        // The variants are different scenes: 16 bits of depth wrap what 32
        // keep, and the alpha test drops pixels.
        let plain = checksum(&scene());
        assert_ne!(checksum(&scene_with(psm::Z16S, 0)), plain);
        assert_ne!(checksum(&scene_with(psm::Z32, ALPHA_TEST)), plain);
    }

    /// Pins the rasterizer's exact output, so speedups can be checked to
    /// leave every pixel unchanged. (Changed on purpose when the attributes
    /// moved to fixed point.)
    #[test]
    fn rasterizer_output_is_unchanged() {
        let memory = scene();
        let written = memory.words().iter().filter(|&&word| word != 0).count();
        assert!(written > 200_000, "the scene covers most of the frame ({written} words)");
        assert_eq!(checksum(&memory), 10_565_294_202_399_129_240);
    }

    fn vertex(x: i32, y: i32, red: f64, z: f64) -> Vertex {
        let mut values = [0.0; value::COUNT];
        values[0] = red;
        values[value::Z] = z;
        Vertex { x: x * 16, y: y * 16, values }
    }

    #[test]
    fn floor_quotients_are_exact() {
        for (a, b, q) in [(7, 2, 3), (-7, 2, -4), (7, -2, -4), (-7, -2, 3), (6, 3, 2), (-6, 3, -2)]
        {
            assert_eq!(floor_quotient(a, b), q, "{a} / {b}");
        }
        // Just below an integer, where a rounded f64 quotient would not be.
        let big = (1 << 52) - 1;
        assert_eq!(floor_quotient(big * 3 - 1, big), 2);
        assert_eq!(floor_quotient(big * 3, big), 3);
        assert_eq!(
            [floor_quotient(5, 0), floor_quotient(-5, 0), floor_quotient(0, 0)],
            [i64::MAX, -i64::MAX, 0]
        );
    }

    #[test]
    fn texture_coordinates_scale_into_integers_keeping_ratios() {
        let mut v = vertex(0, 0, 0.0, 0.0);
        v.values[value::S] = 0.75;
        v.values[value::T] = -1000.0;
        v.values[value::Q] = 1.5;
        let coordinates = Coordinates::of(false, &[v]);
        let [s, t, q] = coordinates.convert(&v).map(|x| x >> FRACTION);
        // The largest magnitude lands in [2^29, 2^30).
        assert!((1 << 29..1 << 30).contains(&-t), "{t}");
        // Powers-of-two scaling keeps S/Q exact: 0.75 / 1.5 of 256 texels.
        assert_eq!(floor_quotient(s * 256 * 256, q), 128 * 256);
        assert_eq!(
            Coordinates::of(false, &[vertex(0, 0, 0.0, 0.0)]),
            Coordinates::Stq { scale: 1.0 }
        );
        // UV texels are 12.4 fixed point already.
        v.values[value::S] = 3.5;
        assert_eq!(Coordinates::Uv.convert(&v)[0], 56 << FRACTION);
    }

    #[test]
    fn planes_are_exact_where_the_arithmetic_says() {
        // Red 0 → 255 across 32 pixels, Z 0 → 2^32 − 1 down 32 lines.
        let (a, b, c) = (
            vertex(0, 0, 0.0, 0.0),
            vertex(32, 0, 255.0, 0.0),
            vertex(0, 32, 0.0, 4_294_967_295.0),
        );
        let area = edge(a, b, c.x, c.y);
        let planes_at = |left, top| planes(a, b, c, area, left, top, Coordinates::Uv);
        let (red, z) = (planes_at(0, 0)[0], planes_at(0, 0)[FIXED_Z]);
        assert_eq!(red.dx, (255 << FRACTION) / 32, "red per pixel, exact here");
        assert_eq!(red.dy, 0);
        assert_eq!(whole(red.at(0, 5), 255), 0);
        assert_eq!(whole(red.at(16, 5), 255), 127, "127.5 rounds down");
        assert_eq!(whole(red.at(32, 0), 255), 255);
        assert_eq!(z.dx, 0);
        assert_eq!(whole(z.at(3, 32), i64::from(u32::MAX)), i64::from(u32::MAX), "far corner");
        assert_eq!(whole(z.at(3, 16), i64::from(u32::MAX)), 0x7fff_ffff, "halfway rounds down");
        // A reference pixel elsewhere describes the same plane.
        let moved = planes_at(10, 7)[0];
        assert_eq!(moved.at(6, -2), red.at(16, 5));
        // Outside the range clamps.
        assert_eq!(whole(red.at(-4, 0), 255), 0);
        assert_eq!(whole(red.at(40, 0), 255), 255);
    }
}
