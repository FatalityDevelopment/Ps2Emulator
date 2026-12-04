//! MPEG-2 macroblock decoding for `IDEC`, `BDEC` and `VDEC`: coefficient
//! VLCs, inverse quantisation, the inverse DCT and macroblock assembly.
//!
//! Arithmetic follows PCSX2 (`IPU_MultiISA.cpp`, from libmpeg2): its
//! dequantisation (including MPEG-1 oddification and escapes), saturation
//! to 12 bits and libmpeg2's integer IDCT, so output is bit-exact with it.
//! Like PCSX2, MPEG-2 mismatch control is not applied.

use crate::{
    bitstream::Bitstream,
    vlc::{self, Dct, Mba},
};

/// Macroblock mode bits (`macroblock_type` plus the DCT type).
pub(crate) mod mode {
    pub(crate) const INTRA: u32 = 1;
    pub(crate) const PATTERN: u32 = 2;
    pub(crate) const FORWARD: u32 = 8;
    pub(crate) const QUANT: u32 = 16;
    pub(crate) const INTERLACED: u32 = 32;
}

/// `frame_motion_type` position in the mode bits, and the "frame" value.
const MOTION_SHIFT: u32 = 6;
const MOTION_FRAME: u32 = 2 << MOTION_SHIFT;

/// Picture coding types (`IPU_CTRL.PCT`).
pub(crate) mod picture {
    pub(crate) const I: u32 = 1;
    pub(crate) const P: u32 = 2;
    pub(crate) const B: u32 = 3;
    pub(crate) const D: u32 = 4;
}

/// Table 7-6: `quantiser_scale` for `q_scale_type` = 1.
const NON_LINEAR_QUANTISER_SCALE: [u8; 32] = [
    0, 1, 2, 3, 4, 5, 6, 7, 8, 10, 12, 14, 16, 18, 20, 22, 24, 28, 32, 36, 40, 44, 48, 52, 56, 64,
    72, 80, 88, 96, 104, 112,
];

/// Zig-zag scan: coefficient index (row × 8 + column) of each scan position.
const ZIGZAG: [u8; 64] = [
    0, 1, 8, 16, 9, 2, 3, 10, 17, 24, 32, 25, 18, 11, 4, 5, 12, 19, 26, 33, 40, 48, 41, 34, 27, 20,
    13, 6, 7, 14, 21, 28, 35, 42, 49, 56, 57, 50, 43, 36, 29, 22, 15, 23, 30, 37, 44, 51, 58, 59,
    52, 45, 38, 31, 39, 46, 53, 60, 61, 54, 47, 55, 62, 63,
];

/// Alternate scan (`IPU_CTRL.AS`).
const ALTERNATE: [u8; 64] = [
    0, 8, 16, 24, 1, 9, 2, 10, 17, 25, 32, 40, 48, 56, 57, 49, 41, 33, 26, 18, 3, 11, 4, 12, 19,
    27, 34, 42, 50, 58, 35, 43, 51, 59, 20, 28, 5, 13, 6, 14, 21, 29, 36, 44, 52, 60, 37, 45, 53,
    61, 22, 30, 7, 15, 23, 31, 38, 46, 54, 62, 39, 47, 55, 63,
];

/// Samples in a macroblock: Y 16×16, then Cb and Cr 8×8.
pub(crate) const SAMPLES: usize = 384;

/// Decoding parameters from `IPU_CTRL` and the command.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Params {
    pub(crate) mpeg1: bool,
    pub(crate) intra_vlc_format: bool,
    pub(crate) alternate_scan: bool,
    pub(crate) q_scale_type: bool,
    /// `intra_dc_precision`: 0..=2 for 8..=10 bits.
    pub(crate) intra_dc_precision: u32,
    pub(crate) quantiser_scale: i32,
}

ps2_state::fields!(Params {
    mpeg1,
    intra_vlc_format,
    alternate_scan,
    q_scale_type,
    intra_dc_precision,
    quantiser_scale,
});
ps2_state::fields!(DcPredictors { 0 });

impl Params {
    /// Sets `quantiser_scale` from a 5-bit `quantiser_scale_code`.
    pub(crate) fn set_quantiser_scale(&mut self, code: u32) {
        let code = (code & 0x1f) as usize;
        self.quantiser_scale = if self.q_scale_type {
            i32::from(NON_LINEAR_QUANTISER_SCALE[code])
        } else {
            (code as i32) << 1
        };
    }

    fn scan(&self) -> &'static [u8; 64] {
        if self.alternate_scan { &ALTERNATE } else { &ZIGZAG }
    }
}

/// The DC predictors (Y, Cb, Cr), reset at slice starts and skips.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct DcPredictors(pub(crate) [i32; 3]);

