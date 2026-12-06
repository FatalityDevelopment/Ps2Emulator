//! GS local memory: 4 MiB organised in 8 KiB pages of 32 blocks of 256 bytes.
//!
//! Pixels are not stored linearly: each pixel format has its own page,
//! block and column swizzle. Page sizes are 64×32 pixels (32-bit formats),
//! 64×64 (16-bit), 128×64 (8-bit) and 128×128 (4-bit); Z formats use the
//! colour swizzles with the block number XORed by 0x18. The tables are
//! PCSX2's (`GSTables.cpp`).

/// Local memory size in 32-bit words (4 MiB).
pub const WORDS: usize = 1 << 20;

/// The words of local memory. The fixed size lets masked indices skip
/// their bounds checks in pixel loops.
pub(crate) type Words = [u32; WORDS];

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

/// Word offset of every pixel inside a PSMCT32 page (64×32 pixels): the
/// block and column swizzles combined, so an address is one lookup.
static PAGE_32_TABLE: [[u16; 64]; 32] = {
    let mut table = [[0; 64]; 32];
    let mut y = 0;
    while y < 32 {
        let mut x = 0;
        while x < 64 {
            let block = BLOCK_TABLE_32[y >> 3][x >> 3] as u16;
            table[y][x] = block * 64 + COLUMN_TABLE_32[y & 7][x & 7] as u16;
            x += 1;
        }
        y += 1;
    }
    table
};

/// Halfword offsets inside a 16-bit page (64×64 pixels) with block order
/// `blocks`.
const fn page_16(blocks: &[[u8; 4]; 8]) -> [[u16; 64]; 64] {
    let mut table = [[0; 64]; 64];
    let mut y = 0;
    while y < 64 {
        let mut x = 0;
        while x < 64 {
            let block = blocks[y >> 3][x >> 4] as u16;
            table[y][x] = block * 128 + COLUMN_TABLE_16[y & 7][x & 15] as u16;
            x += 1;
        }
        y += 1;
    }
    table
}

static PAGE_16_TABLE: [[u16; 64]; 64] = page_16(&BLOCK_TABLE_16);
static PAGE_16S_TABLE: [[u16; 64]; 64] = page_16(&BLOCK_TABLE_16S);

/// Byte offsets inside a PSMT8 page (128×64 pixels).
static PAGE_8_TABLE: [[u16; 128]; 64] = {
    let mut table = [[0; 128]; 64];
    let mut y = 0;
    while y < 64 {
        let mut x = 0;
        while x < 128 {
            let block = BLOCK_TABLE_32[y >> 4][x >> 4] as u16;
            table[y][x] = block * 256 + COLUMN_TABLE_8[y & 15][x & 15] as u16;
            x += 1;
        }
        y += 1;
    }
    table
};

/// Nibble offsets inside a PSMT4 page (128×128 pixels).
static PAGE_4_TABLE: [[u16; 128]; 128] = {
    let mut table = [[0; 128]; 128];
    let mut y = 0;
    while y < 128 {
        let mut x = 0;
        while x < 128 {
            let block = BLOCK_TABLE_16[y >> 4][x >> 5] as u16;
            table[y][x] = block * 512 + COLUMN_TABLE_4[y & 15][x & 31];
            x += 1;
        }
        y += 1;
    }
    table
};

/// The index of the word holding pixel (`x`, `y`) of `buffer`.
pub fn word_address(buffer: Buffer, x: u32, y: u32) -> usize {
    Row::new(buffer, y).locate(x).0 & (WORDS - 1)
}

/// Word address of PSMCT32 pixel (`x`, `y`) in a buffer at block `base`
/// (256-byte units) that is `width` × 64 pixels wide.
#[inline(always)]
pub fn address_32(base: u32, width: u32, x: u32, y: u32) -> usize {
    let page = (y >> 5) * width + (x >> 6);
    let offset = u32::from(PAGE_32_TABLE[(y & 31) as usize][(x & 63) as usize]);
    ((base + page * 32) * 64 + offset) as usize & (WORDS - 1)
}

/// Halfword address of a 16-bit pixel; `table` is the format's page table.
#[inline(always)]
fn address_16(table: &[[u16; 64]; 64], base: u32, width: u32, x: u32, y: u32) -> usize {
    let page = (y >> 6) * width + (x >> 6);
    let offset = u32::from(table[(y & 63) as usize][(x & 63) as usize]);
    ((base + page * 32) * 128 + offset) as usize & (WORDS * 2 - 1)
}

