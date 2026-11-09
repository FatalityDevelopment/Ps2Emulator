//! Per-pixel operations after rasterization and texturing, in hardware
//! order: alpha test (`TEST.ATE`, with `AFAIL` deciding what a failing
//! pixel still writes), destination alpha test (`DATE`), depth test
//! (`ZTE`/`ZTST` against a Z32/24/16/16S buffer, `ZMSK`), alpha blending
//! (`ALPHA`, `PABE`, `COLCLAMP`), `FBA`, then the frame buffer write under
//! `FBMSK`. 16-bit frame buffers (PSMCT16/16S) store RGBA5551: colours
//! and `FBMSK` keep each channel's top bits, the destination expands back
//! for blending, and `DATE` tests bit 15. Behaviour follows the GS User's
//! Manual and PCSX2. Dithering and fog are not implemented.

use crate::memory::{self, Buffer, LocalMemory, psm};

/// Drawing registers handled here.
pub(crate) mod reg {
    pub(crate) const ALPHA_1: u8 = 0x42;
    pub(crate) const ALPHA_2: u8 = 0x43;
    pub(crate) const COLCLAMP: u8 = 0x46;
    pub(crate) const TEST_1: u8 = 0x47;
    pub(crate) const TEST_2: u8 = 0x48;
    pub(crate) const PABE: u8 = 0x49;
    pub(crate) const FBA_1: u8 = 0x4a;
    pub(crate) const FBA_2: u8 = 0x4b;
    pub(crate) const ZBUF_1: u8 = 0x4e;
    pub(crate) const ZBUF_2: u8 = 0x4f;
}

/// Per-context registers of the pixel pipeline.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct PixelRegs {
    test: u64,
    alpha: u64,
    zbuf: u64,
    fba: bool,
}

impl PixelRegs {
    /// Stores a per-context register; `false` if `register` is not one.
    pub(crate) fn write(regs: &mut [Self; 2], register: u8, value: u64) -> bool {
        // `_1` registers sit at even addresses, except TEST_1 (0x47).
        let context = usize::from(register & 1 != 0);
        match register {
            reg::ALPHA_1 | reg::ALPHA_2 => regs[context].alpha = value,
            reg::TEST_1 | reg::TEST_2 => regs[context ^ 1].test = value,
            reg::FBA_1 | reg::FBA_2 => regs[context].fba = value & 1 != 0,
            reg::ZBUF_1 | reg::ZBUF_2 => regs[context].zbuf = value,
            _ => return false,
        }
        true
    }

    /// The depth buffer (`ZBP` in pages; formats are Z32 + `PSM`).
    fn depth_buffer(&self, frame: Buffer) -> Buffer {
        Buffer {
            base: (self.zbuf & 0x1ff) as u32 * 32,
            width: frame.width,
            psm: 0x30 | ((self.zbuf >> 24) & 0xf) as u8,
        }
    }
}

/// Everything needed to write pixels of one primitive.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Pipeline {
    pub(crate) regs: PixelRegs,
    pub(crate) frame: Buffer,
    pub(crate) fbmsk: u32,
    /// `PRIM.ABE`.
    pub(crate) blend: bool,
    pub(crate) pabe: bool,
    /// `COLCLAMP.CLAMP`: clamp blended colours (otherwise wrap).
    pub(crate) clamp: bool,
}

/// What a pixel that failed the alpha test still writes (`AFAIL`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Writes {
    frame_mask: u32,
    depth: bool,
}

impl Pipeline {
    /// Runs the pixel pipeline for pixel (`x`, `y`) with colour `rgba`
    /// and depth `z`.
    pub(crate) fn write(&self, memory: &mut LocalMemory, x: u32, y: u32, rgba: [u8; 4], z: u32) {
        let test = self.regs.test;
        let field = |shift: u32, bits: u32| ((test >> shift) & ((1 << bits) - 1)) as u32;
        let mut writes = Writes { frame_mask: self.fbmsk, depth: true };

        // Alpha test.
        if field(0, 1) != 0 && !compare_alpha(field(1, 3), rgba[3], field(4, 8) as u8) {
            writes = match field(12, 2) {
                0 => return,
                1 => Writes { depth: false, ..writes },
                2 => Writes { frame_mask: u32::MAX, ..writes },
                _ => Writes { frame_mask: writes.frame_mask | 0xff00_0000, depth: false },
            };
        }

        // Destination alpha test: the stored alpha's top bit must match DATM.
        let sixteen = memory::is_16_bit_colour(self.frame.psm);
        let raw = memory.read(self.frame, x, y);
        let stored = if sixteen { memory::expand_5551(raw) } else { raw };
        if field(14, 1) != 0 && self.frame.psm != psm::CT24 && stored >> 31 != field(15, 1) {
            return;
        }

        // Depth test.
        if field(16, 1) != 0 {
            let depth = self.regs.depth_buffer(self.frame);
            let z = z.min(depth_max(depth.psm));
            let passes = match field(17, 2) {
                0 => false,
                1 => true,
                2 => z >= memory.read(depth, x, y),
                _ => z > memory.read(depth, x, y),
            };
            if !passes {
                return;
            }
            if writes.depth && self.regs.zbuf & (1 << 32) == 0 {
                memory.write(depth, x, y, z);
            }
        }

        let mut colour = rgba;
        if self.blend && !(self.pabe && rgba[3] & 0x80 == 0) {
            let destination = if self.frame.psm == psm::CT24 {
                (stored & 0x00ff_ffff) | 0x8000_0000
            } else {
                stored
            };
            colour = self.blend_colour(rgba, destination.to_le_bytes());
        }
        if self.regs.fba {
            colour[3] |= 0x80;
        }
        let colour = u32::from_le_bytes(colour);
        if sixteen {
            let mask = memory::pack_5551(writes.frame_mask);
            let value = (raw & mask) | (memory::pack_5551(colour) & !mask);
            memory.write(self.frame, x, y, value);
        } else {
            memory.write_pixel(self.frame, x, y, colour, writes.frame_mask);
        }
    }

