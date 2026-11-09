//! GS drawing: general-purpose registers, the vertex queue and a reference
//! software rasterizer.
//!
//! Implemented: points, lines, triangles (flat and Gouraud), strips, fans
//! and sprites into PSMCT32/PSMCT24 frame buffers, with XYOFFSET, the
//! scissor and FBMSK. Not yet: depth test, alpha blending/test, textures,
//! fog, dithering and other pixel formats (such draws are counted in
//! [`DrawState::skipped`]).

use crate::memory::{Buffer, LocalMemory, psm};

/// General-purpose register addresses (A+D / REGLIST).
pub mod reg {
    #![allow(missing_docs)]
    pub const PRIM: u8 = 0x00;
    pub const RGBAQ: u8 = 0x01;
    pub const ST: u8 = 0x02;
    pub const UV: u8 = 0x03;
    pub const XYZF2: u8 = 0x04;
    pub const XYZ2: u8 = 0x05;
    pub const FOG: u8 = 0x0a;
    pub const XYZF3: u8 = 0x0c;
    pub const XYZ3: u8 = 0x0d;
    pub const XYOFFSET_1: u8 = 0x18;
    pub const XYOFFSET_2: u8 = 0x19;
    pub const PRMODECONT: u8 = 0x1a;
    pub const PRMODE: u8 = 0x1b;
    pub const SCISSOR_1: u8 = 0x40;
    pub const SCISSOR_2: u8 = 0x41;
    pub const FRAME_1: u8 = 0x4c;
    pub const FRAME_2: u8 = 0x4d;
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
    pub(super) const CTXT: u64 = 1 << 9;
}

/// A vertex in window coordinates (12.4 fixed point).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Vertex {
    x: i32,
    y: i32,
    rgba: [u8; 4],
}

/// Per-context drawing registers.
#[derive(Debug, Clone, Copy, Default)]
struct Context {
    xyoffset: u64,
    scissor: u64,
    frame: u64,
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

impl DrawState {
    /// Handles a general-purpose register write that affects drawing.
    /// Returns `false` for registers this module does not own.
    pub(crate) fn write(&mut self, register: u8, value: u64, memory: &mut LocalMemory) -> bool {
        match register {
            reg::PRIM => {
                self.prim = value & 0x7ff;
                self.queue.clear();
                self.fan_origin = None;
            }
            reg::RGBAQ => self.rgbaq = value,
            reg::XYZ2 | reg::XYZF2 => self.vertex(value, register == reg::XYZF2, true, memory),
            reg::XYZ3 | reg::XYZF3 => self.vertex(value, register == reg::XYZF3, false, memory),
            reg::XYOFFSET_1 | reg::XYOFFSET_2 => {
                self.contexts[usize::from(register & 1)].xyoffset = value;
            }
            reg::PRMODECONT => self.prmodecont = value & 1,
            reg::PRMODE => self.prmode = value & 0x7f8,
            reg::SCISSOR_1 | reg::SCISSOR_2 => {
                self.contexts[usize::from(register & 1)].scissor = value;
            }
            reg::FRAME_1 | reg::FRAME_2 => self.contexts[usize::from(register & 1)].frame = value,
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
    fn vertex(&mut self, value: u64, _fog: bool, kick: bool, memory: &mut LocalMemory) {
        let (ofx, ofy) = self.context().offset();
        let x = (value & 0xffff) as i32 - ofx;
        let y = ((value >> 16) & 0xffff) as i32 - ofy;
        let c = self.rgbaq;
        let rgba = [c as u8, (c >> 8) as u8, (c >> 16) as u8, (c >> 24) as u8];
        let vertex = Vertex { x, y, rgba };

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
        if !matches!(context.frame_buffer().psm, psm::CT32 | psm::CT24) {
            self.skipped += 1;
            return;
        }
        let mut target = Target { memory, context };
        let gouraud = self.attributes() & attr::IIP != 0;
        match kind {
            prim::POINT => target.point(vertices[0]),
            prim::LINE | prim::LINE_STRIP => target.line(vertices[0], vertices[1], gouraud),
            prim::SPRITE => target.sprite(vertices[0], vertices[1]),
            _ => target.triangle(vertices[0], vertices[1], vertices[2], gouraud),
        }
        self.drawn += 1;
    }
}

/// A frame buffer being drawn into.
struct Target<'a> {
    memory: &'a mut LocalMemory,
    context: Context,
}

impl Target<'_> {
    fn plot(&mut self, x: i32, y: i32, rgba: [u8; 4]) {
        let (x0, x1, y0, y1) = self.context.scissor();
        if x < x0 || x > x1 || y < y0 || y > y1 || x < 0 || y < 0 {
            return;
        }
        let (buffer, mask) = (self.context.frame_buffer(), self.context.frame_mask());
        self.memory.write_pixel(buffer, x as u32, y as u32, u32::from_le_bytes(rgba), mask);
    }

    fn point(&mut self, v: Vertex) {
        self.plot(round(v.x), round(v.y), v.rgba);
    }

    /// Sprites cover `[x0, x1) × [y0, y1)` in pixel centres, flat colour
    /// from the second vertex.
    fn sprite(&mut self, a: Vertex, b: Vertex) {
        let (x0, x1) = (a.x.min(b.x), a.x.max(b.x));
        let (y0, y1) = (a.y.min(b.y), a.y.max(b.y));
        for y in ceil(y0)..ceil(y1) {
            for x in ceil(x0)..ceil(x1) {
                self.plot(x, y, b.rgba);
            }
        }
    }

    /// DDA line, colour from the second vertex unless Gouraud-shaded.
    fn line(&mut self, a: Vertex, b: Vertex, gouraud: bool) {
        let (dx, dy) = (b.x - a.x, b.y - a.y);
        let steps = (dx.abs().max(dy.abs()) + 15) / 16;
        for step in 0..steps.max(1) {
            let t = if steps == 0 { 0.0 } else { step as f32 / steps as f32 };
            let x = a.x as f32 + dx as f32 * t;
            let y = a.y as f32 + dy as f32 * t;
            let rgba = if gouraud { lerp(a.rgba, b.rgba, t) } else { b.rgba };
            self.plot(round(x as i32), round(y as i32), rgba);
        }
    }

    /// Edge-function rasterizer sampling pixel centres (top-left rule).
    fn triangle(&mut self, a: Vertex, b: Vertex, c: Vertex, gouraud: bool) {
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
                let rgba = if gouraud {
                    let mix = |k: usize| {
                        let sum = w0 * i64::from(a.rgba[k])
                            + w1 * i64::from(b.rgba[k])
                            + w2 * i64::from(c.rgba[k]);
                        (sum / area) as u8
                    };
                    [mix(0), mix(1), mix(2), mix(3)]
                } else {
                    c.rgba
                };
                self.plot(x, y, rgba);
            }
        }
    }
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

fn lerp(a: [u8; 4], b: [u8; 4], t: f32) -> [u8; 4] {
    std::array::from_fn(|k| (f32::from(a[k]) + (f32::from(b[k]) - f32::from(a[k])) * t) as u8)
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
        state.write(reg::FRAME_1, FRAME | (0x02 << 24), &mut memory); // PSMCT16
        state.write(reg::PRIM, u64::from(prim::POINT), &mut memory);
        state.write(reg::XYZ2, xyz(1, 1), &mut memory);
        assert_eq!((state.drawn, state.skipped), (0, 1));
    }
}