/// Byte address of a PSMT8 pixel (pages are two width units wide).
#[inline(always)]
fn address_8(base: u32, width: u32, x: u32, y: u32) -> usize {
    let page = (y >> 6) * (width >> 1) + (x >> 7);
    let offset = u32::from(PAGE_8_TABLE[(y & 63) as usize][(x & 127) as usize]);
    ((base + page * 32) * 256 + offset) as usize & (WORDS * 4 - 1)
}

/// Nibble address of a PSMT4 pixel (pages are two width units wide).
#[inline(always)]
fn address_4(base: u32, width: u32, x: u32, y: u32) -> usize {
    let page = (y >> 7) * (width >> 1) + (x >> 7);
    let offset = u32::from(PAGE_4_TABLE[(y & 127) as usize][(x & 127) as usize]);
    ((base + page * 32) * 512 + offset) as usize & (WORDS * 8 - 1)
}

/// The pixels of one scanline of a buffer. Pixel loops create one per
/// line, which does the page arithmetic once, and are generic over the
/// implementation so that each compiles to code for its formats only.
pub(crate) trait Scanline: Copy {
    /// Line `y` of `buffer`.
    fn new(buffer: Buffer, y: u32) -> Self;

    /// Reads pixel `x` in the buffer's storage format.
    fn read(&self, words: &Words, x: u32) -> u32;

    /// Writes pixel `x`, leaving the bits set in `keep` (and everything
    /// outside the format's field) unchanged.
    fn write(&self, words: &mut Words, x: u32, value: u32, keep: u32);
}

/// A scanline of a buffer that stores one pixel per word: `CT32`, `CT24`,
/// `Z32` and `Z24`, the usual frame and depth formats. Knowing the layout
/// at compile time makes a pixel access a table lookup and a mask.
#[derive(Debug, Clone, Copy)]
pub(crate) struct WordRow {
    /// Word offsets of the line's pixels inside a page.
    offsets: &'static [u16; 64],
    /// Word address of the line's first page.
    base: u32,
    /// Block XOR of the Z formats, in words.
    xor: usize,
    /// Bits of the word that belong to the pixel.
    mask: u32,
}

impl WordRow {
    /// Whether buffers of format `psm` can be accessed through word rows.
    pub(crate) fn supports(psm: u8) -> bool {
        matches!(psm, psm::CT32 | psm::CT24 | psm::Z32 | psm::Z24)
    }

    #[inline(always)]
    fn locate(&self, x: u32) -> usize {
        let offset = u32::from(self.offsets[(x & 63) as usize]);
        // A page is 64 pixels wide and 2048 words long.
        ((self.base + ((x >> 6) << 11) + offset) as usize & (WORDS - 1)) ^ self.xor
    }
}

impl Scanline for WordRow {
    #[inline(always)]
    fn new(buffer: Buffer, y: u32) -> Self {
        let Buffer { base, width, psm } = buffer;
        Self {
            offsets: &PAGE_32_TABLE[(y & 31) as usize],
            base: (base + (y >> 5) * width * 32) * 64,
            xor: if matches!(psm, psm::Z32 | psm::Z24) { Z_BLOCK_XOR as usize * 64 } else { 0 },
            mask: if matches!(psm, psm::CT24 | psm::Z24) { 0x00ff_ffff } else { u32::MAX },
        }
    }

    #[inline(always)]
    fn read(&self, words: &Words, x: u32) -> u32 {
        words[self.locate(x)] & self.mask
    }

    #[inline(always)]
    fn write(&self, words: &mut Words, x: u32, value: u32, keep: u32) {
        let field = self.mask & !keep;
        let word = &mut words[self.locate(x)];
        *word = (*word & !field) | (value & field);
    }
}

/// A scanline of a buffer that stores 16-bit pixels, two to a word:
/// `CT16`, `CT16S`, `Z16` and `Z16S`. Games often pair a 32-bit frame with
/// a 16-bit depth buffer, so depth accesses get a layout known at compile
/// time too.
#[derive(Debug, Clone, Copy)]
pub(crate) struct HalfRow {
    /// Halfword offsets of the line's pixels inside a page.
    offsets: &'static [u16; 64],
    /// Halfword address of the line's first page.
    base: u32,
    /// Block XOR of the Z formats, in halfwords.
    xor: u32,
}

