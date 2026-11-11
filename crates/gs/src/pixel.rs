//! Per-pixel operations after texturing, in hardware order: fog, alpha
//! test, destination alpha test, depth test, alpha blending and `FBA`.
//!
//! These are pure functions over decoded register fields; the rasterizer
//! composes them in `draw::Target::plot`. Dithering is not emulated.

/// Alpha test comparisons (`TEST.ATST`) of `alpha` against `reference`.
#[inline(always)]
pub(crate) fn alpha_test(method: u64, alpha: u8, reference: u8) -> bool {
    match method & 7 {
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

/// What a pixel failing the alpha test still writes (`TEST.AFAIL`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AlphaFail {
    /// Nothing.
    Keep,
    /// The frame buffer only.
    FrameOnly,
    /// The depth buffer only.
    DepthOnly,
    /// The frame buffer's colour channels only.
    RgbOnly,
}

impl AlphaFail {
    pub(crate) fn from_test(test: u64) -> Self {
        match (test >> 12) & 3 {
            0 => Self::Keep,
            1 => Self::FrameOnly,
            2 => Self::DepthOnly,
            _ => Self::RgbOnly,
        }
    }
}

/// Depth test comparisons (`TEST.ZTST`): NEVER, ALWAYS, GEQUAL, GREATER.
#[inline(always)]
pub(crate) fn depth_test(method: u64, z: u32, stored: u32) -> bool {
    match method & 3 {
        0 => false,
        1 => true,
        2 => z >= stored,
        _ => z > stored,
    }
}

/// Fog: blends the colour towards `FOGCOL` as the fog coefficient `f`
/// falls (255 = no fog). Alpha is unchanged. Colours are packed RGBA.
#[inline(always)]
pub(crate) fn fog(rgba: u32, f: u8, fogcol: u64) -> u32 {
    let mix = |shift: u32| {
        let fog = i32::from((fogcol >> shift) as u8);
        let colour = ((rgba >> shift) & 0xff) as i32;
        (((fog + (((colour - fog) * i32::from(f)) >> 8)) & 0xff) as u32) << shift
    };
    mix(0) | mix(8) | mix(16) | (rgba & 0xff00_0000)
}

/// Alpha blending: `((A - B) × C >> 7) + D` per colour channel, where
/// `ALPHA` selects A, B, D from source, destination or 0 and C from source
/// alpha, destination alpha or `FIX`. `clamp` is `COLCLAMP.CLAMP`: clamp
/// to 0..=255, or keep the low 8 bits. Alpha is the source's. Colours are
/// packed RGBA (red in the low byte).
#[inline(always)]
pub(crate) fn blend(source: u32, destination: u32, alpha: u64, clamp: bool) -> u32 {
    let colour = |select: u64, shift: u32| match select & 3 {
        0 => ((source >> shift) & 0xff) as i32,
        1 => ((destination >> shift) & 0xff) as i32,
        _ => 0,
    };
    let c = match (alpha >> 4) & 3 {
        0 => (source >> 24) as i32,
        1 => (destination >> 24) as i32,
        _ => i32::from((alpha >> 32) as u8),
    };
    let channel = |shift: u32| {
        let value = (((colour(alpha, shift) - colour(alpha >> 2, shift)) * c) >> 7)
            + colour(alpha >> 6, shift);
        let value = if clamp { value.clamp(0, 255) } else { value & 0xff };
        (value as u32) << shift
    };
    channel(0) | channel(8) | channel(16) | (source & 0xff00_0000)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alpha_test_methods() {
        let results: Vec<bool> = (0..8).map(|m| alpha_test(m, 0x40, 0x40)).collect();
        assert_eq!(results, [false, true, false, true, true, true, false, false]);
        assert!(alpha_test(2, 0x3f, 0x40) && alpha_test(6, 0x41, 0x40) && alpha_test(7, 0, 1));
    }

    #[test]
    fn depth_test_methods() {
        assert!(!depth_test(0, 5, 0));
        assert!(depth_test(1, 0, 5));
        assert!(depth_test(2, 5, 5) && !depth_test(2, 4, 5));
        assert!(!depth_test(3, 5, 5) && depth_test(3, 6, 5));
    }

    #[test]
    fn standard_blend_mixes_by_source_alpha() {
        // (Cs - Cd) × As >> 7 + Cd: the usual "over" operator.
        let over = 0b01_00_01_00;
        let rgba = u32::from_le_bytes;
        let red = |colour: u32| colour & 0xff;
        let half = blend(rgba([200, 0, 100, 0x40]), rgba([100, 100, 100, 0]), over, true);
        assert_eq!(half, rgba([150, 50, 100, 0x40]));
        // Additive: (Cs - 0) × FIX + Cd, clamped or wrapped.
        let add = 0b01_10_10_00 | (0x80 << 32);
        assert_eq!(red(blend(200, 100, add, true)), 255);
        assert_eq!(red(blend(200, 100, add, false)), 44);
        // Subtractive: (Cd - Cs) × FIX + 0 goes negative.
        let sub = 0b10_10_00_01 | (0x80 << 32);
        assert_eq!(red(blend(200, 100, sub, true)), 0);
    }

    #[test]
    fn fog_moves_towards_the_fog_colour() {
        let rgba = u32::from_le_bytes;
        assert_eq!(fog(rgba([200, 200, 200, 7]), 0, 0x00_ff_00), rgba([0, 255, 0, 7]));
        assert_eq!(fog(rgba([200, 100, 0, 7]), 255, 0), rgba([199, 99, 0, 7]));
    }
}
