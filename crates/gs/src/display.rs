//! Display output: the frame the CRTC shows, as RGBA pixels.
//!
//! The GS has two read circuits, each reading a frame buffer (`DISPFBn`)
//! for a display area (`DISPLAYn`), and a merge circuit that combines
//! them (`PMODE`), as PCSX2's `GSDevice::Merge` does:
//!
//! 1. The output starts as the background colour (`BGCOLOR`).
//! 2. With circuit 2 enabled (`EN2`) and selected (`SLBG` = 0), its
//!    pixels replace the background.
//! 3. With circuit 1 enabled (`EN1`), its pixels are blended over that
//!    with the fixed alpha `ALP` (`MMOD` = 1) or their own alpha, doubled
//!    so that 0x80 is opaque (`MMOD` = 0).
//!
//! Games fade the screen with `ALP` against a black background, and blend
//! both circuits at half strength to soften interlace flicker. Both
//! circuits are placed at the top left of the output: the display area
//! offsets (`DISPLAYn.DX`/`DY`) are not modelled.

use std::{
    sync::{Arc, Condvar, Mutex, PoisonError},
    time::Duration,
};

use crate::memory::{Buffer, HalfRow, LocalMemory, Scanline, WordRow, Words, psm};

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

/// The registers the output depends on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Output {
    pub(crate) pmode: u64,
    /// `DISPFB1`, `DISPLAY1`.
    pub(crate) circuit1: (u64, u64),
    /// `DISPFB2`, `DISPLAY2`.
    pub(crate) circuit2: (u64, u64),
    pub(crate) bgcolor: u64,
    /// Interlaced field mode (`SMODE2.INT` and `FFMD`).
    pub(crate) field_mode: bool,
}

/// The part of local memory one read circuit shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Area {
    /// The frame buffer.
    pub buffer: Buffer,
    /// Left column.
    pub x: u32,
    /// Top line.
    pub y: u32,
    /// Width in pixels.
    pub width: u32,
    /// Lines read from memory (half the displayed height in field mode).
    pub lines: u32,
    /// Displayed height in pixels.
    height: u32,
}

impl Output {
    /// The areas of local memory the enabled read circuits show: all
    /// [`output`] reads.
    pub fn areas(&self) -> impl Iterator<Item = Area> {
        let enabled = [
            (self.pmode & pmode::EN1 != 0).then_some(self.circuit1),
            (self.pmode & pmode::EN2 != 0).then_some(self.circuit2),
        ];
        let field_mode = self.field_mode;
        enabled
            .into_iter()
            .flatten()
            .filter_map(move |(dispfb, display)| area(dispfb, display, field_mode))
    }
}

/// Where displayed frames go when they are asked for without waiting
/// ([`crate::Gs::present`]): a renderer working on another thread puts
/// each frame here once everything submitted before the request is done.
/// Frames are numbered from 1 so that several readers can each tell a new
/// one from one they have seen.
#[derive(Debug, Clone, Default)]
pub struct FrameSlot(Arc<(Mutex<Numbered>, Condvar)>);

/// The latest frame put in a [`FrameSlot`] and its number.
type Numbered = (u64, Option<Frame>);

impl FrameSlot {
    /// Puts the frame for a request (`None`: no circuit shows anything),
    /// replacing the one before.
    pub fn put(&self, frame: Option<Frame>) {
        let mut slot = self.0.0.lock().unwrap_or_else(PoisonError::into_inner);
        *slot = (slot.0 + 1, frame);
        self.0.1.notify_all();
    }

    /// The number of the latest frame put (0 before the first).
    pub fn number(&self) -> u64 {
        self.0.0.lock().unwrap_or_else(PoisonError::into_inner).0
    }

    /// Waits up to `timeout` for frame `number` to be put; whether it was.
    pub fn wait_for(&self, number: u64, timeout: Duration) -> bool {
        let slot = self.0.0.lock().unwrap_or_else(PoisonError::into_inner);
        let (slot, _) = self
            .0
            .1
            .wait_timeout_while(slot, timeout, |slot| slot.0 < number)
            .unwrap_or_else(PoisonError::into_inner);
        slot.0 >= number
    }

    /// The latest frame put and its number, if its number is above
    /// `seen`.
    pub fn after(&self, seen: u64) -> Option<(u64, Option<Frame>)> {
        let slot = self.0.0.lock().unwrap_or_else(PoisonError::into_inner);
        (slot.0 > seen).then(|| slot.clone())
    }
}