impl HalfRow {
    /// Whether buffers of format `psm` can be accessed through half rows.
    pub(crate) fn supports(psm: u8) -> bool {
        matches!(psm, psm::CT16 | psm::CT16S | psm::Z16 | psm::Z16S)
    }

    /// The word index and bit shift of pixel `x`.
    #[inline(always)]
    fn locate(&self, x: u32) -> (usize, u32) {
        let offset = u32::from(self.offsets[(x & 63) as usize]);
        // A page is 64 pixels wide and 4096 halfwords long.
        let half = ((self.base + ((x >> 6) << 12) + offset) & (WORDS as u32 * 2 - 1)) ^ self.xor;
        ((half >> 1) as usize & (WORDS - 1), (half & 1) * 16)
    }
}

impl Scanline for HalfRow {
    #[inline(always)]
    fn new(buffer: Buffer, y: u32) -> Self {
        let Buffer { base, width, psm } = buffer;
        let table =
            if matches!(psm, psm::CT16S | psm::Z16S) { &PAGE_16S_TABLE } else { &PAGE_16_TABLE };
        Self {
            offsets: &table[(y & 63) as usize],
            base: (base + (y >> 6) * width * 32) * 128,
            xor: if matches!(psm, psm::Z16 | psm::Z16S) { Z_BLOCK_XOR * 128 } else { 0 },
        }
    }

    #[inline(always)]
    fn read(&self, words: &Words, x: u32) -> u32 {
        let (word, shift) = self.locate(x);
        (words[word] >> shift) & 0xffff
    }

    #[inline(always)]
    fn write(&self, words: &mut Words, x: u32, value: u32, keep: u32) {
        let (word, shift) = self.locate(x);
        let field = (0xffff & !keep) << shift;
        let word = &mut words[word];
        *word = (*word & !field) | ((value << shift) & field);
    }
}

/// How a texture format stores its texels, for fetches at arbitrary
/// coordinates (one match instead of the general [`Row`] arithmetic).
#[derive(Debug, Clone, Copy)]
pub(crate) enum Texels {
    /// A field of a word: `CT32`, `CT24`, `T8H`, `T4HL`, `T4HH`.
    Word { shift: u32, mask: u32 },
    /// 16-bit colours with this page table.
    Half(&'static [[u16; 64]; 64]),
    /// `T8`.
    Byte,
    /// `T4`.
    Nibble,
    /// Anything else (depth formats used as textures).
    Other,
}

impl Texels {
    /// `CT16`'s layout, as a constant for code specialised to it.
    pub(crate) const CT16: Self = Self::Half(&PAGE_16_TABLE);

    /// The layout of format `psm`.
    pub(crate) fn of(psm: u8) -> Self {
        match psm {
            psm::CT32 => Self::Word { shift: 0, mask: u32::MAX },
            psm::CT24 => Self::Word { shift: 0, mask: 0x00ff_ffff },
            psm::T8H => Self::Word { shift: 24, mask: 0xff },
            psm::T4HL => Self::Word { shift: 24, mask: 0xf },
            psm::T4HH => Self::Word { shift: 28, mask: 0xf },
            psm::CT16 => Self::Half(&PAGE_16_TABLE),
            psm::CT16S => Self::Half(&PAGE_16S_TABLE),
            psm::T8 => Self::Byte,
            psm::T4 => Self::Nibble,
            _ => Self::Other,
        }
    }

    /// Reads texel (`x`, `y`) of `buffer`, whose format this layout is.
    #[inline(always)]
    pub(crate) fn read(self, words: &Words, buffer: Buffer, x: u32, y: u32) -> u32 {
        let Buffer { base, width, .. } = buffer;
        match self {
            Self::Word { shift, mask } => (words[address_32(base, width, x, y)] >> shift) & mask,
            Self::Half(table) => {
                let half = address_16(table, base, width, x, y);
                (words[half >> 1] >> ((half & 1) * 16)) & 0xffff
            }
            Self::Byte => {
                let byte = address_8(base, width, x, y);
                (words[byte >> 2] >> ((byte & 3) * 8)) & 0xff
            }
            Self::Nibble => {
                let nibble = address_4(base, width, x, y);
                (words[nibble >> 3] >> ((nibble & 7) * 4)) & 0xf
            }
            Self::Other => Row::new(buffer, y).read(words, x),
        }
    }
}

/// A line of a `T8` buffer, with the page arithmetic done once for all its
/// pixels (texture uploads are mostly `T8`).
#[derive(Clone, Copy)]
pub(crate) struct ByteRow {
    offsets: &'static [u16; 128],
    /// Byte address of the line's first page.
    base: u32,
}

impl ByteRow {
    /// Line `y` of `buffer` (a `T8` buffer).
    #[inline(always)]
    pub(crate) fn new(buffer: Buffer, y: u32) -> Self {
        let Buffer { base, width, .. } = buffer;
        Self {
            offsets: &PAGE_8_TABLE[(y & 63) as usize],
            base: (base + (y >> 6) * (width >> 1) * 32) * 256,
        }
    }