impl DcPredictors {
    pub(crate) fn reset(&mut self, intra_dc_precision: u32) {
        self.0 = [128 << intra_dc_precision; 3];
    }
}

/// Clamps a dequantised coefficient to 12 bits.
fn saturate(value: i32) -> i16 {
    value.clamp(-2048, 2047) as i16
}

/// `dct_dc_differential`.
fn dc_difference(stream: &mut Bitstream, chroma: bool) -> i32 {
    let table = if chroma { vlc::dc_size_chrominance() } else { vlc::dc_size_luminance() };
    let size = u32::from(table.decode(stream).unwrap_or(0));
    if size == 0 {
        return 0;
    }
    let bits = stream.read(size) as i32;
    if bits & (1 << (size - 1)) == 0 { bits - ((1 << size) - 1) } else { bits }
}

/// MPEG-1 escape level: 8 bits, extended by another 8 when they are 0x00
/// or 0x80.
fn mpeg1_escape_level(stream: &mut Bitstream) -> i32 {
    let value = stream.peek_signed(8);
    stream.advance(8);
    if value & 0x7f == 0 { stream.read(8) as i32 + 2 * value } else { value }
}

/// Makes an MPEG-1 coefficient odd, towards zero.
fn oddify(value: i32) -> i32 {
    (value + !(value >> 31)) | 1
}

/// Reads a coefficient sign bit and applies it.
fn signed(stream: &mut Bitstream, magnitude: i32) -> i32 {
    if stream.read(1) != 0 { -magnitude } else { magnitude }
}

/// Decodes an intra block (DC predicted, then AC) into natural order.
fn intra_block(
    stream: &mut Bitstream,
    params: &Params,
    matrix: &[u8; 64],
    predictor: &mut i32,
    chroma: bool,
) -> [i16; 64] {
    let mut block = [0i16; 64];
    *predictor += dc_difference(stream, chroma);
    block[0] = (*predictor << (3 - params.intra_dc_precision)) as i16;
    let table =
        if params.intra_vlc_format && !params.mpeg1 { vlc::dct_b15() } else { vlc::dct_b14() };
    let (scan, scale) = (params.scan(), params.quantiser_scale);
    let mut i = 1usize;
    while let Some(symbol) = table.decode(stream) {
        let value = match symbol {
            Dct::EndOfBlock => break,
            Dct::Coefficient { run, level } => {
                i += usize::from(run);
                if i >= 64 {
                    break;
                }
                let mut value = (i32::from(level) * scale * i32::from(matrix[i])) >> 4;
                if params.mpeg1 {
                    value = (value - 1) | 1;
                }
                signed(stream, value)
            }
            Dct::Escape => {
                i += stream.read(6) as usize;
                if i >= 64 {
                    break;
                }
                let weight = scale * i32::from(matrix[i]);
                if params.mpeg1 {
                    oddify((mpeg1_escape_level(stream) * weight) >> 4)
                } else {
                    let level = stream.peek_signed(12);
                    stream.advance(12);
                    (level * weight) >> 4
                }
            }
        };
        block[usize::from(scan[i])] = saturate(value);
        i += 1;
    }
    block
}

/// Decodes a non-intra block into natural order.
fn non_intra_block(stream: &mut Bitstream, params: &Params, matrix: &[u8; 64]) -> [i16; 64] {
    let mut block = [0i16; 64];
    let (scan, scale) = (params.scan(), params.quantiser_scale);
    let mut i = 0usize;
    loop {
        let table = if i == 0 { vlc::dct_b14_first() } else { vlc::dct_b14() };
        let Some(symbol) = table.decode(stream) else { break };
        let value = match symbol {
            Dct::EndOfBlock => break,
            Dct::Coefficient { run, level } => {
                i += usize::from(run);
                if i >= 64 {
                    break;
                }
                let value = ((2 * i32::from(level) + 1) * scale * i32::from(matrix[i])) >> 5;
                signed(stream, value)
            }
            Dct::Escape => {
                i += stream.read(6) as usize;
                if i >= 64 {
                    break;
                }
                let weight = scale * i32::from(matrix[i]);
                if params.mpeg1 {
                    let level = mpeg1_escape_level(stream);
                    oddify((2 * (level + (level >> 31)) + 1) * weight / 32)
                } else {
                    let level = stream.peek_signed(12);
                    stream.advance(12);
                    ((2 * (level + (level >> 31)) + 1) * weight) >> 5
                }
            }
        };
        block[usize::from(scan[i])] = saturate(value);
        i += 1;
    }
    block
}

/// libmpeg2's integer IDCT constants (2048·√2·cos(k·π/16)).
const W1: i32 = 2841;
const W2: i32 = 2676;
const W3: i32 = 2408;
const W5: i32 = 1609;
const W6: i32 = 1108;
const W7: i32 = 565;