/// `PMODE` fields.
mod pmode {
    pub(super) const EN1: u64 = 1 << 0;
    pub(super) const EN2: u64 = 1 << 1;
    /// Blend circuit 1 with `ALP` rather than its pixels' alpha.
    pub(super) const MMOD: u64 = 1 << 5;
    /// Blend circuit 1 with the background colour rather than circuit 2.
    pub(super) const SLBG: u64 = 1 << 7;
    pub(super) const ALP_SHIFT: u32 = 8;
}

/// Merges the enabled read circuits into the displayed frame, or `None`
/// if neither is enabled with a supported format and a sensible size.
pub fn output(memory: &LocalMemory, output: Output) -> Option<Frame> {
    let read = |(dispfb, display): (u64, u64)| {
        area(dispfb, display, output.field_mode).map(|area| capture(memory, area))
    };
    let first = (output.pmode & pmode::EN1 != 0).then(|| read(output.circuit1)).flatten();
    let second = (output.pmode & pmode::EN2 != 0).then(|| read(output.circuit2)).flatten();
    let (width, height) = match (&first, &second) {
        (Some(a), Some(b)) => (a.width.max(b.width), a.height.max(b.height)),
        (Some(only), None) | (None, Some(only)) => (only.width, only.height),
        (None, None) => return None,
    };
    let [r, g, b, ..] = output.bgcolor.to_le_bytes();
    let mut rgba = [r, g, b, 0xff].repeat((width * height) as usize);
    if let Some(second) = second.filter(|_| output.pmode & pmode::SLBG == 0) {
        covered(&second, width, &mut rgba, |pixel, target| {
            target[..3].copy_from_slice(&pixel[..3]);
        });
    }
    if let Some(first) = first {
        let fixed = (output.pmode & pmode::MMOD != 0)
            .then_some(((output.pmode >> pmode::ALP_SHIFT) & 0xff) as u16);
        covered(&first, width, &mut rgba, |pixel, target| {
            let alpha = fixed.unwrap_or_else(|| (u16::from(pixel[3]) * 2).min(255));
            if alpha == 255 {
                // Opaque (the usual case): the blend is a copy.
                target[..3].copy_from_slice(&pixel[..3]);
                return;
            }
            for (target, &source) in target[..3].iter_mut().zip(&pixel[..3]) {
                *target = blend(source, *target, alpha);
            }
        });
    }
    Some(Frame { width, height, rgba })
}

/// Calls `apply` with each pixel of `image` and the pixel of the
/// `width`-pixel-wide output `rgba` it covers (both at the top left).
fn covered(image: &Frame, width: u32, rgba: &mut [u8], mut apply: impl FnMut(&[u8], &mut [u8])) {
    let (row, out_row) = (4 * image.width as usize, 4 * width as usize);
    for (line, out) in image.rgba.chunks_exact(row).zip(rgba.chunks_exact_mut(out_row)) {
        for (pixel, target) in line.chunks_exact(4).zip(out.chunks_exact_mut(4)) {
            apply(pixel, target);
        }
    }
}

/// `source` over `target` with `alpha` (0..=255), rounded to nearest.
fn blend(source: u8, target: u8, alpha: u16) -> u8 {
    let mixed = u16::from(source) * alpha + u16::from(target) * (255 - alpha);
    ((u32::from(mixed) + 127) / 255) as u8
}

/// The area read circuit `DISPFB`/`DISPLAY` values show, or `None` if
/// the format is unsupported or the size is degenerate.
///
/// In interlaced field mode (`field_mode`) the CRTC reads one line of
/// memory per field line: half the display height (rounded up, as PCSX2
/// does).
fn area(dispfb: u64, display: u64, field_mode: bool) -> Option<Area> {
    let field = |value: u64, shift: u32, mask: u64| ((value >> shift) & mask) as u32;
    let (base, width_64, format) =
        (field(dispfb, 0, 0x1ff) * 32, field(dispfb, 9, 0x3f), field(dispfb, 15, 0x1f) as u8);
    let (x, y) = (field(dispfb, 32, 0x7ff), field(dispfb, 43, 0x7ff));
    let (magh, magv) = (field(display, 23, 0xf) + 1, field(display, 27, 0x3) + 1);
    let width = (field(display, 32, 0xfff) + 1) / magh;
    let height = (field(display, 44, 0x7ff) + 1) / magv;
    let supported = matches!(format, psm::CT32 | psm::CT24 | psm::CT16 | psm::CT16S);
    if !supported || width == 0 || height == 0 || width > 2048 {
        return None;
    }
    let lines = if field_mode { height.div_ceil(2) } else { height };
    let buffer = Buffer { base, width: width_64, psm: format };
    Some(Area { buffer, x, y, width, lines, height })
}

