//! GS local memory: 4 MiB organised in 8 KiB pages of 32 blocks of 256 bytes.
//!
//! Pixels are not stored linearly: each pixel format has its own page,
//! block and column swizzle. Page sizes are 64×32 pixels (32-bit formats),
//! 64×64 (16-bit), 128×64 (8-bit) and 128×128 (4-bit); Z formats use the
//! colour swizzles with the block number XORed by 0x18. The tables are
//! PCSX2's (`GSTables.cpp`).

/// Local memory size in 32-bit words (4 MiB).
pub const WORDS: usize = 1 << 20;

/// Pixel storage formats (`PSM`).
pub mod psm {
    /// 32-bit RGBA.
    pub const CT32: u8 = 0x00;
    /// 24-bit RGB (stored in 32-bit words, upper byte untouched).
    pub const CT24: u8 = 0x01;
    /// 16-bit RGBA 5:5:5:1.
    pub const CT16: u8 = 0x02;
    /// 16-bit RGBA 5:5:5:1 with a different block order.
    pub const CT16S: u8 = 0x0a;
    /// 8-bit CLUT index.
    pub const T8: u8 = 0x13;
    /// 4-bit CLUT index.
    pub const T4: u8 = 0x14;
    /// 8-bit CLUT index in bits 24..32 of a 32-bit word.
    pub const T8H: u8 = 0x1b;
    /// 4-bit CLUT index in bits 24..28 of a 32-bit word.
    pub const T4HL: u8 = 0x24;
    /// 4-bit CLUT index in bits 28..32 of a 32-bit word.
    pub const T4HH: u8 = 0x2c;
    /// 32-bit depth.
    pub const Z32: u8 = 0x30;
    /// 24-bit depth.
    pub const Z24: u8 = 0x31;
    /// 16-bit depth.
    pub const Z16: u8 = 0x32;
    /// 16-bit depth with the `CT16S` block order.
    pub const Z16S: u8 = 0x3a;

    /// Bits per pixel in transfer data (24 for the packed 24-bit formats).
    /// Unknown formats behave as `CT32`.
    pub const fn bits_per_pixel(psm: u8) -> u32 {
        match psm {
            CT24 | Z24 => 24,
            CT16 | CT16S | Z16 | Z16S => 16,
            T8 | T8H => 8,
            T4 | T4HL | T4HH => 4,
            _ => 32,
        }
    }
}

/// Block order inside a PSMCT32 page (8×4 blocks of 8×8 pixels); PSMT8
/// pages (8×4 blocks of 16×16 pixels) use the same order.
const BLOCK_TABLE_32: [[u8; 8]; 4] = [
    [0, 1, 4, 5, 16, 17, 20, 21],
    [2, 3, 6, 7, 18, 19, 22, 23],
    [8, 9, 12, 13, 24, 25, 28, 29],
    [10, 11, 14, 15, 26, 27, 30, 31],
];

/// Word order inside a PSMCT32 block (8×8 pixels).
const COLUMN_TABLE_32: [[u8; 8]; 8] = [
    [0, 1, 4, 5, 8, 9, 12, 13],
    [2, 3, 6, 7, 10, 11, 14, 15],
    [16, 17, 20, 21, 24, 25, 28, 29],
    [18, 19, 22, 23, 26, 27, 30, 31],
    [32, 33, 36, 37, 40, 41, 44, 45],
    [34, 35, 38, 39, 42, 43, 46, 47],
    [48, 49, 52, 53, 56, 57, 60, 61],
    [50, 51, 54, 55, 58, 59, 62, 63],
];

/// Block order inside a PSMCT16 page (4×8 blocks of 16×8 pixels); PSMT4
/// pages (4×8 blocks of 32×16 pixels) use the same order.
const BLOCK_TABLE_16: [[u8; 4]; 8] = [
    [0, 2, 8, 10],
    [1, 3, 9, 11],
    [4, 6, 12, 14],
    [5, 7, 13, 15],
    [16, 18, 24, 26],
    [17, 19, 25, 27],
    [20, 22, 28, 30],
    [21, 23, 29, 31],
];

/// Block order inside a PSMCT16S page.
const BLOCK_TABLE_16S: [[u8; 4]; 8] = [
    [0, 2, 16, 18],
    [1, 3, 17, 19],
    [8, 10, 24, 26],
    [9, 11, 25, 27],
    [4, 6, 20, 22],
    [5, 7, 21, 23],
    [12, 14, 28, 30],
    [13, 15, 29, 31],
];