fn butterfly(w0: i32, w1: i32, d0: i32, d1: i32) -> (i32, i32) {
    let tmp = w0 * (d0 + d1);
    (tmp + (w1 - w0) * d1, tmp - (w1 + w0) * d0)
}

/// One 1-D pass over coefficients `f` (natural frequency order) with the
/// DC rounding term `bias` and the output shift `shift`. The column pass
/// keeps more precision: it scales the odd part down before the 181/256
/// rotation instead of after.
fn idct_1d(f: [i32; 8], bias: i32, shift: u32, column: bool) -> [i32; 8] {
    let d0 = (f[0] << 11) + bias;
    let d2 = f[4] << 11;
    let (t0, t1) = (d0 + d2, d0 - d2);
    let (t2, t3) = butterfly(W6, W2, f[6], f[2]);
    let (a0, a1, a2, a3) = (t0 + t2, t1 + t3, t1 - t3, t0 - t2);

    let (t0, t1) = butterfly(W7, W1, f[7], f[1]);
    let (t2, t3) = butterfly(W3, W5, f[3], f[5]);
    let (b0, b3) = (t0 + t2, t1 + t3);
    let (t0, t1) = (t0 - t2, t1 - t3);
    let (b1, b2) = if column {
        let (t0, t1) = (t0 >> 8, t1 >> 8);
        ((t0 + t1) * 181, (t0 - t1) * 181)
    } else {
        (((t0 + t1) * 181) >> 8, ((t0 - t1) * 181) >> 8)
    };
    [a0 + b0, a1 + b1, a2 + b2, a3 + b3, a3 - b3, a2 - b2, a1 - b1, a0 - b0].map(|v| v >> shift)
}

/// The inverse DCT of a natural-order block, in place.
fn idct(block: &mut [i16; 64]) {
    for row in block.chunks_exact_mut(8) {
        if row[1..].iter().all(|&c| c == 0) {
            row.fill(row[0].wrapping_shl(3));
            continue;
        }
        let f = std::array::from_fn(|k| i32::from(row[k]));
        for (out, value) in row.iter_mut().zip(idct_1d(f, 128, 8, false)) {
            *out = value as i16;
        }
    }
    for x in 0..8 {
        let f = std::array::from_fn(|k| i32::from(block[k * 8 + x]));
        for (k, value) in idct_1d(f, 65536, 17, true).into_iter().enumerate() {
            block[k * 8 + x] = value as i16;
        }
    }
}

/// Where luma block `index` (0..4) goes: first sample and row step.
fn luma_origin(index: usize, interlaced: bool) -> (usize, usize) {
    let x = (index & 1) * 8;
    if interlaced { ((index >> 1) * 16 + x, 32) } else { ((index >> 1) * 128 + x, 16) }
}

/// Copies an 8×8 block into the macroblock: luma blocks 0..4, then Cb, Cr.
fn place<T: Copy>(macroblock: &mut [T; SAMPLES], index: usize, block: &[T; 64], interlaced: bool) {
    let (origin, stride) = match index {
        0..4 => luma_origin(index, interlaced),
        4 => (256, 8),
        _ => (320, 8),
    };
    for (row, samples) in block.chunks_exact(8).enumerate() {
        let start = origin + row * stride;
        macroblock[start..start + 8].copy_from_slice(samples);
    }
}

/// Decodes the six blocks of an intra macroblock to 8-bit samples.
pub(crate) fn intra_macroblock(
    stream: &mut Bitstream,
    params: &Params,
    matrix: &[u8; 64],
    predictors: &mut DcPredictors,
    interlaced: bool,
) -> [u8; SAMPLES] {
    let mut macroblock = [0u8; SAMPLES];
    for index in 0..6_usize {
        let component = index.saturating_sub(3);
        let predictor = &mut predictors.0[component];
        let mut block = intra_block(stream, params, matrix, predictor, index >= 4);
        idct(&mut block);
        let samples = block.map(|v| v.clamp(0, 255) as u8);
        place(&mut macroblock, index, &samples, interlaced);
    }
    macroblock
}

/// Decodes the coded blocks of a non-intra macroblock (`cbp`: block 0 in
/// bit 5) to signed residuals; uncoded blocks stay zero.
pub(crate) fn non_intra_macroblock(
    stream: &mut Bitstream,
    params: &Params,
    matrix: &[u8; 64],
    cbp: u32,
    interlaced: bool,
) -> [i16; SAMPLES] {
    let mut macroblock = [0i16; SAMPLES];
    for index in 0..6_usize {
        if cbp & (0x20 >> index) != 0 {
            let mut block = non_intra_block(stream, params, matrix);
            idct(&mut block);
            place(&mut macroblock, index, &block, interlaced);
        }
    }
    macroblock
}