    /// The word and bit shift of pixel `x`: where `Row` puts it.
    #[cfg(test)]
    fn locate(&self, x: u32) -> (usize, u32) {
        let page = (x >> 7) * 32 * 256;
        let byte = (self.base + page + u32::from(self.offsets[(x & 127) as usize])) as usize
            & (WORDS * 4 - 1);
        (byte >> 2, (byte as u32 & 3) * 8)
    }

    /// Writes pixel `x` (one at a time: the reference for
    /// [`ByteRow::write_run`]).
    #[cfg(test)]
    pub(crate) fn write(&self, words: &mut Words, x: u32, value: u8) {
        let (word, shift) = self.locate(x);
        let word = &mut words[word];
        *word = (*word & !(0xff << shift)) | (u32::from(value) << shift);
    }

    /// Writes `values` to the pixels from `x` on: a page's worth of the
    /// line at a time, the page's address worked out once.
    pub(crate) fn write_run(&self, words: &mut Words, x: u32, values: &[u8]) {
        let (mut x, mut values) = (x, values);
        while !values.is_empty() {
            let page = self.base + (x >> 7) * 32 * 256;
            let start = (x & 127) as usize;
            let count = values.len().min(128 - start);
            let (now, rest) = values.split_at(count);
            for (&offset, &value) in self.offsets[start..start + count].iter().zip(now) {
                let byte = (page + u32::from(offset)) as usize & (WORDS * 4 - 1);
                let (word, shift) = (byte >> 2, (byte as u32 & 3) * 8);
                let word = &mut words[word];
                *word = (*word & !(0xff << shift)) | (u32::from(value) << shift);
            }
            x += count as u32;
            values = rest;
        }
    }
}

/// A page table: the offset of each pixel of a page, in the format's
/// storage units, row-major.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Table {
    /// 64 × 32 pixels (32-bit formats and the fields of 32-bit words).
    Page32,
    /// 64 × 64 pixels (`CT16`, `Z16`).
    Page16,
    /// 64 × 64 pixels (`CT16S`, `Z16S`).
    Page16S,
    /// 128 × 64 pixels (`T8`).
    Page8,
    /// 128 × 128 pixels (`T4`).
    Page4,
}

impl Table {
    /// Every table.
    pub const ALL: [Self; 5] =
        [Self::Page32, Self::Page16, Self::Page16S, Self::Page8, Self::Page4];

    /// The offsets, row-major.
    pub fn offsets(self) -> &'static [u16] {
        match self {
            Self::Page32 => PAGE_32_TABLE.as_flattened(),
            Self::Page16 => PAGE_16_TABLE.as_flattened(),
            Self::Page16S => PAGE_16S_TABLE.as_flattened(),
            Self::Page8 => PAGE_8_TABLE.as_flattened(),
            Self::Page4 => PAGE_4_TABLE.as_flattened(),
        }
    }
}

/// How a storage format lays its pixels out in local memory, as plain
/// data: what [`Row`] addresses pixels with, and what the GPU renderer's
/// shaders are given, so both address memory the same way.
///
/// Pixel (`x`, `y`) of a buffer at block `base`, `width` × 64 pixels wide,
/// is storage unit `(base + (y >> page_height_shift) · (width >>
/// width_shift) · 32) << (6 + unit_shift)`, plus `(x >> page_width_shift)
/// << (11 + unit_shift)`, plus the table's offset of (`x`, `y`) inside its
/// page; wrapped to memory and XORed with `xor`. A word holds `1 <<
/// unit_shift` units; the pixel is the `mask` bits at `shift` of its unit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Layout {
    /// The page table.
    pub table: Table,
    /// log2 of a page's width in pixels.
    pub page_width_shift: u32,
    /// log2 of a page's height in pixels.
    pub page_height_shift: u32,
    /// Pages a line of pages holds per 64-pixel width unit, as a shift
    /// (1 for the 8- and 4-bit formats, whose pages are 128 pixels wide).
    pub width_shift: u32,
    /// log2 of the storage units in a word (0 words ... 3 nibbles).
    pub unit_shift: u32,
    /// Block XOR of the Z formats, in storage units.
    pub xor: u32,
    /// Bit position of the pixel's field in its unit.
    pub shift: u32,
    /// The field's mask.
    pub mask: u32,
}