/// Pixel order inside a PSMCT16 block.
const COLUMN_TABLE_16: [[u8; 16]; 8] = [
    [0, 2, 8, 10, 16, 18, 24, 26, 1, 3, 9, 11, 17, 19, 25, 27],
    [4, 6, 12, 14, 20, 22, 28, 30, 5, 7, 13, 15, 21, 23, 29, 31],
    [32, 34, 40, 42, 48, 50, 56, 58, 33, 35, 41, 43, 49, 51, 57, 59],
    [36, 38, 44, 46, 52, 54, 60, 62, 37, 39, 45, 47, 53, 55, 61, 63],
    [64, 66, 72, 74, 80, 82, 88, 90, 65, 67, 73, 75, 81, 83, 89, 91],
    [68, 70, 76, 78, 84, 86, 92, 94, 69, 71, 77, 79, 85, 87, 93, 95],
    [96, 98, 104, 106, 112, 114, 120, 122, 97, 99, 105, 107, 113, 115, 121, 123],
    [100, 102, 108, 110, 116, 118, 124, 126, 101, 103, 109, 111, 117, 119, 125, 127],
];

/// Pixel order inside a PSMT8 block.
const COLUMN_TABLE_8: [[u8; 16]; 16] = [
    [0, 4, 16, 20, 32, 36, 48, 52, 2, 6, 18, 22, 34, 38, 50, 54],
    [8, 12, 24, 28, 40, 44, 56, 60, 10, 14, 26, 30, 42, 46, 58, 62],
    [33, 37, 49, 53, 1, 5, 17, 21, 35, 39, 51, 55, 3, 7, 19, 23],
    [41, 45, 57, 61, 9, 13, 25, 29, 43, 47, 59, 63, 11, 15, 27, 31],
    [96, 100, 112, 116, 64, 68, 80, 84, 98, 102, 114, 118, 66, 70, 82, 86],
    [104, 108, 120, 124, 72, 76, 88, 92, 106, 110, 122, 126, 74, 78, 90, 94],
    [65, 69, 81, 85, 97, 101, 113, 117, 67, 71, 83, 87, 99, 103, 115, 119],
    [73, 77, 89, 93, 105, 109, 121, 125, 75, 79, 91, 95, 107, 111, 123, 127],
    [128, 132, 144, 148, 160, 164, 176, 180, 130, 134, 146, 150, 162, 166, 178, 182],
    [136, 140, 152, 156, 168, 172, 184, 188, 138, 142, 154, 158, 170, 174, 186, 190],
    [161, 165, 177, 181, 129, 133, 145, 149, 163, 167, 179, 183, 131, 135, 147, 151],
    [169, 173, 185, 189, 137, 141, 153, 157, 171, 175, 187, 191, 139, 143, 155, 159],
    [224, 228, 240, 244, 192, 196, 208, 212, 226, 230, 242, 246, 194, 198, 210, 214],
    [232, 236, 248, 252, 200, 204, 216, 220, 234, 238, 250, 254, 202, 206, 218, 222],
    [193, 197, 209, 213, 225, 229, 241, 245, 195, 199, 211, 215, 227, 231, 243, 247],
    [201, 205, 217, 221, 233, 237, 249, 253, 203, 207, 219, 223, 235, 239, 251, 255],
];

