//! Display output: reads the frame shown by the CRTC as RGBA pixels.

use crate::memory::{Buffer, LocalMemory, psm};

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
    let sixteen = psm::bits_per_pixel(format) == 16;
    let mut rgba = Vec::with_capacity((width * height * 4) as usize);
    for y in 0..height {
        for x in 0..width {
            let value = memory.read(buffer, x0 + x, y0 + y);
            let [r, g, b] = if sixteen { rgb_from_16(value) } else { rgb_from_32(value) };
            rgba.extend_from_slice(&[r, g, b, 0xff]);
        }
    }
    Some(Frame { width, height, rgba })
}

fn rgb_from_32(value: u32) -> [u8; 3] {
    let [r, g, b, _] = value.to_le_bytes();
    [r, g, b]
}

/// Expands 5:5:5 colour the way the CRTC does (low bits zero).
fn rgb_from_16(value: u32) -> [u8; 3] {
    let channel = |shift: u32| (((value >> shift) & 0x1f) << 3) as u8;
    [channel(0), channel(5), channel(10)]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sixteen_bit_frames_expand_to_eight_bits_per_channel() {
        let mut memory = LocalMemory::default();
        let buffer = Buffer { base: 0, width: 1, psm: psm::CT16 };
        memory.write(buffer, 1, 0, 0x7c00 | (0x10 << 5) | 0x1f, 0);
        let dispfb = (1 << 9) | (u64::from(psm::CT16) << 15);
        let display = (3u64 << 32) | (1u64 << 44); // 4×2
        let frame = capture(&memory, dispfb, display).unwrap();
        assert_eq!(&frame.rgba[4..8], &[0xf8, 0x80, 0xf8, 0xff]);
    }
}
