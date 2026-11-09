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

use crate::memory::{Buffer, LocalMemory, psm};
use crate::pixel::{self, AlphaFail};
use crate::texture::{Clut, Tex0, Texture, TextureState};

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

/// A vertex in window coordinates (12.4 fixed point) with its attributes.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct Vertex {
    x: i32,
    y: i32,
    /// R, G, B, A, S, T, Q, Z and fog.
    values: [f64; value::COUNT],
}

impl Vertex {
    fn rgba(&self) -> [u8; 4] {
        std::array::from_fn(|k| self.values[k].clamp(0.0, 255.0) as u8)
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

impl Context {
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
    clut: Clut,
    /// Vertices since the last kick (strips/fans keep history).
    queue: Vec<Vertex>,
    /// First vertex of a fan.
    fan_origin: Option<Vertex>,
    /// Draws skipped because they need unimplemented features.
    pub skipped: u64,
    /// Primitives drawn.
    pub drawn: u64,
}

impl DrawState {
    /// Handles a general-purpose register write that affects drawing.
    /// Returns `false` for registers this module does not own.
    pub(crate) fn write(&mut self, register: u8, value: u64, memory: &mut LocalMemory) -> bool {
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
            reg::XYZ2 | reg::XYZF2 => self.vertex(value, register == reg::XYZF2, true, memory),
            reg::XYZ3 | reg::XYZF3 => self.vertex(value, register == reg::XYZF3, false, memory),
            reg::TEX0_1 | reg::TEX0_2 => {
                self.contexts[context].tex0 = value;
                self.clut.write_tex0(Tex0(value), self.texclut, memory);
            }
            reg::TEX2_1 | reg::TEX2_2 => {
                // TEX2 sits at odd/even like TEX0 but starts at 0x16.
                let context = usize::from(register == reg::TEX2_2);
                let tex0 = &mut self.contexts[context].tex0;
                *tex0 = (*tex0 & !Tex0::TEX2_BITS) | (value & Tex0::TEX2_BITS);
                self.clut.write_tex0(Tex0(*tex0), self.texclut, memory);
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
    fn vertex(&mut self, value: u64, fog: bool, kick: bool, memory: &mut LocalMemory) {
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
            let vertices: Vec<Vertex> = match kind {
                prim::TRIANGLE_FAN => {
                    let origin = self.fan_origin.expect("set above");
                    vec![origin, self.queue[0], self.queue[1]]
                }
                _ => self.queue.clone(),
            };
            self.draw(kind, &vertices, memory);
        }
        // Keep history for strips and fans, start over otherwise.
        match kind {
            prim::LINE_STRIP | prim::TRIANGLE_FAN | prim::TRIANGLE_STRIP => {
                self.queue.remove(0);
            }
            _ => self.queue.clear(),
        }
    }

    fn draw(&mut self, kind: u8, vertices: &[Vertex], memory: &mut LocalMemory) {
        let context = self.context();
        if !matches!(context.frame_buffer().psm, psm::CT32 | psm::CT24 | psm::CT16 | psm::CT16S) {
            self.skipped += 1;
            return;
        }
        let attributes = self.attributes();
        let texture = (attributes & attr::TME != 0).then_some(TextureState {
            tex0: Tex0(context.tex0),
            tex1: context.tex1,
            clamp: context.clamp,
            texa: self.texa,
        });
        let mut target = Target {
            memory,
            clut: &self.clut,
            context,
            texture,
            fst: attributes & attr::FST != 0,
            fogcol: (attributes & attr::FGE != 0).then_some(self.fogcol),
            blend: attributes & attr::ABE != 0,
            pabe: self.pabe,
            colclamp: self.colclamp,
        };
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
        self.drawn += 1;
    }
}

/// A frame buffer being drawn into.
struct Target<'a> {
    memory: &'a mut LocalMemory,
    clut: &'a Clut,
    context: Context,
    /// Texture registers when `TME` is set.
    texture: Option<TextureState>,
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

impl Target<'_> {
    /// Shades and writes one pixel with interpolated `values`.
    fn plot(&mut self, x: i32, y: i32, values: &[f64; value::COUNT]) {
        let (x0, x1, y0, y1) = self.context.scissor();
        if x < x0 || x > x1 || y < y0 || y > y1 || x < 0 || y < 0 {
            return;
        }
        let vertex = Vertex { x, y, values: *values }.rgba();
        let rgba = match self.texture {
            Some(state) => {
                let (s, t, q) = (values[value::S], values[value::T], values[value::Q]);
                let (u, v) = if self.fst {
                    (s, t)
                } else {
                    let (width, height) = state.tex0.size();
                    (s / q * f64::from(width), t / q * f64::from(height))
                };
                let texture = Texture { memory: self.memory, clut: self.clut, state };
                texture.shade(u, v, q, vertex)
            }
            None => vertex,
        };
        let rgba = match self.fogcol {
            Some(fogcol) => pixel::fog(rgba, values[value::F] as u8, fogcol),
            None => rgba,
        };
        let context = self.context;
        let test = context.test;
        let (mut write_frame, mut write_depth) = (true, test & (1 << 16) != 0);
        let mut keep = context.frame_mask();
        if test & 1 != 0 && !pixel::alpha_test(test >> 1, rgba[3], (test >> 4) as u8) {
            match AlphaFail::from_test(test) {
                AlphaFail::Keep => return,
                AlphaFail::FrameOnly => write_depth = false,
                AlphaFail::DepthOnly => write_frame = false,
                AlphaFail::RgbOnly => {
                    write_depth = false;
                    keep |= 0xff00_0000;
                }
            }
        }

        let (x, y) = (x as u32, y as u32);
        let frame = context.frame_buffer();
        let sixteen = psm::bits_per_pixel(frame.psm) == 16;
        let stored = self.memory.read(frame, x, y);
        // Destination alpha test (DATE/DATM) on the stored alpha bit.
        if test & (1 << 14) != 0 && frame.psm != psm::CT24 {
            let bit = if sixteen { stored & 0x8000 != 0 } else { stored & 0x8000_0000 != 0 };
            if bit != (test & (1 << 15) != 0) {
                return;
            }
        }
        // ZTE = 0 is prohibited; like PCSX2, it disables test and write.
        if test & (1 << 16) != 0 {
            let depth = context.depth_buffer();
            let max = match psm::bits_per_pixel(depth.psm) {
                32 => f64::from(u32::MAX),
                24 => f64::from(0xff_ffffu32),
                _ => f64::from(0xffffu32),
            };
            let z = values[value::Z].clamp(0.0, max) as u32;
            if !pixel::depth_test(test >> 17, z, self.memory.read(depth, x, y)) {
                return;
            }
            if write_depth && !context.depth_masked() {
                self.memory.write(depth, x, y, z, 0);
            }
        }
        if !write_frame {
            return;
        }

        let mut rgba = rgba;
        if self.blend && !(self.pabe && rgba[3] < 0x80) {
            let destination = expand_frame(stored, frame.psm);
            rgba = pixel::blend(rgba, destination, context.alpha, self.colclamp);
        }
        if context.fba {
            rgba[3] |= 0x80;
        }
        let (colour, keep) = if sixteen {
            (to_16(u32::from_le_bytes(rgba)), to_16(keep))
        } else {
            (u32::from_le_bytes(rgba), keep)
        };
        self.memory.write(frame, x, y, colour, keep);
    }

    fn point(&mut self, v: Vertex) {
        self.plot(round(v.x), round(v.y), &v.values);
    }

    /// Sprites cover `[x0, x1) × [y0, y1)` in pixel centres with the colour
    /// and Z of the second vertex; texture coordinates are interpolated.
    fn sprite(&mut self, a: Vertex, b: Vertex) {
        let (x0, x1) = (a.x.min(b.x), a.x.max(b.x));
        let (y0, y1) = (a.y.min(b.y), a.y.max(b.y));
        let mut values = b.values;
        for y in ceil(y0)..ceil(y1) {
            let ty = f64::from(y * 16 - a.y) / f64::from(b.y - a.y);
            values[value::T] = a.values[value::T] + (b.values[value::T] - a.values[value::T]) * ty;
            for x in ceil(x0)..ceil(x1) {
                let tx = f64::from(x * 16 - a.x) / f64::from(b.x - a.x);
                for k in [value::S, value::Q] {
                    values[k] = a.values[k] + (b.values[k] - a.values[k]) * tx;
                }
                self.plot(x, y, &values);
            }
        }
    }

    /// DDA line with every attribute interpolated.
    fn line(&mut self, a: Vertex, b: Vertex) {
        let (dx, dy) = (b.x - a.x, b.y - a.y);
        let steps = (dx.abs().max(dy.abs()) + 15) / 16;
        for step in 0..steps.max(1) {
            let t = if steps == 0 { 0.0 } else { f64::from(step) / f64::from(steps) };
            let x = f64::from(a.x) + f64::from(dx) * t;
            let y = f64::from(a.y) + f64::from(dy) * t;
            let values = std::array::from_fn(|k| a.values[k] + (b.values[k] - a.values[k]) * t);
            self.plot(round(x as i32), round(y as i32), &values);
        }
    }

    /// Edge-function rasterizer sampling pixel centres (top-left rule),
    /// interpolating every attribute barycentrically.
    fn triangle(&mut self, a: Vertex, b: Vertex, c: Vertex) {
        let area = edge(a, b, c.x, c.y);
        if area == 0 {
            return;
        }
        // Orient counter-clockwise so all edge values are positive inside.
        let (b, c, area) = if area < 0 { (c, b, -area) } else { (b, c, area) };
        let (x0, x1) = (a.x.min(b.x).min(c.x), a.x.max(b.x).max(c.x));
        let (y0, y1) = (a.y.min(b.y).min(c.y), a.y.max(b.y).max(c.y));
        let (sx0, sx1, sy0, sy1) = self.context.scissor();
        let x_range = ceil(x0).max(sx0)..=(ceil(x1) - 1).min(sx1);
        let y_range = ceil(y0).max(sy0)..=(ceil(y1) - 1).min(sy1);
        let area = area as f64;
        for y in y_range {
            for x in x_range.clone() {
                let (px, py) = (x * 16, y * 16);
                let w0 = edge(b, c, px, py);
                let w1 = edge(c, a, px, py);
                let w2 = edge(a, b, px, py);
                let inside = covers(w0, b, c) && covers(w1, c, a) && covers(w2, a, b);
                if !inside {
                    continue;
                }
                // Offsets from `a` keep flat values exact.
                let (l1, l2) = (w1 as f64 / area, w2 as f64 / area);
                let values = std::array::from_fn(|k| {
                    let base = a.values[k];
                    base + (b.values[k] - base) * l1 + (c.values[k] - base) * l2
                });
                self.plot(x, y, &values);
            }
        }
    }
}

/// A stored frame-buffer pixel as RGBA for blending: 16-bit colours expand
/// with zero low bits and alpha 0 or 0x80; 24-bit frames read alpha 0x80.
fn expand_frame(stored: u32, format: u8) -> [u8; 4] {
    match format {
        psm::CT24 => {
            let [r, g, b, _] = stored.to_le_bytes();
            [r, g, b, 0x80]
        }
        _ if psm::bits_per_pixel(format) == 16 => {
            let channel = |shift: u32| (((stored >> shift) & 0x1f) << 3) as u8;
            let alpha = if stored & 0x8000 != 0 { 0x80 } else { 0 };
            [channel(0), channel(5), channel(10), alpha]
        }
        _ => stored.to_le_bytes(),
    }
}

/// Converts a 32-bit RGBA colour (or `FBMSK`) to 5:5:5:1.
fn to_16(colour: u32) -> u32 {
    ((colour >> 3) & 0x1f)
        | ((colour >> 6) & 0x3e0)
        | ((colour >> 9) & 0x7c00)
        | ((colour >> 16) & 0x8000)
}

/// Twice the signed area of (a, b, p), in 12.4 units squared.
fn edge(a: Vertex, b: Vertex, px: i32, py: i32) -> i64 {
    i64::from(b.x - a.x) * i64::from(py - a.y) - i64::from(b.y - a.y) * i64::from(px - a.x)
}

/// Top-left fill rule: pixels exactly on an edge belong to top/left edges.
///
/// With the orientation chosen in `triangle` (interior positive, y down), a
/// top edge is horizontal running right and a left edge runs upwards.
fn covers(w: i64, a: Vertex, b: Vertex) -> bool {
    let top_left = (a.y == b.y && b.x > a.x) || b.y < a.y;
    w > 0 || (w == 0 && top_left)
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

    const FRAME: u64 = 10 << 16; // FBP 0, FBW 10 (640 pixels), PSMCT32
    const SCISSOR_640X448: u64 = (639 << 16) | (447 << 48);

    fn state() -> (DrawState, LocalMemory) {
        let mut state = DrawState::default();
        let mut memory = LocalMemory::default();
        state.write(reg::FRAME_1, FRAME, &mut memory);
        state.write(reg::SCISSOR_1, SCISSOR_640X448, &mut memory);
        state.write(reg::PRMODECONT, 1, &mut memory);
        (state, memory)
    }

    fn xyz(x: i32, y: i32) -> u64 {
        (((y * 16) as u64) << 16) | (x * 16) as u64
    }

    fn pixel(memory: &LocalMemory, x: u32, y: u32) -> u32 {
        memory.read_32(0, 10, x, y)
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
        assert_eq!(memory.read(buffer, 1, 1), 0x8000 | (0x1f << 10) | (0x10 << 5), "red masked");
    }

    /// A 4×4 CT32 texture at block 0x1000 whose texel (x, y) is 0x80_yy_xx.
    fn checker(memory: &mut LocalMemory, state: &mut DrawState) {
        let texture = Buffer { base: 0x1000, width: 1, psm: psm::CT32 };
        for y in 0..4 {
            for x in 0..4 {
                memory.write(texture, x, y, 0x8000_0000 | (y << 8) | x, 0);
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
    fn square(state: &mut DrawState, memory: &mut LocalMemory, x: i32, y: i32, rgba: u64, z: u64) {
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
        assert_eq!(memory.read(depth, 1, 1), 100);

        state.write(reg::ZBUF_1, zbuf | (1 << 32), &mut memory);
        square(&mut state, &mut memory, 0, 0, 0x44, 200);
        assert_eq!((pixel(&memory, 1, 1), memory.read(depth, 1, 1)), (0x44, 100));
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
        assert_eq!((pixel(&memory, 0, 0), memory.read(depth, 0, 0)), (0x8000_00ff, 0), "KEEP");
        state.write(reg::TEST_1, test(2), &mut memory);
        square(&mut state, &mut memory, 0, 0, 0x1000_0011, 7);
        assert_eq!((pixel(&memory, 0, 0), memory.read(depth, 0, 0)), (0x8000_00ff, 7), "ZB_ONLY");
        state.write(reg::TEST_1, test(3), &mut memory);
        square(&mut state, &mut memory, 0, 0, 0x1000_0022, 9);
        assert_eq!((pixel(&memory, 0, 0), memory.read(depth, 0, 0)), (0x8000_0022, 7), "RGB_ONLY");
        state.write(reg::TEST_1, test(1), &mut memory);
        square(&mut state, &mut memory, 0, 0, 0x1000_0033, 9);
        assert_eq!((pixel(&memory, 0, 0), memory.read(depth, 0, 0)), (0x1000_0033, 7), "FB_ONLY");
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
}