/// Pixel order inside a PSMT4 block.
const COLUMN_TABLE_4: [[u16; 32]; 16] = [
    [
        0, 8, 32, 40, 64, 72, 96, 104, 2, 10, 34, 42, 66, 74, 98, 106, 4, 12, 36, 44, 68, 76, 100,
        108, 6, 14, 38, 46, 70, 78, 102, 110,
    ],
    [
        16, 24, 48, 56, 80, 88, 112, 120, 18, 26, 50, 58, 82, 90, 114, 122, 20, 28, 52, 60, 84, 92,
        116, 124, 22, 30, 54, 62, 86, 94, 118, 126,
    ],
    [
        65, 73, 97, 105, 1, 9, 33, 41, 67, 75, 99, 107, 3, 11, 35, 43, 69, 77, 101, 109, 5, 13, 37,
        45, 71, 79, 103, 111, 7, 15, 39, 47,
    ],
    [
        81, 89, 113, 121, 17, 25, 49, 57, 83, 91, 115, 123, 19, 27, 51, 59, 85, 93, 117, 125, 21,
        29, 53, 61, 87, 95, 119, 127, 23, 31, 55, 63,
    ],
    [
        192, 200, 224, 232, 128, 136, 160, 168, 194, 202, 226, 234, 130, 138, 162, 170, 196, 204,
        228, 236, 132, 140, 164, 172, 198, 206, 230, 238, 134, 142, 166, 174,
    ],
    [
        208, 216, 240, 248, 144, 152, 176, 184, 210, 218, 242, 250, 146, 154, 178, 186, 212, 220,
        244, 252, 148, 156, 180, 188, 214, 222, 246, 254, 150, 158, 182, 190,
    ],
    [
        129, 137, 161, 169, 193, 201, 225, 233, 131, 139, 163, 171, 195, 203, 227, 235, 133, 141,
        165, 173, 197, 205, 229, 237, 135, 143, 167, 175, 199, 207, 231, 239,
    ],
    [
        145, 153, 177, 185, 209, 217, 241, 249, 147, 155, 179, 187, 211, 219, 243, 251, 149, 157,
        181, 189, 213, 221, 245, 253, 151, 159, 183, 191, 215, 223, 247, 255,
    ],
    [
        256, 264, 288, 296, 320, 328, 352, 360, 258, 266, 290, 298, 322, 330, 354, 362, 260, 268,
        292, 300, 324, 332, 356, 364, 262, 270, 294, 302, 326, 334, 358, 366,
    ],
    [
        272, 280, 304, 312, 336, 344, 368, 376, 274, 282, 306, 314, 338, 346, 370, 378, 276, 284,
        308, 316, 340, 348, 372, 380, 278, 286, 310, 318, 342, 350, 374, 382,
    ],
    [
        321, 329, 353, 361, 257, 265, 289, 297, 323, 331, 355, 363, 259, 267, 291, 299, 325, 333,
        357, 365, 261, 269, 293, 301, 327, 335, 359, 367, 263, 271, 295, 303,
    ],
    [
        337, 345, 369, 377, 273, 281, 305, 313, 339, 347, 371, 379, 275, 283, 307, 315, 341, 349,
        373, 381, 277, 285, 309, 317, 343, 351, 375, 383, 279, 287, 311, 319,
    ],
    [
        448, 456, 480, 488, 384, 392, 416, 424, 450, 458, 482, 490, 386, 394, 418, 426, 452, 460,
        484, 492, 388, 396, 420, 428, 454, 462, 486, 494, 390, 398, 422, 430,
    ],
    [
        464, 472, 496, 504, 400, 408, 432, 440, 466, 474, 498, 506, 402, 410, 434, 442, 468, 476,
        500, 508, 404, 412, 436, 444, 470, 478, 502, 510, 406, 414, 438, 446,
    ],
    [
        385, 393, 417, 425, 449, 457, 481, 489, 387, 395, 419, 427, 451, 459, 483, 491, 389, 397,
        421, 429, 453, 461, 485, 493, 391, 399, 423, 431, 455, 463, 487, 495,
    ],
    [
        401, 409, 433, 441, 465, 473, 497, 505, 403, 411, 435, 443, 467, 475, 499, 507, 405, 413,
        437, 445, 469, 477, 501, 509, 407, 415, 439, 447, 471, 479, 503, 511,
    ],
];

/// XOR applied to block numbers of the Z formats.
const Z_BLOCK_XOR: u32 = 0x18;

/// [`Z_BLOCK_XOR`] applied to a PSMZ32 word address (64 words per block).
const Z32_XOR: usize = Z_BLOCK_XOR as usize * 64;

/// Word address of PSMCT32 pixel (`x`, `y`) in a buffer at block `base`
/// (256-byte units) that is `width` × 64 pixels wide.
#[inline]
pub fn address_32(base: u32, width: u32, x: u32, y: u32) -> usize {
    let page = (y >> 5) * width + (x >> 6);
    let block = u32::from(BLOCK_TABLE_32[((y >> 3) & 3) as usize][((x >> 3) & 7) as usize]);
    let column = u32::from(COLUMN_TABLE_32[(y & 7) as usize][(x & 7) as usize]);
    ((base + page * 32 + block) * 64 + column) as usize & (WORDS - 1)
}

