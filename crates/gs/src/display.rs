//! Display output: reads the frame shown by the CRTC as RGBA pixels.

use crate::memory::{self, Buffer, LocalMemory, psm};

/// A captured frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// Row-major RGBA bytes.
    pub rgba: Vec<u8>,
}

/// Reads read circuit `DISPFB`/`DISPLAY` values as a frame, or `None` if the
/// format is unsupported or the size is degenerate.
pub(crate) fn capture(memory: &LocalMemory, dispfb: u64, display: u64) -> Option<Frame> {
    let field = |value: u64, shift: u32, mask: u64| ((value >> shift) & mask) as u32;
    let (base, width_64, format) =
        (field(dispfb, 0, 0x1ff) * 32, field(dispfb, 9, 0x3f), field(dispfb, 15, 0x1f) as u8);
    let (x0, y0) = (field(dispfb, 32, 0x7ff), field(dispfb, 43, 0x7ff));
    let (magh, magv) = (field(display, 23, 0xf) + 1, field(display, 27, 0x3) + 1);
    let width = (field(display, 32, 0xfff) + 1) / magh;
    let height = (field(display, 44, 0x7ff) + 1) / magv;
    let supported = matches!(format, psm::CT32 | psm::CT24 | psm::CT16 | psm::CT16S);
    if !supported || width == 0 || height == 0 || width > 2048 {
        return None;
    }
    let buffer = Buffer { base, width: width_64, psm: format };
    let mut rgba = Vec::with_capacity((width * height * 4) as usize);
    for y in 0..height {
        for x in 0..width {
            let raw = memory.read(buffer, x0 + x, y0 + y);
            let pixel =
                if memory::is_16_bit_colour(format) { memory::expand_5551(raw) } else { raw };
            let [r, g, b, _] = pixel.to_le_bytes();
            rgba.extend_from_slice(&[r, g, b, 0xff]);
        }
    }
    Some(Frame { width, height, rgba })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sixteen_bit_frames_expand_to_rgb() {
        let mut memory = LocalMemory::default();
        let buffer = Buffer { base: 0, width: 1, psm: psm::CT16 };
        memory.write(buffer, 1, 0, 0x1f << 10 | 0x1f);
        // DISPFB: FBP 0, FBW 1, PSMCT16; DISPLAY: 2×1 pixels, MAGH 1.
        let dispfb = 1 << 9 | u64::from(psm::CT16) << 15;
        let display = 1u64 << 32;
        let frame = capture(&memory, dispfb, display).unwrap();
        assert_eq!((frame.width, frame.height), (2, 1));
        assert_eq!(frame.rgba[4..8], [0xf8, 0, 0xf8, 0xff]);
    }
}