impl Layout {
    /// The layout of format `psm` (unknown formats as `CT32`).
    pub fn of(psm: u8) -> Self {
        let words = |shift: u32, mask: u32, z: bool| Self {
            table: Table::Page32,
            page_width_shift: 6,
            page_height_shift: 5,
            width_shift: 0,
            unit_shift: 0,
            xor: if z { Z_BLOCK_XOR << 6 } else { 0 },
            shift,
            mask,
        };
        let halfwords = |table: Table, z: bool| Self {
            table,
            page_width_shift: 6,
            page_height_shift: 6,
            width_shift: 0,
            unit_shift: 1,
            xor: if z { Z_BLOCK_XOR << 7 } else { 0 },
            shift: 0,
            mask: 0xffff,
        };
        match psm {
            psm::CT24 => words(0, 0x00ff_ffff, false),
            psm::CT16 => halfwords(Table::Page16, false),
            psm::CT16S => halfwords(Table::Page16S, false),
            psm::T8 => Self {
                table: Table::Page8,
                page_width_shift: 7,
                page_height_shift: 6,
                width_shift: 1,
                unit_shift: 2,
                xor: 0,
                shift: 0,
                mask: 0xff,
            },
            psm::T4 => Self {
                table: Table::Page4,
                page_width_shift: 7,
                page_height_shift: 7,
                width_shift: 1,
                unit_shift: 3,
                xor: 0,
                shift: 0,
                mask: 0xf,
            },
            psm::T8H => words(24, 0xff, false),
            psm::T4HL => words(24, 0xf, false),
            psm::T4HH => words(28, 0xf, false),
            psm::Z32 => words(0, u32::MAX, true),
            psm::Z24 => words(0, 0x00ff_ffff, true),
            psm::Z16 => halfwords(Table::Page16, true),
            psm::Z16S => halfwords(Table::Page16S, true),
            _ => words(0, u32::MAX, false),
        }
    }
}

/// A scanline of a buffer of any format. Addresses are in the format's
/// storage unit (words, halfwords, bytes or nibbles). Unknown formats
/// behave as `CT32`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Row {
    /// Offsets of the line's pixels inside a page, in storage units.
    offsets: &'static [u16],
    /// Address of the line's first page, in storage units.
    base: u32,
    /// log2 of the page width in pixels (6 or 7).
    page_shift: u32,
    /// log2 of the storage units per word (0 = words ... 3 = nibbles).
    unit_shift: u32,
    /// Block XOR of the Z formats, in storage units.
    xor: u32,
    /// Bit position of the field in its storage unit (`T8H`, `T4HL`, `T4HH`).
    shift: u32,
    /// Field mask.
    mask: u32,
}