/// Reads an [`Area`] as an image whose alpha bytes are the pixels' own
/// (`0x80` for formats without alpha). In field mode each line read is
/// shown on both fields, so it is doubled here and the frame keeps the
/// display's size and aspect.
fn capture(memory: &LocalMemory, area: Area) -> Frame {
    // The format is chosen once a frame, each line's addressing once a line.
    match area.buffer.psm {
        psm::CT32 => capture_as::<WordRow>(memory.as_words(), area, u32::to_le_bytes),
        psm::CT24 => capture_as::<WordRow>(memory.as_words(), area, |value| {
            let [r, g, b, _] = value.to_le_bytes();
            [r, g, b, 0x80]
        }),
        _ => capture_as::<HalfRow>(memory.as_words(), area, rgba_from_16),
    }
}

/// [`capture`] through scanlines of type `R`, each pixel made RGBA by
/// `colour`.
fn capture_as<R: Scanline>(words: &Words, area: Area, colour: impl Fn(u32) -> [u8; 4]) -> Frame {
    let Area { buffer, x: x0, y: y0, width, lines, height } = area;
    let field_mode = lines != height;
    let row_bytes = (width * 4) as usize;
    let mut rgba = vec![0; row_bytes * height as usize];
    for (y, out) in rgba.chunks_exact_mut(row_bytes).enumerate() {
        // In field mode both lines of a pair show the line the field read.
        let line = if field_mode { y as u32 / 2 } else { y as u32 };
        let row = R::new(buffer, y0 + line);
        for (x, pixel) in (x0..).zip(out.chunks_exact_mut(4)) {
            pixel.copy_from_slice(&colour(row.read(words, x)));
        }
    }
    Frame { width, height, rgba }
}

/// Expands 5:5:5:1 colour the way the CRTC does (low bits zero; the
/// alpha bit becomes 0x80).
fn rgba_from_16(value: u32) -> [u8; 4] {
    let channel = |shift: u32| (((value >> shift) & 0x1f) << 3) as u8;
    [channel(0), channel(5), channel(10), if value & 0x8000 != 0 { 0x80 } else { 0 }]
}

#[cfg(test)]
mod tests {
    use super::*;

    /// DISPFB for a CT32 buffer at `page`, 64 pixels wide.
    fn dispfb(page: u64) -> u64 {
        page | (1 << 9) | (u64::from(psm::CT32) << 15)
    }

    /// DISPLAY for a `width` × `height` area.
    fn display(width: u64, height: u64) -> u64 {
        ((width - 1) << 32) | ((height - 1) << 44)
    }

    fn output(pmode: u64, bgcolor: u64) -> Output {
        Output {
            pmode,
            circuit1: (dispfb(0), display(2, 1)),
            circuit2: (dispfb(1), display(2, 1)),
            bgcolor,
            field_mode: false,
        }
    }

    /// Memory with circuit 1's pixels (page 0) and circuit 2's (page 1).
    fn memory() -> LocalMemory {
        let mut memory = LocalMemory::default();
        let first = Buffer { base: 0, width: 1, psm: psm::CT32 };
        let second = Buffer { base: 32, width: 1, psm: psm::CT32 };
        memory.write(first, 0, 0, 0x80_c8_64_ff, 0); // A 0x80, B 0xc8, G 0x64, R 0xff
        memory.write(first, 1, 0, 0x40_00_00_ff, 0); // half transparent red
        memory.write(second, 0, 0, 0x00_00_ff_00, 0); // green
        memory.write(second, 1, 0, 0x00_00_ff_00, 0);
        memory
    }

    fn pixels(frame: &Frame) -> Vec<[u8; 3]> {
        frame.rgba.chunks(4).map(|p| [p[0], p[1], p[2]]).collect()
    }

    #[test]
    fn one_circuit_shows_as_is() {
        let memory = memory();
        let frame = super::output(&memory, output(pmode::EN2, 0)).unwrap();
        assert_eq!(pixels(&frame), [[0, 0xff, 0], [0, 0xff, 0]]);
        assert!(frame.rgba.chunks(4).all(|p| p[3] == 0xff), "output is opaque");
        // Circuit 1 alone, fully opaque by ALP.
        let frame = super::output(&memory, output(pmode::EN1 | pmode::MMOD | (0xff << 8), 0));
        assert_eq!(pixels(&frame.unwrap()), [[0xff, 0x64, 0xc8], [0xff, 0, 0]]);
        assert_eq!(super::output(&memory, output(0, 0)), None);
    }