    /// `((A - B) × C >> 7) + D` per colour channel; alpha passes through.
    fn blend_colour(&self, source: [u8; 4], destination: [u8; 4]) -> [u8; 4] {
        let alpha = self.regs.alpha;
        let select = |shift: u32| (alpha >> shift) & 3;
        let colour = |which: u64, k: usize| match which {
            0 => i32::from(source[k]),
            1 => i32::from(destination[k]),
            _ => 0,
        };
        let factor = match select(4) {
            0 => i32::from(source[3]),
            1 => i32::from(destination[3]),
            _ => ((alpha >> 32) & 0xff) as i32,
        };
        let mut out = source;
        for (k, channel) in out.iter_mut().take(3).enumerate() {
            let a = colour(select(0), k);
            let b = colour(select(2), k);
            let d = colour(select(6), k);
            let value = (((a - b) * factor) >> 7) + d;
            *channel = if self.clamp { value.clamp(0, 255) as u8 } else { value as u8 };
        }
        out
    }
}

/// Alpha test comparison `ATST` of `alpha` against `reference`.
fn compare_alpha(method: u32, alpha: u8, reference: u8) -> bool {
    match method {
        0 => false,
        1 => true,
        2 => alpha < reference,
        3 => alpha <= reference,
        4 => alpha == reference,
        5 => alpha >= reference,
        6 => alpha > reference,
        _ => alpha != reference,
    }
}

