//! GS rasterizer throughput benchmark.
//!
//! Draws a fixed frame through the GS register interface, shaped like the
//! BIOS browser's load (most pixels textured, about half blended, all depth
//! tested): a depth clear, a bilinear-filtered background sprite, a grid of
//! perspective-textured blended quads and a fan of Gouraud triangles, all
//! into a 640×448 PSMCT32 frame with a PSMZ32 depth buffer.

use ps2_gs::{
    Gs,
    draw::reg,
    memory::{Buffer, psm},
};

/// Frame size in pixels.
const WIDTH: i32 = 640;
const HEIGHT: i32 = 448;
/// Pixels covered per frame by the primitives in [`draw_frame`], counting
/// overdraw: three full-screen layers plus the fan.
pub(crate) const PIXELS_PER_FRAME: u64 = 3 * (WIDTH * HEIGHT) as u64 + FAN_PIXELS;
/// Area of the triangle fan (16 triangles of a regular 16-gon, radius 150).
const FAN_PIXELS: u64 = 68_900;
/// Texture base (256-byte blocks), clear of the frame and depth buffers.
const TEXTURE_BLOCK: u64 = 0x3400;

// PRIM fields.
const SPRITE: u64 = 6;
const TRIANGLE_STRIP: u64 = 4;
const TRIANGLE_FAN: u64 = 5;
const IIP: u64 = 1 << 3;
const TME: u64 = 1 << 4;
const ABE: u64 = 1 << 6;
const FST: u64 = 1 << 8;

/// A GS with buffers, texture and blending set up for [`draw_frame`].
pub(crate) fn gs() -> Gs {
    let mut gs = Gs::default();
    let texture = Buffer { base: TEXTURE_BLOCK as u32, width: 4, psm: psm::CT32 };
    for y in 0..256 {
        for x in 0..256 {
            let texel = 0x8000_0000 | ((x ^ y) << 16) | (y << 8) | x;
            gs.memory_mut().write(texture, x, y, texel, 0);
        }
    }
    gs.write_register(reg::FRAME_1, 10 << 16); // FBP 0, FBW 10, PSMCT32
    gs.write_register(reg::ZBUF_1, 0x100); // ZBP 0x100, PSMZ32
    gs.write_register(reg::SCISSOR_1, ((WIDTH as u64 - 1) << 16) | ((HEIGHT as u64 - 1) << 48));
    gs.write_register(reg::PRMODECONT, 1);
    // 256×256 CT32 texture, TBW 4, TCC, modulate; clamped.
    let tex0 = TEXTURE_BLOCK | (4 << 14) | (8 << 26) | (8 << 30) | (1 << 34);
    gs.write_register(reg::TEX0_1, tex0);
    gs.write_register(reg::CLAMP_1, 1 | (1 << 2));
    gs.write_register(reg::ALPHA_1, 0b01_00_01_00); // (Cs - Cd) × As + Cd
    gs
}

fn xyz(x: i32, y: i32, z: u64) -> u64 {
    (z << 32) | (((y * 16) as u64) << 16) | (x * 16) as u64
}

fn st(s: f32, t: f32) -> u64 {
    u64::from(s.to_bits()) | (u64::from(t.to_bits()) << 32)
}

/// Draws one frame; `n` varies colours so frames are not identical.
pub(crate) fn draw_frame(gs: &mut Gs, n: u64) {
    // Depth clear: flat sprite, depth test ALWAYS.
    gs.write_register(reg::TEST_1, (1 << 16) | (1 << 17));
    gs.write_register(reg::TEX1_1, 0);
    gs.write_register(reg::PRIM, SPRITE);
    gs.write_register(reg::RGBAQ, 0x8000_0000 | n);
    gs.write_register(reg::XYZ2, xyz(0, 0, 0));
    gs.write_register(reg::XYZ2, xyz(WIDTH, HEIGHT, 0));

    // Background: bilinear UV sprite stretching the texture, GEQUAL.
    gs.write_register(reg::TEST_1, (1 << 16) | (2 << 17));
    gs.write_register(reg::TEX1_1, (1 << 5) | (1 << 6)); // MMAG, MMIN linear
    gs.write_register(reg::PRIM, SPRITE | TME | FST);
    gs.write_register(reg::RGBAQ, 0x8080_8080);
    gs.write_register(reg::UV, 0);
    gs.write_register(reg::XYZ2, xyz(0, 0, 10));
    gs.write_register(reg::UV, (256 * 16) | ((256 * 16) << 16));
    gs.write_register(reg::XYZ2, xyz(WIDTH, HEIGHT, 10));

    // A 4×4 grid of perspective (STQ) textured, blended, Gouraud quads;
    // the LOD picks the filter per pixel (bilinear up close).
    gs.write_register(reg::TEX1_1, 1 << 5);
    let (cell_w, cell_h) = (WIDTH / 4, HEIGHT / 4);
    for row in 0..4 {
        for column in 0..4 {
            gs.write_register(reg::PRIM, TRIANGLE_STRIP | IIP | TME | ABE);
            let (x, y) = (column * cell_w, row * cell_h);
            let corners = [(0, 0, 1.0), (0, 1, 1.0), (1, 0, 0.5), (1, 1, 0.5)];
            for (k, (dx, dy, q)) in (0u64..).zip(corners) {
                let alpha = 0x40 + 0x10 * k;
                gs.write_register(reg::ST, st(dx as f32 * q, dy as f32 * q));
                let colour = (alpha << 24) | ((n + k * 0x30) & 0xff) | 0x0080_8000;
                gs.write_register(reg::RGBAQ, colour | (u64::from(q.to_bits()) << 32));
                let at = xyz(x + dx * cell_w, y + dy * cell_h, 20 + k);
                gs.write_register(reg::XYZ2, at);
            }
        }
    }

    // A fan of Gouraud triangles in front.
    gs.write_register(reg::PRIM, TRIANGLE_FAN | IIP);
    gs.write_register(reg::RGBAQ, 0x80ff_ffff);
    gs.write_register(reg::XYZ2, xyz(WIDTH / 2, HEIGHT / 2, 100));
    for k in 0..=16u32 {
        let angle = f64::from(k) * std::f64::consts::TAU / 16.0;
        let (x, y) = (150.0 * angle.cos(), 150.0 * angle.sin());
        gs.write_register(reg::RGBAQ, 0x8000_0000 | (u64::from(k) * 0x0f_0f_0f));
        gs.write_register(reg::XYZ2, xyz(WIDTH / 2 + x as i32, HEIGHT / 2 + y as i32, 100));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_draws_every_primitive() {
        let mut gs = gs();
        draw_frame(&mut gs, 0);
        // Clear + background + 16 quads × 2 triangles + 16 fan triangles.
        assert_eq!(gs.draw.drawn, 2 + 32 + 16);
        assert_eq!(gs.draw.skipped, 0);
    }
}