    #[test]
    fn alp_fades_circuit_1_against_the_background() {
        let memory = memory();
        let fade = |alp: u64| {
            let pmode = pmode::EN1 | pmode::MMOD | pmode::SLBG | (alp << pmode::ALP_SHIFT);
            pixels(&super::output(&memory, output(pmode | pmode::EN2, 0x10_20_30)).unwrap())
        };
        assert_eq!(fade(0)[0], [0x30, 0x20, 0x10], "background (BGCOLOR is B:G:R high to low)");
        assert_eq!(fade(0xff)[0], [0xff, 0x64, 0xc8]);
        // 0x66/255 of the way: 0x30 + (0xff - 0x30) × 0.4 = 0x83 for red.
        assert_eq!(fade(0x66)[0], [0x83, 0x3b, 0x5a]);
    }

    #[test]
    fn circuits_blend_by_alp_or_by_pixel_alpha() {
        let memory = memory();
        // Half and half (SOCOM II's anti-flicker setting is ALP 0x7f).
        let pmode = pmode::EN1 | pmode::EN2 | pmode::MMOD | (0x80 << pmode::ALP_SHIFT);
        let frame = super::output(&memory, output(pmode, 0)).unwrap();
        assert_eq!(pixels(&frame)[1], [0x80, 0x7f, 0]);
        // Pixel alpha, doubled: 0x80 is opaque, 0x40 half.
        let frame = super::output(&memory, output(pmode::EN1 | pmode::EN2, 0)).unwrap();
        assert_eq!(pixels(&frame), [[0xff, 0x64, 0xc8], [0x80, 0x7f, 0]]);
    }

    #[test]
    fn sixteen_bit_frames_expand_to_eight_bits_per_channel() {
        let mut memory = LocalMemory::default();
        let buffer = Buffer { base: 0, width: 1, psm: psm::CT16 };
        memory.write(buffer, 1, 0, 0x8000 | 0x7c00 | (0x10 << 5) | 0x1f, 0);
        let dispfb = (1 << 9) | (u64::from(psm::CT16) << 15);
        let frame = capture(&memory, area(dispfb, display(4, 2), false).unwrap());
        assert_eq!(&frame.rgba[4..8], &[0xf8, 0x80, 0xf8, 0x80]);
    }

    #[test]
    fn field_mode_reads_half_the_lines_and_shows_each_twice() {
        let mut memory = LocalMemory::default();
        let buffer = Buffer { base: 0, width: 1, psm: psm::CT32 };
        for y in 0..4 {
            memory.write(buffer, 0, y, 0x10 * (y + 1), 0);
        }
        let dispfb = (1 << 9) | (u64::from(psm::CT32) << 15);
        let display = display(1, 4);
        let red = |frame: &Frame| frame.rgba.chunks(4).map(|p| p[0]).collect::<Vec<_>>();
        let frame = capture(&memory, area(dispfb, display, true).unwrap());
        assert_eq!((frame.width, frame.height), (1, 4));
        assert_eq!(red(&frame), [0x10, 0x10, 0x20, 0x20], "lines 0 and 1, doubled");
        assert_eq!(
            red(&capture(&memory, area(dispfb, display, false).unwrap())),
            [0x10, 0x20, 0x30, 0x40]
        );
    }

    #[test]
    fn captures_match_reading_each_pixel() {
        let mut memory = LocalMemory::default();
        let mut seed = 0x2545_f491_4f6c_dd1d_u64;
        for word in memory.raw_words_mut() {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            *word = seed as u32;
        }
        for psm in [psm::CT32, psm::CT24, psm::CT16, psm::CT16S] {
            for field_mode in [false, true] {
                let buffer = Buffer { base: 96, width: 3, psm };
                let area = Area { buffer, x: 37, y: 21, width: 150, lines: 40, height: 80 };
                let area = Area { lines: if field_mode { 40 } else { 80 }, ..area };
                let frame = capture(&memory, area);
                for y in 0..80 {
                    let line = if field_mode { y / 2 } else { y };
                    for x in 0..150 {
                        let value = memory.read(buffer, 37 + x, 21 + line);
                        let expected = match psm {
                            psm::CT32 => value.to_le_bytes(),
                            psm::CT24 => {
                                let [r, g, b, _] = value.to_le_bytes();
                                [r, g, b, 0x80]
                            }
                            _ => rgba_from_16(value),
                        };
                        let at = ((y * 150 + x) * 4) as usize;
                        assert_eq!(frame.rgba[at..at + 4], expected, "{psm:#x} ({x}, {y})");
                    }
                }
            }
        }
    }
}