impl Scanline for Row {
    #[inline(always)]
    fn new(buffer: Buffer, y: u32) -> Self {
        let Buffer { base, width, psm } = buffer;
        // (page table row, page width shift, page height shift, unit
        // shift, page columns per width unit shift)
        let words = |shift: u32, mask: u32, z: bool| {
            let offsets: &'static [u16] = &PAGE_32_TABLE[(y & 31) as usize];
            Self {
                offsets,
                base: (base + (y >> 5) * width * 32) * 64,
                page_shift: 6,
                unit_shift: 0,
                xor: if z { Z_BLOCK_XOR * 64 } else { 0 },
                shift,
                mask,
            }
        };
        let halfwords = |table: &'static [[u16; 64]; 64], z: bool| {
            let offsets: &'static [u16] = &table[(y & 63) as usize];
            Self {
                offsets,
                base: (base + (y >> 6) * width * 32) * 128,
                page_shift: 6,
                unit_shift: 1,
                xor: if z { Z_BLOCK_XOR * 128 } else { 0 },
                shift: 0,
                mask: 0xffff,
            }
        };
        match psm {
            psm::CT24 => words(0, 0x00ff_ffff, false),
            psm::CT16 => halfwords(&PAGE_16_TABLE, false),
            psm::CT16S => halfwords(&PAGE_16S_TABLE, false),
            psm::T8 => {
                let offsets: &'static [u16] = &PAGE_8_TABLE[(y & 63) as usize];
                Self {
                    offsets,
                    base: (base + (y >> 6) * (width >> 1) * 32) * 256,
                    page_shift: 7,
                    unit_shift: 2,
                    xor: 0,
                    shift: 0,
                    mask: 0xff,
                }
            }
            psm::T4 => {
                let offsets: &'static [u16] = &PAGE_4_TABLE[(y & 127) as usize];
                Self {
                    offsets,
                    base: (base + (y >> 7) * (width >> 1) * 32) * 512,
                    page_shift: 7,
                    unit_shift: 3,
                    xor: 0,
                    shift: 0,
                    mask: 0xf,
                }
            }
            psm::T8H => words(24, 0xff, false),
            psm::T4HL => words(24, 0xf, false),
            psm::T4HH => words(28, 0xf, false),
            psm::Z32 => words(0, u32::MAX, true),
            psm::Z24 => words(0, 0x00ff_ffff, true),
            psm::Z16 => halfwords(&PAGE_16_TABLE, true),
            psm::Z16S => halfwords(&PAGE_16S_TABLE, true),
            _ => words(0, u32::MAX, false),
        }
    }

    #[inline(always)]
    fn read(&self, words: &Words, x: u32) -> u32 {
        let (word, shift) = self.locate(x);
        (words[word & (WORDS - 1)] >> shift) & self.mask
    }

    #[inline(always)]
    fn write(&self, words: &mut Words, x: u32, value: u32, keep: u32) {
        let (word, shift) = self.locate(x);
        let field = (self.mask & !keep) << shift;
        let word = &mut words[word & (WORDS - 1)];
        *word = (*word & !field) | ((value << shift) & field);
    }
}

impl Row {
    /// The word index and bit shift of pixel `x`.
    #[inline(always)]
    fn locate(&self, x: u32) -> (usize, u32) {
        let page = x >> self.page_shift;
        let column = (x as usize) & (self.offsets.len() - 1);
        // A page is 2048 words.
        let unit = self.base + (page << (11 + self.unit_shift)) + u32::from(self.offsets[column]);
        let unit = (unit & ((WORDS as u32) << self.unit_shift).wrapping_sub(1)) ^ self.xor;
        let sub_unit = unit & ((1 << self.unit_shift) - 1);
        ((unit >> self.unit_shift) as usize, (sub_unit << (5 - self.unit_shift)) + self.shift)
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
    words: Box<Words>,
}

ps2_state::fields!(Buffer { base, width, psm });
ps2_state::fields!(LocalMemory { words });

impl Default for LocalMemory {
    fn default() -> Self {
        let words = vec![0; WORDS].into_boxed_slice();
        Self { words: words.try_into().expect("the vector has WORDS elements") }
    }
}

impl std::fmt::Debug for LocalMemory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LocalMemory").finish_non_exhaustive()
    }
}

impl LocalMemory {
    /// Reads a PSMCT32 pixel.
    #[inline(always)]
    pub fn read_32(&self, base: u32, width: u32, x: u32, y: u32) -> u32 {
        self.words[address_32(base, width, x, y)]
    }

    /// Reads a pixel of `buffer` in its storage format (e.g. a 16-bit
    /// 5:5:5:1 colour, a 4-bit index, 24 bits for `CT24`).
    #[inline(always)]
    pub fn read(&self, buffer: Buffer, x: u32, y: u32) -> u32 {
        Texels::of(buffer.psm).read(&self.words, buffer, x, y)
    }

    /// Writes a pixel of `buffer` in its storage format, leaving bits set
    /// in `keep` unchanged (`FBMSK`/`ZMSK`). Bits outside the format (the
    /// upper byte of `CT24`, the other pixels of a word) are never touched.
    #[inline(always)]
    pub fn write(&mut self, buffer: Buffer, x: u32, y: u32, value: u32, keep: u32) {
        Row::new(buffer, y).write(&mut self.words, x, value, keep);
    }

    /// The words, for pixel loops that address them through [`Scanline`]s.
    #[inline(always)]
    pub(crate) fn words_mut(&mut self) -> &mut Words {
        &mut self.words
    }

    /// The words at their fixed size, as texture sampling takes them.
    pub(crate) fn as_words(&self) -> &Words {
        &self.words
    }

    /// Raw words (debuggers, save states).
    pub fn words(&self) -> &[u32] {
        &self.words[..]
    }