/// Halfword address of a 16-bit pixel; `blocks` is the format's block order.
#[inline]
fn address_16(blocks: &[[u8; 4]; 8], base: u32, width: u32, x: u32, y: u32) -> usize {
    let page = (y >> 6) * width + (x >> 6);
    let block = u32::from(blocks[((y >> 3) & 7) as usize][((x >> 4) & 3) as usize]);
    let column = u32::from(COLUMN_TABLE_16[(y & 7) as usize][(x & 15) as usize]);
    ((base + page * 32 + block) * 128 + column) as usize & (WORDS * 2 - 1)
}

/// Byte address of a PSMT8 pixel (pages are two width units wide).
#[inline]
fn address_8(base: u32, width: u32, x: u32, y: u32) -> usize {
    let page = (y >> 6) * (width >> 1) + (x >> 7);
    let block = u32::from(BLOCK_TABLE_32[((y >> 4) & 3) as usize][((x >> 4) & 7) as usize]);
    let column = u32::from(COLUMN_TABLE_8[(y & 15) as usize][(x & 15) as usize]);
    ((base + page * 32 + block) * 256 + column) as usize & (WORDS * 4 - 1)
}

/// Nibble address of a PSMT4 pixel (pages are two width units wide).
#[inline]
fn address_4(base: u32, width: u32, x: u32, y: u32) -> usize {
    let page = (y >> 7) * (width >> 1) + (x >> 7);
    let block = u32::from(BLOCK_TABLE_16[((y >> 4) & 7) as usize][((x >> 5) & 3) as usize]);
    let column = u32::from(COLUMN_TABLE_4[(y & 15) as usize][(x & 31) as usize]);
    ((base + page * 32 + block) * 512 + column) as usize & (WORDS * 8 - 1)
}

/// Where a pixel lives: word index, bit shift and field mask.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Location {
    word: usize,
    shift: u32,
    mask: u32,
}

impl Location {
    /// Locates pixel (`x`, `y`) of `buffer`. Unknown formats behave as `CT32`.
    #[inline]
    fn of(buffer: Buffer, x: u32, y: u32) -> Self {
        let Buffer { base, width, psm } = buffer;
        let z = |unit: usize| (Z_BLOCK_XOR as usize) * unit;
        let half = |halfword: usize| Self {
            word: halfword >> 1,
            shift: (halfword as u32 & 1) * 16,
            mask: 0xffff,
        };
        let full = |word: usize, mask: u32| Self { word, shift: 0, mask };
        match psm {
            psm::CT24 => full(address_32(base, width, x, y), 0x00ff_ffff),
            psm::CT16 => half(address_16(&BLOCK_TABLE_16, base, width, x, y)),
            psm::CT16S => half(address_16(&BLOCK_TABLE_16S, base, width, x, y)),
            psm::T8 => {
                let byte = address_8(base, width, x, y);
                Self { word: byte >> 2, shift: (byte as u32 & 3) * 8, mask: 0xff }
            }
            psm::T4 => {
                let nibble = address_4(base, width, x, y);
                Self { word: nibble >> 3, shift: (nibble as u32 & 7) * 4, mask: 0xf }
            }
            psm::T8H => Self { shift: 24, mask: 0xff, ..full(address_32(base, width, x, y), 0) },
            psm::T4HL => Self { shift: 24, mask: 0xf, ..full(address_32(base, width, x, y), 0) },
            psm::T4HH => Self { shift: 28, mask: 0xf, ..full(address_32(base, width, x, y), 0) },
            psm::Z32 => full(address_32(base, width, x, y) ^ z(64), u32::MAX),
            psm::Z24 => full(address_32(base, width, x, y) ^ z(64), 0x00ff_ffff),
            psm::Z16 => half(address_16(&BLOCK_TABLE_16, base, width, x, y) ^ z(128)),
            psm::Z16S => half(address_16(&BLOCK_TABLE_16S, base, width, x, y) ^ z(128)),
            _ => full(address_32(base, width, x, y), u32::MAX),
        }
    }
}

/// A buffer in local memory.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Buffer {
    /// Base address in 256-byte blocks.
    pub base: u32,
    /// Width in units of 64 pixels (`FBW`, `TBW`, `DBW`, ...).
    pub width: u32,
    /// Pixel storage format.
    pub psm: u8,
}