/// Largest depth a Z format stores.
fn depth_max(format: u8) -> u32 {
    match format {
        psm::Z32 => u32::MAX,
        psm::Z24 => 0x00ff_ffff,
        _ => 0xffff,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FRAME: Buffer = Buffer { base: 0, width: 1, psm: psm::CT32 };

    fn pipeline(test: u64, alpha: u64, zbuf: u64) -> Pipeline {
        Pipeline {
            regs: PixelRegs { test, alpha, zbuf, fba: false },
            frame: FRAME,
            fbmsk: 0,
            blend: false,
            pabe: false,
            clamp: true,
        }
    }

    fn pixel(memory: &LocalMemory) -> u32 {
        memory.read(FRAME, 0, 0)
    }

    #[test]
    fn registers_land_in_their_context() {
        let mut regs = [PixelRegs::default(); 2];
        assert!(PixelRegs::write(&mut regs, reg::TEST_1, 1));
        assert!(PixelRegs::write(&mut regs, reg::TEST_2, 2));
        assert!(PixelRegs::write(&mut regs, reg::ALPHA_2, 3));
        assert!(PixelRegs::write(&mut regs, reg::ZBUF_1, 4));
        assert!(!PixelRegs::write(&mut regs, 0x50, 0));
        assert_eq!((regs[0].test, regs[1].test, regs[1].alpha, regs[0].zbuf), (1, 2, 3, 4));
    }

    #[test]
    fn alpha_test_failures_follow_afail() {
        // ATE, ATST = GREATER, AREF = 0x40; AFAIL in bits 12–13.
        let test = |afail: u64| 1 | 6 << 1 | 0x40 << 4 | afail << 12;
        let mut memory = LocalMemory::default();
        memory.write(FRAME, 0, 0, 0x1122_3344);
        pipeline(test(0), 0, 0).write(&mut memory, 0, 0, [1, 2, 3, 0x10], 0);
        assert_eq!(pixel(&memory), 0x1122_3344, "KEEP");
        pipeline(test(3), 0, 0).write(&mut memory, 0, 0, [1, 2, 3, 0x10], 0);
        assert_eq!(pixel(&memory), 0x1103_0201, "RGB_ONLY keeps alpha");
        pipeline(test(1), 0, 0).write(&mut memory, 0, 0, [5, 6, 7, 0x10], 0);
        assert_eq!(pixel(&memory), 0x1007_0605, "FB_ONLY");
        pipeline(test(0), 0, 0).write(&mut memory, 0, 0, [9, 9, 9, 0x41], 0);
        assert_eq!(pixel(&memory), 0x4109_0909, "passes");
    }

    #[test]
    fn depth_test_compares_writes_and_respects_zmsk() {
        // ZTE, ZTST = GEQUAL; Z buffer at page 8, Z24.
        let test = 1 << 16 | 2 << 17;
        let zbuf = 8 | 1 << 24;
        let depth = Buffer { base: 8 * 32, width: 1, psm: psm::Z24 };
        let mut memory = LocalMemory::default();
        memory.write(depth, 0, 0, 0x100);
        pipeline(test, 0, zbuf).write(&mut memory, 0, 0, [1, 0, 0, 0], 0xff);
        assert_eq!(pixel(&memory), 0, "behind");
        pipeline(test, 0, zbuf).write(&mut memory, 0, 0, [2, 0, 0, 0], 0x0100_0200);
        assert_eq!((pixel(&memory), memory.read(depth, 0, 0)), (2, 0xff_ffff), "clamped to Z24");
        pipeline(test, 0, zbuf | 1 << 32).write(&mut memory, 0, 0, [3, 0, 0, 0], u32::MAX);
        assert_eq!((pixel(&memory), memory.read(depth, 0, 0)), (3, 0xff_ffff), "ZMSK");
        // AFAIL ZB_ONLY writes depth but not colour.
        let zb_only = test | 1 | 2 << 12; // ATE, ATST NEVER, AFAIL ZB_ONLY
        memory.write(depth, 0, 0, 0);
        pipeline(zb_only, 0, zbuf).write(&mut memory, 0, 0, [4, 0, 0, 0], 0x55);
        assert_eq!((pixel(&memory), memory.read(depth, 0, 0)), (3, 0x55));
    }

    #[test]
    fn destination_alpha_test_checks_the_stored_top_bit() {
        let mut memory = LocalMemory::default();
        memory.write(FRAME, 0, 0, 0x8000_0000);
        pipeline(1 << 14, 0, 0).write(&mut memory, 0, 0, [1, 0, 0, 0], 0);
        assert_eq!(pixel(&memory), 0x8000_0000, "DATM 0 needs the bit clear");
        pipeline(1 << 14 | 1 << 15, 0, 0).write(&mut memory, 0, 0, [1, 0, 0, 0], 0);
        assert_eq!(pixel(&memory), 1);
    }

    #[test]
    fn blending_mixes_source_and_destination() {
        let mut memory = LocalMemory::default();
        memory.write(FRAME, 0, 0, 0x0000_c800); // green 200
        // (Cs - Cd) × As >> 7 + Cd: the usual "source over" blend.
        let over = Pipeline { blend: true, ..pipeline(0, 0b01_00_01_00, 0) };
        over.write(&mut memory, 0, 0, [100, 0, 0, 0x40], 0);
        assert_eq!(pixel(&memory).to_le_bytes(), [50, 100, 0, 0x40]);

        // Additive with FIX = 0x80 wraps without COLCLAMP.
        memory.write(FRAME, 0, 0, 0x0000_00c8);
        let add =
            Pipeline { blend: true, clamp: false, ..pipeline(0, 0b01_10_10_00 | 0x80 << 32, 0) };
        add.write(&mut memory, 0, 0, [100, 0, 0, 0], 0);
        assert_eq!(pixel(&memory) & 0xff, (300 & 0xff) as u32);
    }

    #[test]
    fn sixteen_bit_frames_pack_mask_and_blend() {
        let frame = Buffer { base: 0x40, width: 1, psm: psm::CT16 };
        let mut memory = LocalMemory::default();
        let p = Pipeline { frame, ..pipeline(0, 0, 0) };
        p.write(&mut memory, 2, 3, [0xff, 0x08, 0x00, 0x80], 0);
        assert_eq!(memory.read(frame, 2, 3), 0x8000 | 1 << 5 | 0x1f);

        // FBMSK covering red keeps the stored red bits.
        let masked = Pipeline { fbmsk: 0xff, ..p };
        masked.write(&mut memory, 2, 3, [0, 0xf8, 0, 0], 0);
        assert_eq!(memory.read(frame, 2, 3), 0x1f << 5 | 0x1f);

        // Blending reads the destination back as RGBA8888.
        let over =
            Pipeline { blend: true, regs: PixelRegs { alpha: 0b01_00_01_00, ..p.regs }, ..p };
        over.write(&mut memory, 2, 3, [0, 0, 0, 0x40], 0);
        assert_eq!(memory.read(frame, 2, 3), 0x0f << 5 | 0x0f, "half of 0xf8 each");
    }

    #[test]
    fn pabe_skips_blending_for_low_alpha_and_fba_sets_the_top_bit() {
        let mut memory = LocalMemory::default();
        memory.write(FRAME, 0, 0, 0x0000_00ff);
        let mut p = Pipeline { blend: true, pabe: true, ..pipeline(0, 0b01_00_01_00, 0) };
        p.regs.fba = true;
        p.write(&mut memory, 0, 0, [0, 0, 0, 0x7f], 0);
        assert_eq!(pixel(&memory), 0xff00_0000, "not blended; FBA sets alpha bit 7");
    }
}
