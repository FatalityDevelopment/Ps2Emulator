//! Macroblock colour conversion: YCbCr 4:2:0 to RGB32 (`CSC`, `IDEC`),
//! RGB32 to RGB16 with optional dithering, and RGB16 to 4-bit VQ indices
//! (`PACK`). Arithmetic follows PCSX2's reference versions
//! (`yuv2rgb_reference`, `ipu_dither_reference`, `ipu_vq`).

/// Pixels per macroblock (16×16).
pub(crate) const PIXELS: usize = 256;
/// Bytes of a raw YCbCr macroblock: Y 16×16, then Cb and Cr 8×8.
pub(crate) const YCBCR_BYTES: usize = 384;

/// Converts a raw YCbCr macroblock to RGBA (alpha 0x80), then applies the
/// `SETTH` thresholds: below `TH0` a pixel becomes fully transparent black,
/// below `TH1` its alpha becomes 0x40.
pub(crate) fn ycbcr_to_rgb32(mb: &[u8; YCBCR_BYTES], thresholds: [u16; 2]) -> [[u8; 4]; PIXELS] {
    let (luma, cb, cr) = (&mb[..256], &mb[256..320], &mb[320..]);
    let mut out = [[0u8; 4]; PIXELS];
    for y in 0..16 {
        for x in 0..16 {
            let c = (y / 2) * 8 + x / 2;
            let lum = (0x95 * (i32::from(luma[y * 16 + x]) - 16).max(0)) >> 6;
            let (cb, cr) = (i32::from(cb[c]) - 128, i32::from(cr[c]) - 128);
            let rcr = (0xcc * cr) >> 6;
            let gcr = (-0x68 * cr) >> 6;
            let gcb = (-0x32 * cb) >> 6;
            let bcb = (0x102 * cb) >> 6;
            let channel = |v: i32| ((v + 1) >> 1).clamp(0, 255) as u8;
            out[y * 16 + x] =
                [channel(lum + rcr), channel(lum + gcr + gcb), channel(lum + bcb), 0x80];
        }
    }
    let [th0, th1] = thresholds;
    let below = |p: &[u8; 4], th: u16| p[..3].iter().all(|&c| u16::from(c) < th);
    for pixel in &mut out {
        if th0 > 0 && below(pixel, th0) {
            *pixel = [0; 4];
        } else if th1 > 0 && below(pixel, th1) {
            pixel[3] = 0x40;
        }
    }
    out
}

/// RGB32 to 5:5:5:1 (alpha bit set for alpha 0x40), with the 4×4
/// ordered dither when `dither` is set.
pub(crate) fn rgb32_to_rgb16(pixels: &[[u8; 4]; PIXELS], dither: bool) -> [u16; PIXELS] {
    const MATRIX: [[i32; 4]; 4] = [[-4, 0, -3, 1], [2, -2, 3, -1], [-3, 1, -4, 0], [3, -1, 2, -2]];
    std::array::from_fn(|n| {
        let (y, x) = (n / 16, n % 16);
        let offset = if dither { MATRIX[y & 3][x & 3] } else { 0 };
        let [r, g, b, a] = pixels[n];
        let c = |v: u8| ((i32::from(v) + offset).clamp(0, 255) >> 3) as u16;
        c(r) | (c(g) << 5) | (c(b) << 10) | (u16::from(a == 0x40) << 15)
    })
}

/// RGB16 to 4-bit indices of the nearest `SETVQ` palette entry (ties keep
/// the lower index), two pixels per byte with the left one in the low
/// nibble.
pub(crate) fn rgb16_to_indx4(pixels: &[u16; PIXELS], palette: &[u16; 16]) -> [u8; 128] {
    let channels = |c: u16| [c & 0x1f, (c >> 5) & 0x1f, (c >> 10) & 0x1f].map(i32::from);
    let nearest = |pixel: u16| {
        let p = channels(pixel);
        (0..16u8)
            .min_by_key(|&k| {
                let q = channels(palette[usize::from(k)]);
                (0..3).map(|i| (p[i] - q[i]).pow(2)).sum::<i32>()
            })
            .expect("16 entries")
    };
    std::array::from_fn(|n| nearest(pixels[2 * n]) | (nearest(pixels[2 * n + 1]) << 4))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn macroblock(y: u8, cb: u8, cr: u8) -> [u8; YCBCR_BYTES] {
        let mut mb = [y; YCBCR_BYTES];
        mb[256..320].fill(cb);
        mb[320..].fill(cr);
        mb
    }

    #[test]
    fn grey_white_and_red_convert() {
        assert_eq!(ycbcr_to_rgb32(&macroblock(16, 128, 128), [0; 2])[0], [0, 0, 0, 0x80]);
        assert_eq!(ycbcr_to_rgb32(&macroblock(235, 128, 128), [0; 2])[0], [255, 255, 255, 0x80]);
        let red = ycbcr_to_rgb32(&macroblock(81, 90, 240), [0; 2])[0];
        assert!(red[0] > 240 && red[1] < 10 && red[2] < 10, "{red:?}");
    }

    #[test]
    fn thresholds_clear_dark_pixels() {
        let dark = macroblock(30, 128, 128); // grey 16
        assert_eq!(ycbcr_to_rgb32(&dark, [20, 0])[0], [0; 4]);
        assert_eq!(ycbcr_to_rgb32(&dark, [10, 20])[0][3], 0x40);
    }

    #[test]
    fn rgb16_dithers_and_vq_picks_the_nearest_entry() {
        let mut pixels = [[0x80, 0x40, 0x10, 0x40]; PIXELS];
        pixels[1] = [0xff; 4];
        let plain = rgb32_to_rgb16(&pixels, false);
        assert_eq!(plain[0], 0x10 | (0x08 << 5) | (0x02 << 10) | 0x8000);
        let dithered = rgb32_to_rgb16(&pixels, true);
        assert_eq!(dithered[0] & 0x1f, (0x80 - 4) >> 3, "-4 at (0, 0)");
        let mut palette = [0u16; 16];
        palette[3] = 0x7fff;
        palette[5] = plain[0] & 0x7fff;
        assert_eq!(rgb16_to_indx4(&plain, &palette)[0], 5 | (3 << 4));
    }
}