/// The GS local memory.
#[derive(Clone)]
pub struct LocalMemory {
    words: Box<[u32]>,
}

impl Default for LocalMemory {
    fn default() -> Self {
        Self { words: vec![0; WORDS].into_boxed_slice() }
    }
}

impl std::fmt::Debug for LocalMemory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LocalMemory").finish_non_exhaustive()
    }
}

impl LocalMemory {
    /// Reads a PSMCT32 pixel.
    #[inline]
    pub fn read_32(&self, base: u32, width: u32, x: u32, y: u32) -> u32 {
        self.words[address_32(base, width, x, y)]
    }

    /// Reads a pixel of `buffer` in its storage format (e.g. a 16-bit
    /// 5:5:5:1 colour, a 4-bit index, 24 bits for `CT24`).
    #[inline]
    pub fn read(&self, buffer: Buffer, x: u32, y: u32) -> u32 {
        // Full-word formats (most frame and depth buffers) skip the
        // generic field extraction.
        if buffer.psm == psm::CT32 {
            return self.read_32(buffer.base, buffer.width, x, y);
        }
        if buffer.psm == psm::Z32 {
            return self.words[address_32(buffer.base, buffer.width, x, y) ^ Z32_XOR];
        }
        let at = Location::of(buffer, x, y);
        (self.words[at.word] >> at.shift) & at.mask
    }

    /// Writes a pixel of `buffer` in its storage format, leaving bits set
    /// in `keep` unchanged (`FBMSK`/`ZMSK`). Bits outside the format (the
    /// upper byte of `CT24`, the other pixels of a word) are never touched.
    #[inline]
    pub fn write(&mut self, buffer: Buffer, x: u32, y: u32, value: u32, keep: u32) {
        if buffer.psm == psm::CT32 || buffer.psm == psm::Z32 {
            let mut word = address_32(buffer.base, buffer.width, x, y);
            if buffer.psm == psm::Z32 {
                word ^= Z32_XOR;
            }
            let word = &mut self.words[word];
            *word = (*word & keep) | (value & !keep);
            return;
        }
        let at = Location::of(buffer, x, y);
        let field = (at.mask & !keep) << at.shift;
        let word = &mut self.words[at.word];
        *word = (*word & !field) | ((value << at.shift) & field);
    }