/// `coded_block_pattern` (Table B-9), 0 for an invalid code.
pub(crate) fn coded_block_pattern(stream: &mut Bitstream) -> u32 {
    vlc::coded_block_pattern().decode(stream).map_or(0, u32::from)
}

/// `macroblock_type` for `picture_type`, plus the `dct_type` bit when
/// frame DCT is not forced (frame pictures only, as on the IPU). Returns 0
/// for an invalid code. Like PCSX2, B-picture modes carry the code length
/// in bits 16 and up.
pub(crate) fn macroblock_modes(stream: &mut Bitstream, picture_type: u32, frame_dct: bool) -> u32 {
    let table = match picture_type {
        picture::I => vlc::macroblock_type_i(),
        picture::P => vlc::macroblock_type_p(),
        picture::B => vlc::macroblock_type_b(),
        picture::D => {
            return if stream.read(1) != 0 { mode::INTRA | (1 << 16) } else { 0 };
        }
        _ => return 0,
    };
    let Some((modes, length)) = table.decode_with_length(stream) else { return 0 };
    let mut modes = u32::from(modes);
    let intra = modes & mode::INTRA != 0;
    let forward = modes & mode::FORWARD != 0;
    let coded = modes & (mode::INTRA | mode::PATTERN) != 0;
    // frame_motion_type: read unless frame prediction is forced, where it
    // is "frame" (B pictures set it even for intra macroblocks).
    let motion = match picture_type {
        picture::P => forward,
        picture::B => frame_dct || !intra,
        _ => false,
    };
    if motion {
        modes |= if frame_dct { MOTION_FRAME } else { stream.read(2) << MOTION_SHIFT };
    }
    if !frame_dct && coded {
        modes |= stream.read(1) * mode::INTERLACED;
    }
    if picture_type == picture::B { modes | (length << 16) } else { modes }
}

/// `macroblock_address_increment` as `VDEC` reports it: the increment
/// (`0x23` for an escape, `0x22` for MPEG-1 stuffing) with the code length
/// in bits 16 and up, or 0 for an invalid code.
pub(crate) fn address_increment_code(stream: &mut Bitstream, mpeg1: bool) -> u32 {
    let start = stream.position();
    match vlc::macroblock_address_increment().decode_with_length(stream) {
        Some((Mba::Increment(n), length)) => u32::from(n) | (length << 16),
        Some((Mba::Escape, length)) => 0x23 | (length << 16),
        Some((Mba::Stuffing, length)) if mpeg1 => 0x22 | (length << 16),
        _ => {
            stream.rewind(start);
            0
        }
    }
}

/// The macroblock skip count before the next macroblock of a slice, or
/// `None` at the end of the slice (no valid increment follows).
pub(crate) fn macroblock_skip(stream: &mut Bitstream) -> Option<u32> {
    let mut skipped = 0;
    loop {
        match vlc::macroblock_address_increment().decode(stream)? {
            Mba::Increment(n) => return Some(skipped + u32::from(n) - 1),
            Mba::Escape => skipped += 33,
            Mba::Stuffing => {}
        }
    }
}

/// `motion_code` as `VDEC` reports it: the signed value with the code
/// length (excluding the sign bit) in bits 16 and up.
pub(crate) fn motion_code(stream: &mut Bitstream) -> u32 {
    match vlc::motion_code().decode_with_length(stream) {
        Some((0, _)) => 1 << 16,
        Some((magnitude, length)) => {
            let value = signed(stream, i32::from(magnitude));
            (value as u32 & 0xffff) | (length << 16)
        }
        None => 0,
    }
}

/// `dmvector` as `VDEC` reports it.
pub(crate) fn dmvector(stream: &mut Bitstream) -> u32 {
    match vlc::dmvector().decode_with_length(stream) {
        Some((value, length)) => (i32::from(value) as u32 & 0xffff) | (length << 16),
        None => 0,
    }
}

/// What follows a decoded slice or block, for `IPU_CTRL`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Ending {
    /// More data, no zero byte: neither flag.
    Data,
    /// A start code (`00 00 01`): `SCD`.
    StartCode,
    /// Zero bytes followed by something else: `ECD`.
    Error,
}

/// The end-of-command scan: if the next byte is zero, align and skip zero
/// bytes until a start code prefix (or other data) begins.
pub(crate) fn scan_ending(stream: &mut Bitstream) -> Ending {
    if stream.peek(8) != 0 {
        return Ending::Data;
    }
    stream.align();
    loop {
        match stream.peek(24) {
            0 if !stream.starved() => stream.advance(8),
            1 => return Ending::StartCode,
            _ => return Ending::Error,
        }
    }
}

#[cfg(test)]
mod tests;