    /// The raw words, writable: for a renderer that keeps memory elsewhere
    /// and brings parts of this copy up to date.
    pub fn raw_words_mut(&mut self) -> &mut [u32] {
        &mut self.words[..]
    }

    /// Replaces every word (tools comparing renderers, save states).
    ///
    /// # Panics
    ///
    /// If `words` is not exactly the size of local memory.
    pub fn load_words(&mut self, words: &[u32]) {
        self.words.copy_from_slice(words);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rows_follow_their_layouts() {
        let formats = [
            psm::CT32,
            psm::CT24,
            psm::CT16,
            psm::CT16S,
            psm::T8,
            psm::T4,
            psm::T8H,
            psm::T4HL,
            psm::T4HH,
            psm::Z32,
            psm::Z24,
            psm::Z16,
            psm::Z16S,
        ];
        for psm in formats {
            let layout = Layout::of(psm);
            for (base, width) in [(0, 1), (0x1234, 4), (0x3fc0, 10)] {
                let buffer = Buffer { base, width, psm };
                for y in (0..600).step_by(13) {
                    let row = Row::new(buffer, y);
                    let page_width = 1 << layout.page_width_shift;
                    let line = (y & ((1 << layout.page_height_shift) - 1)) as usize * page_width;
                    let pages = (y >> layout.page_height_shift) * (width >> layout.width_shift);
                    assert_eq!(row.offsets, &layout.table.offsets()[line..line + page_width]);
                    assert_eq!(row.base, (base + pages * 32) << (6 + layout.unit_shift));
                    let fields = (row.page_shift, row.unit_shift, row.xor, row.shift, row.mask);
                    let expected = (
                        layout.page_width_shift,
                        layout.unit_shift,
                        layout.xor,
                        layout.shift,
                        layout.mask,
                    );
                    assert_eq!(fields, expected, "format {psm:#x}");
                }
            }
        }
    }

    #[test]
    fn runs_of_a_byte_row_write_where_its_pixels_do() {
        for (base, width) in [(0, 2), (0x1234, 4), (0x3fc0, 10), (77, 1)] {
            let buffer = Buffer { base, width, psm: psm::T8 };
            let (mut a, mut b) = (LocalMemory::default(), LocalMemory::default());
            for y in (0..300).step_by(7) {
                let row = ByteRow::new(buffer, y);
                // Runs starting anywhere in a page and crossing pages.
                for (x, length) in [(0, 1), (3, 125), (127, 2), (200, 300), (511, 129)] {
                    let values: Vec<u8> = (0..length).map(|k| (k * 7 + y * 13) as u8).collect();
                    row.write_run(a.words_mut(), x, &values);
                    for (k, &value) in values.iter().enumerate() {
                        row.write(b.words_mut(), x + k as u32, value);
                    }
                }
            }
            assert!(a.words() == b.words(), "base {base:#x}, width {width}");
        }
    }

    #[test]
    fn byte_rows_write_where_t8_rows_do() {
        for (base, width) in [(0, 2), (0x1234, 4), (0x3fc0, 10), (77, 1)] {
            let buffer = Buffer { base, width, psm: psm::T8 };
            let (mut a, mut b) = (LocalMemory::default(), LocalMemory::default());
            for y in (0..300).step_by(7) {
                let row = ByteRow::new(buffer, y);
                for x in (0..700).step_by(5) {
                    let value = (x * 7 + y * 13) as u8;
                    row.write(a.words_mut(), x, value);
                    b.write(buffer, x, y, u32::from(value), 0);
                }
            }
            assert!(a.words() == b.words(), "base {base:#x}, width {width}");
        }
    }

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
                let (word, shift) = Row::new(buffer, y).locate(x);
                assert!(word < 2048, "{psm:#x} ({x}, {y}) leaves the page");
                assert!(seen.insert((word, shift)), "{psm:#x} ({x}, {y}) collides");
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
        assert_eq!(address_16(&PAGE_16_TABLE, 0, 1, 0, 0), 0);
        assert_eq!(address_16(&PAGE_16_TABLE, 0, 1, 1, 0), 2);
        assert_eq!(address_16(&PAGE_16_TABLE, 0, 1, 8, 0), 1);
        assert_eq!(address_16(&PAGE_16_TABLE, 0, 1, 16, 0), 2 * 128, "block 2");
        assert_eq!(address_16(&PAGE_16S_TABLE, 0, 1, 32, 0), 16 * 128, "16S block 16");
        assert_eq!(address_16(&PAGE_16_TABLE, 0, 1, 0, 64), 32 * 128, "next page row");
        assert_eq!(address_8(0, 2, 1, 0), 4);
        assert_eq!(address_8(0, 2, 0, 2), 33);
        assert_eq!(address_8(0, 2, 8, 0), 2);
        assert_eq!(address_8(0, 2, 128, 0), 32 * 256, "pages are 128 wide");
        assert_eq!(address_4(0, 2, 1, 0), 8);
        assert_eq!(address_4(0, 2, 0, 128), 32 * 512, "pages are 128 high");
    }