    /// Raw words (debuggers, save states).
    pub fn words(&self) -> &[u32] {
        &self.words
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_block_follows_the_column_table() {
        assert_eq!(address_32(0, 1, 0, 0), 0);
        assert_eq!(address_32(0, 1, 1, 0), 1);
        assert_eq!(address_32(0, 1, 2, 0), 4);
        assert_eq!(address_32(0, 1, 0, 1), 2);
        assert_eq!(address_32(0, 1, 7, 7), 63);
    }

    #[test]
    fn blocks_and_pages_are_swizzled() {
        assert_eq!(address_32(0, 1, 8, 0), 64, "block 1");
        assert_eq!(address_32(0, 1, 0, 8), 2 * 64, "block 2");
        assert_eq!(address_32(0, 1, 16, 0), 4 * 64, "block 4");
        assert_eq!(address_32(0, 1, 0, 32), 32 * 64, "next page row");
        assert_eq!(address_32(0, 2, 64, 0), 32 * 64, "second page across");
        assert_eq!(address_32(32, 1, 0, 0), 32 * 64, "base in blocks");
    }

    #[test]
    fn every_pixel_of_a_page_has_its_own_word() {
        let mut seen = vec![false; 2048];
        for y in 0..32 {
            for x in 0..64 {
                let address = address_32(0, 1, x, y);
                assert!(!seen[address], "({x}, {y}) collides");
                seen[address] = true;
            }
        }
    }

    #[test]
    fn writes_respect_mask_and_ct24_alpha() {
        let mut memory = LocalMemory::default();
        let ct32 = Buffer { base: 0, width: 1, psm: psm::CT32 };
        let ct24 = Buffer { psm: psm::CT24, ..ct32 };
        memory.write(ct32, 3, 4, 0x8040_2010, 0);
        assert_eq!(memory.read_32(0, 1, 3, 4), 0x8040_2010);
        memory.write(ct24, 3, 4, 0xffff_ffff, 0);
        assert_eq!(memory.read_32(0, 1, 3, 4), 0x80ff_ffff, "alpha kept");
        assert_eq!(memory.read(ct24, 3, 4), 0x00ff_ffff);
        memory.write(ct32, 3, 4, 0, 0xffff_0000);
        assert_eq!(memory.read_32(0, 1, 3, 4), 0x80ff_0000, "masked bits kept");
    }

    /// Every pixel of one page of `psm` (`w`×`h` pixels) maps to its own
    /// location and the page fills exactly 8 KiB.
    fn assert_page_is_a_permutation(psm: u8, w: u32, h: u32) {
        let buffer = Buffer { base: 0, width: 2, psm };
        let mut seen = std::collections::HashSet::new();
        for y in 0..h {
            for x in 0..w {
                let at = Location::of(buffer, x, y);
                assert!(at.word < 2048, "{psm:#x} ({x}, {y}) leaves the page");
                assert!(seen.insert((at.word, at.shift)), "{psm:#x} ({x}, {y}) collides");
            }
        }
    }

    #[test]
    fn every_format_fills_one_page_exactly() {
        assert_page_is_a_permutation(psm::CT16, 64, 64);
        assert_page_is_a_permutation(psm::CT16S, 64, 64);
        assert_page_is_a_permutation(psm::T8, 128, 64);
        assert_page_is_a_permutation(psm::T4, 128, 128);
        assert_page_is_a_permutation(psm::Z16, 64, 64);
    }

    #[test]
    fn small_formats_follow_pcsx2_addresses() {
        // Halfword/byte/nibble addresses from PCSX2's PixelAddress16/8/4.
        assert_eq!(address_16(&BLOCK_TABLE_16, 0, 1, 0, 0), 0);
        assert_eq!(address_16(&BLOCK_TABLE_16, 0, 1, 1, 0), 2);
        assert_eq!(address_16(&BLOCK_TABLE_16, 0, 1, 8, 0), 1);
        assert_eq!(address_16(&BLOCK_TABLE_16, 0, 1, 16, 0), 2 * 128, "block 2");
        assert_eq!(address_16(&BLOCK_TABLE_16S, 0, 1, 32, 0), 16 * 128, "16S block 16");
        assert_eq!(address_16(&BLOCK_TABLE_16, 0, 1, 0, 64), 32 * 128, "next page row");
        assert_eq!(address_8(0, 2, 1, 0), 4);
        assert_eq!(address_8(0, 2, 0, 2), 33);
        assert_eq!(address_8(0, 2, 8, 0), 2);
        assert_eq!(address_8(0, 2, 128, 0), 32 * 256, "pages are 128 wide");
        assert_eq!(address_4(0, 2, 1, 0), 8);
        assert_eq!(address_4(0, 2, 0, 128), 32 * 512, "pages are 128 high");
    }

    #[test]
    fn z_formats_xor_the_block_number() {
        let z32 = Buffer { base: 0, width: 1, psm: psm::Z32 };
        assert_eq!(Location::of(z32, 0, 0).word, 0x18 * 64);
        let z16 = Buffer { psm: psm::Z16, ..z32 };
        assert_eq!(Location::of(z16, 0, 0).word, 0x18 * 64);
    }

    #[test]
    fn packed_formats_share_words_without_clobbering() {
        let mut memory = LocalMemory::default();
        let t4 = Buffer { base: 0, width: 2, psm: psm::T4 };
        for x in 0..8 {
            memory.write(t4, x, 0, x + 1, 0);
        }
        assert!((0..8).all(|x| memory.read(t4, x, 0) == x + 1));
        let t8 = Buffer { psm: psm::T8, ..t4 };
        memory.write(t8, 5, 3, 0x1ab, 0);
        assert_eq!(memory.read(t8, 5, 3), 0xab, "truncated to the format");

        let ct32 = Buffer { base: 64, width: 1, psm: psm::CT32 };
        memory.write(ct32, 0, 0, 0x0012_3456, 0);
        memory.write(Buffer { psm: psm::T4HH, ..ct32 }, 0, 0, 0xc, 0);
        memory.write(Buffer { psm: psm::T4HL, ..ct32 }, 0, 0, 0x5, 0);
        assert_eq!(memory.read(ct32, 0, 0), 0xc512_3456);
        assert_eq!(memory.read(Buffer { psm: psm::T8H, ..ct32 }, 0, 0), 0xc5);
    }
}
