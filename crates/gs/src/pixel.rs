//! Per-pixel operations after texturing, in hardware order: fog, alpha
//! test, destination alpha test, depth test, alpha blending and `FBA`.
//!
//! These are pure functions over decoded register fields; the rasterizer
//! composes them in `draw::Target::plot`. Dithering is not emulated.

/// Alpha test comparisons (`TEST.ATST`) of `alpha` against `reference`.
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
pub(crate) fn depth_test(method: u64, z: u32, stored: u32) -> bool {
    match method & 3 {
        0 => false,
        1 => true,
        2 => z >= stored,
        _ => z > stored,
    }
}

/// Fog: blends the colour towards `FOGCOL` as the fog coefficient `f`
/// falls (255 = no fog). Alpha is unchanged.
pub(crate) fn fog(rgba: [u8; 4], f: u8, fogcol: u64) -> [u8; 4] {
    let mix = |k: usize| {
        let fog = i32::from((fogcol >> (8 * k)) as u8);
        (fog + (((i32::from(rgba[k]) - fog) * i32::from(f)) >> 8)) as u8
    };
    [mix(0), mix(1), mix(2), rgba[3]]
}

/// Alpha blending: `((A - B) × C >> 7) + D` per colour channel, where
/// `ALPHA` selects A, B, D from source, destination or 0 and C from source
/// alpha, destination alpha or `FIX`. `clamp` is `COLCLAMP.CLAMP`: clamp
/// to 0..=255, or keep the low 8 bits. Alpha is the source's.
pub(crate) fn blend(source: [u8; 4], destination: [u8; 4], alpha: u64, clamp: bool) -> [u8; 4] {
    let colour = |select: u64, k: usize| match select & 3 {
        0 => i32::from(source[k]),
        1 => i32::from(destination[k]),
        _ => 0,
    };
    let c = match (alpha >> 4) & 3 {
        0 => i32::from(source[3]),
        1 => i32::from(destination[3]),
        _ => i32::from((alpha >> 32) as u8),
    };
    let channel = |k: usize| {
        let value = (((colour(alpha, k) - colour(alpha >> 2, k)) * c) >> 7) + colour(alpha >> 6, k);
        if clamp { value.clamp(0, 255) as u8 } else { value as u8 }
    };
    [channel(0), channel(1), channel(2), source[3]]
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
        let half = blend([200, 0, 100, 0x40], [100, 100, 100, 0], over, true);
        assert_eq!(half, [150, 50, 100, 0x40]);
        // Additive: (Cs - 0) × FIX + Cd, clamped or wrapped.
        let add = 0b01_10_10_00 | (0x80 << 32);
        assert_eq!(blend([200, 0, 0, 0], [100, 0, 0, 0], add, true)[0], 255);
        assert_eq!(blend([200, 0, 0, 0], [100, 0, 0, 0], add, false)[0], 44);
        // Subtractive: (Cd - Cs) × FIX + 0 goes negative.
        let sub = 0b10_10_00_01 | (0x80 << 32);
        assert_eq!(blend([200, 0, 0, 0], [100, 0, 0, 0], sub, true)[0], 0);
    }

    #[test]
    fn fog_moves_towards_the_fog_colour() {
        assert_eq!(fog([200, 200, 200, 7], 0, 0x00_ff_00), [0, 255, 0, 7]);
        assert_eq!(fog([200, 100, 0, 7], 255, 0), [199, 99, 0, 7]);
    }
}