    /// Rows must agree with the per-format address functions everywhere,
    /// including across pages and for wrapped addresses.
    #[test]
    fn rows_match_the_address_functions() {
        let units = |psm: u8, x: u32, y: u32| {
            let buffer = Buffer { base: 0x3f00, width: 10, psm };
            let (word, shift) = Row::new(buffer, y).locate(x);
            (word, shift)
        };
        for (x, y) in [(0, 0), (1, 0), (63, 31), (64, 32), (129, 77), (640, 447), (1023, 1023)] {
            let word = address_32(0x3f00, 10, x, y);
            assert_eq!(units(psm::CT32, x, y), (word, 0));
            assert_eq!(units(psm::T4HH, x, y), (word, 28));
            assert_eq!(units(psm::Z24, x, y), (word ^ (0x18 * 64), 0));
            let half = address_16(&PAGE_16S_TABLE, 0x3f00, 10, x, y);
            assert_eq!(units(psm::CT16S, x, y), (half >> 1, (half as u32 & 1) * 16));
            let half = address_16(&PAGE_16_TABLE, 0x3f00, 10, x, y) ^ (0x18 * 128);
            assert_eq!(units(psm::Z16, x, y), (half >> 1, (half as u32 & 1) * 16));
            let byte = address_8(0x3f00, 10, x, y);
            assert_eq!(units(psm::T8, x, y), (byte >> 2, (byte as u32 & 3) * 8));
            let nibble = address_4(0x3f00, 10, x, y);
            assert_eq!(units(psm::T4, x, y), (nibble >> 3, (nibble as u32 & 7) * 4));
        }
    }

    #[test]
    fn word_rows_and_texel_layouts_match_rows() {
        let mut memory = LocalMemory::default();
        for (n, word) in memory.words_mut().iter_mut().enumerate() {
            *word = (n as u32).wrapping_mul(0x9e37_79b9);
        }
        let formats = [psm::CT32, psm::CT24, psm::Z32, psm::Z24];
        let textures = [psm::CT16, psm::CT16S, psm::T8, psm::T4, psm::T8H, psm::T4HL, psm::T4HH];
        for (x, y) in [(0, 0), (63, 31), (64, 32), (129, 77), (639, 447), (1023, 1023)] {
            for psm in formats.into_iter().chain(textures).chain([psm::Z16]) {
                let buffer = Buffer { base: 0x2f40, width: 10, psm };
                let expected = Row::new(buffer, y).read(memory.as_words(), x);
                assert_eq!(Texels::of(psm).read(memory.as_words(), buffer, x, y), expected);
                if WordRow::supports(psm) {
                    assert_eq!(WordRow::new(buffer, y).read(memory.as_words(), x), expected);
                }
            }
        }
        // Writes keep the masked bits and the byte outside 24-bit formats.
        let z24 = Buffer { base: 0, width: 1, psm: psm::Z24 };
        let before = Row::new(z24, 3).read(memory.as_words(), 5);
        let upper = memory.words()[Row::new(z24, 3).locate(5).0] & 0xff00_0000;
        WordRow::new(z24, 3).write(memory.words_mut(), 5, 0xffff_ffff, 0x0000_ff00);
        assert_eq!(memory.read(z24, 5, 3), 0x00ff_00ff | (before & 0xff00));
        assert_eq!(memory.words()[Row::new(z24, 3).locate(5).0] & 0xff00_0000, upper);
    }

    #[test]
    fn z_formats_xor_the_block_number() {
        let z32 = Buffer { base: 0, width: 1, psm: psm::Z32 };
        assert_eq!(Row::new(z32, 0).locate(0).0, 0x18 * 64);
        let z16 = Buffer { psm: psm::Z16, ..z32 };
        assert_eq!(Row::new(z16, 0).locate(0).0, 0x18 * 64);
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
