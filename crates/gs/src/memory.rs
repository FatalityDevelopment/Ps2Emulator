//! GS local memory: 4 MiB organised in 8 KiB pages of 32 blocks of 256 bytes.
//!
//! Pixels are not stored linearly: each pixel format has its own page,
//! block and column swizzle (PCSX2's `GSTables.cpp`). PSMCT32 has a table
//! fast path ([`address_32`]); every format, including 16/8/4-bit colour,
//! the 8H/4HL/4HH high-bit index modes and the Z formats, goes through
//! [`LocalMemory::read`]/[`LocalMemory::write`], whose layouts are the
//! same tables written as bit permutations (unit tests check entries).

/// Local memory size in 32-bit words (4 MiB).
pub const WORDS: usize = 1 << 20;

/// Pixel storage formats (`PSM`).
pub mod psm {
    /// 32-bit RGBA.
    pub const CT32: u8 = 0x00;
    /// 24-bit RGB (stored in 32-bit words, alpha untouched).
    pub const CT24: u8 = 0x01;
    /// 16-bit RGBA5551.
    pub const CT16: u8 = 0x02;
    /// 16-bit RGBA5551, alternate block arrangement.
    pub const CT16S: u8 = 0x0a;
    /// 8-bit CLUT index.
    pub const T8: u8 = 0x13;
    /// 4-bit CLUT index.
    pub const T4: u8 = 0x14;
    /// 8-bit index in bits 24–31 of a 32-bit pixel.
    pub const T8H: u8 = 0x1b;
    /// 4-bit index in bits 24–27 of a 32-bit pixel.
    pub const T4HL: u8 = 0x24;
    /// 4-bit index in bits 28–31 of a 32-bit pixel.
    pub const T4HH: u8 = 0x2c;
    /// 32-bit depth.
    pub const Z32: u8 = 0x30;
    /// 24-bit depth.
    pub const Z24: u8 = 0x31;
    /// 16-bit depth.
    pub const Z16: u8 = 0x32;
    /// 16-bit depth, alternate block arrangement.
    pub const Z16S: u8 = 0x3a;

    /// Bits per pixel in host transfers; `None` for unassigned codes.
    pub fn bits(psm: u8) -> Option<u32> {
        Some(match psm {
            CT32 | Z32 => 32,
            CT24 | Z24 => 24,
            CT16 | CT16S | Z16 | Z16S => 16,
            T8 | T8H => 8,
            T4 | T4HL | T4HH => 4,
            _ => return None,
        })
    }
}

/// Whether `format` is a 16-bit colour format (RGBA5551).
pub fn is_16_bit_colour(format: u8) -> bool {
    matches!(format, psm::CT16 | psm::CT16S)
}

/// Packs RGBA8888 into RGBA5551 (top bits of each channel, alpha bit 7).
pub fn pack_5551(rgba: u32) -> u32 {
    let channel = |shift: u32| ((rgba >> (shift + 3)) & 0x1f) << (shift / 8 * 5);
    channel(0) | channel(8) | channel(16) | ((rgba >> 31) << 15)
}

/// Expands RGBA5551 to RGBA8888 (channels shifted up, alpha 0 or 0x80).
pub fn expand_5551(value: u32) -> u32 {
    let channel = |n: u32| ((value >> (5 * n)) & 0x1f) << 3 << (8 * n);
    channel(0) | channel(1) | channel(2) | ((value >> 15) & 1) << 31
}

/// Memory arrangements shared by groups of formats.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Layout {
    P32,
    Z32,
    P16,
    P16s,
    Z16,
    Z16s,
    P8,
    P4,
}

/// How a format is stored: its layout and the bits of the stored unit
/// (word, halfword, byte or nibble) it owns as (shift, mask).
fn storage(format: u8) -> Option<(Layout, u32, u32)> {
    Some(match format {
        psm::CT32 => (Layout::P32, 0, u32::MAX),
        psm::CT24 => (Layout::P32, 0, 0x00ff_ffff),
        psm::T8H => (Layout::P32, 24, 0xff),
        psm::T4HL => (Layout::P32, 24, 0xf),
        psm::T4HH => (Layout::P32, 28, 0xf),
        psm::Z32 => (Layout::Z32, 0, u32::MAX),
        psm::Z24 => (Layout::Z32, 0, 0x00ff_ffff),
        psm::CT16 => (Layout::P16, 0, 0xffff),
        psm::CT16S => (Layout::P16s, 0, 0xffff),
        psm::Z16 => (Layout::Z16, 0, 0xffff),
        psm::Z16S => (Layout::Z16s, 0, 0xffff),
        psm::T8 => (Layout::P8, 0, 0xff),
        psm::T4 => (Layout::P4, 0, 0xf),
        _ => return None,
    })
}

impl Layout {
    /// (page width, page height, block width, block height) in pixels.
    fn geometry(self) -> (u32, u32, u32, u32) {
        match self {
            Self::P32 | Self::Z32 => (64, 32, 8, 8),
            Self::P16 | Self::P16s | Self::Z16 | Self::Z16s => (64, 64, 16, 8),
            Self::P8 => (128, 64, 16, 16),
            Self::P4 => (128, 128, 32, 16),
        }
    }

    /// Stored unit size in bits.
    fn unit_bits(self) -> u32 {
        match self {
            Self::P32 | Self::Z32 => 32,
            Self::P16 | Self::P16s | Self::Z16 | Self::Z16s => 16,
            Self::P8 => 8,
            Self::P4 => 4,
        }
    }

    /// Block number within a page for block coordinates (`bx`, `by`).
    fn block_in_page(self, bx: u32, by: u32) -> u32 {
        let bit = |v: u32, n: u32| (v >> n) & 1;
        match self {
            // 8 × 4 blocks.
            Self::P32 | Self::Z32 | Self::P8 => {
                bit(bx, 0) | bit(by, 0) << 1 | bit(bx, 1) << 2 | bit(by, 1) << 3 | bit(bx, 2) << 4
            }
            // 4 × 8 blocks.
            Self::P16 | Self::Z16 | Self::P4 => {
                bit(by, 0) | bit(bx, 0) << 1 | bit(by, 1) << 2 | bit(bx, 1) << 3 | bit(by, 2) << 4
            }
            Self::P16s | Self::Z16s => {
                bit(by, 0) | bit(bx, 0) << 1 | bit(by, 2) << 2 | bit(by, 1) << 3 | bit(bx, 1) << 4
            }
        }
    }

    /// Depth formats flip block-number bits 3 and 4.
    fn block_xor(self) -> u32 {
        match self {
            Self::Z32 | Self::Z16 | Self::Z16s => 0x18,
            _ => 0,
        }
    }

    /// Unit index of pixel (`x`, `y`) inside its block.
    fn index_in_block(self, x: u32, y: u32) -> u32 {
        let bit = |v: u32, n: u32| (v >> n) & 1;
        match self {
            Self::P32 | Self::Z32 => {
                bit(x, 0) | bit(y, 0) << 1 | bit(x, 1) << 2 | bit(x, 2) << 3 | (y >> 1) << 4
            }
            Self::P16 | Self::P16s | Self::Z16 | Self::Z16s => {
                bit(x, 3)
                    | bit(x, 0) << 1
                    | bit(y, 0) << 2
                    | bit(x, 1) << 3
                    | bit(x, 2) << 4
                    | (y >> 1) << 5
            }
            // In 8- and 4-bit columns, x bit 2 flips with y bits 1 and 2.
            Self::P8 => {
                bit(y, 1)
                    | bit(x, 3) << 1
                    | bit(x, 0) << 2
                    | bit(y, 0) << 3
                    | bit(x, 1) << 4
                    | (bit(x, 2) ^ bit(y, 1) ^ bit(y, 2)) << 5
                    | (y >> 2) << 6
            }
            Self::P4 => {
                bit(y, 1)
                    | bit(x, 3) << 1
                    | bit(x, 4) << 2
                    | bit(x, 0) << 3
                    | bit(y, 0) << 4
                    | bit(x, 1) << 5
                    | (bit(x, 2) ^ bit(y, 1) ^ bit(y, 2)) << 6
                    | (y >> 2) << 7
            }
        }
    }

    /// Bit address of pixel (`x`, `y`) in a buffer at block `base`,
    /// `width` × 64 pixels wide. Coordinates wrap at 2048.
    fn bit_address(self, base: u32, width: u32, x: u32, y: u32) -> usize {
        let (x, y) = (x & 0x7ff, y & 0x7ff);
        let (page_w, page_h, block_w, block_h) = self.geometry();
        // 8- and 4-bit pages are 128 wide; the width still counts 64 pixels.
        let pages_wide = (width * 64 / page_w).max(1);
        let page = (y / page_h) * pages_wide + x / page_w;
        let in_page = self.block_in_page((x % page_w) / block_w, (y % page_h) / block_h);
        let block = (base + page * 32 + in_page) ^ self.block_xor();
        let index = self.index_in_block(x % block_w, y % block_h);
        (block as usize * 2048 + (index * self.unit_bits()) as usize) % (WORDS * 32)
    }
}

/// Block order inside a PSMCT32 page (8×4 blocks of 8×8 pixels).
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

/// Word address of PSMCT32 pixel (`x`, `y`) in a buffer at block `base`
/// (256-byte units) that is `width` × 64 pixels wide.
#[inline]
pub fn address_32(base: u32, width: u32, x: u32, y: u32) -> usize {
    let page = (y >> 5) * width.max(1) + (x >> 6);
    let block = u32::from(BLOCK_TABLE_32[((y >> 3) & 3) as usize][((x >> 3) & 7) as usize]);
    let column = u32::from(COLUMN_TABLE_32[(y & 7) as usize][(x & 7) as usize]);
    ((base + page * 32 + block) * 64 + column) as usize & (WORDS - 1)
}

/// A buffer in local memory.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Buffer {
    /// Base address in 256-byte blocks.
    pub base: u32,
    /// Width in units of 64 pixels.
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

    /// Writes a pixel into `buffer` (CT32, or CT24 keeping the stored
    /// alpha), leaving bits set in `mask` unchanged.
    #[inline]
    pub fn write_pixel(&mut self, buffer: Buffer, x: u32, y: u32, value: u32, mask: u32) {
        let mask = if buffer.psm == psm::CT24 { mask | 0xff00_0000 } else { mask };
        let word = &mut self.words[address_32(buffer.base, buffer.width, x, y)];
        *word = (*word & mask) | (value & !mask);
    }

    /// Reads pixel (`x`, `y`) of `buffer` in any format: the bits the
    /// format owns, shifted down (0 for unknown formats).
    pub fn read(&self, buffer: Buffer, x: u32, y: u32) -> u32 {
        let Some((layout, shift, mask)) = storage(buffer.psm) else { return 0 };
        let (word, unit_shift, unit_mask) = Self::unit(layout, buffer, x, y);
        ((self.words[word] >> unit_shift) & unit_mask) >> shift & mask
    }

    /// Writes pixel (`x`, `y`) of `buffer` in any format, leaving bits the
    /// format does not own untouched (unknown formats are ignored).
    pub fn write(&mut self, buffer: Buffer, x: u32, y: u32, value: u32) {
        let Some((layout, shift, mask)) = storage(buffer.psm) else { return };
        let (word, unit_shift, _) = Self::unit(layout, buffer, x, y);
        let owned = mask << shift << unit_shift;
        let stored = &mut self.words[word];
        *stored = (*stored & !owned) | ((value & mask) << shift << unit_shift & owned);
    }

    /// Word index, bit shift and mask of the unit holding a pixel.
    fn unit(layout: Layout, buffer: Buffer, x: u32, y: u32) -> (usize, u32, u32) {
        let bits = layout.bit_address(buffer.base, buffer.width, x, y);
        let unit_bits = layout.unit_bits();
        let unit_mask = if unit_bits == 32 { u32::MAX } else { (1 << unit_bits) - 1 };
        (bits / 32, (bits % 32) as u32, unit_mask)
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

    /// Units of `layout` along row `y` of a block, from x = 0.
    fn row(layout: Layout, y: u32, width: u32) -> Vec<u32> {
        (0..width).map(|x| layout.index_in_block(x, y)).collect()
    }

    #[test]
    fn column_layouts_match_the_hardware_tables() {
        for y in 0..8 {
            let table: Vec<u32> =
                COLUMN_TABLE_32[y as usize].iter().map(|&v| u32::from(v)).collect();
            assert_eq!(row(Layout::P32, y, 8), table);
        }
        assert_eq!(
            row(Layout::P16, 3, 16),
            [36, 38, 44, 46, 52, 54, 60, 62, 37, 39, 45, 47, 53, 55, 61, 63]
        );
        assert_eq!(
            row(Layout::P8, 2, 16),
            [33, 37, 49, 53, 1, 5, 17, 21, 35, 39, 51, 55, 3, 7, 19, 23]
        );
        assert_eq!(
            row(Layout::P8, 6, 16),
            [65, 69, 81, 85, 97, 101, 113, 117, 67, 71, 83, 87, 99, 103, 115, 119]
        );
        assert_eq!(row(Layout::P8, 15, 4), [201, 205, 217, 221]);
        assert_eq!(row(Layout::P4, 2, 8), [65, 73, 97, 105, 1, 9, 33, 41]);
        assert_eq!(row(Layout::P4, 4, 8), [192, 200, 224, 232, 128, 136, 160, 168]);
        assert_eq!(&row(Layout::P4, 0, 32)[24..], [6, 14, 38, 46, 70, 78, 102, 110]);
    }

    #[test]
    fn block_layouts_match_the_hardware_tables() {
        for by in 0..4 {
            for bx in 0..8 {
                let table = u32::from(BLOCK_TABLE_32[by as usize][bx as usize]);
                assert_eq!(Layout::P32.block_in_page(bx, by), table);
            }
        }
        let grid = |layout: Layout| -> Vec<u32> {
            (0..8).flat_map(|by| (0..4).map(move |bx| layout.block_in_page(bx, by))).collect()
        };
        assert_eq!(grid(Layout::P16)[20..28], [17, 19, 25, 27, 20, 22, 28, 30]);
        assert_eq!(grid(Layout::P16s)[8..20], [8, 10, 24, 26, 9, 11, 25, 27, 4, 6, 20, 22]);
    }

    #[test]
    fn generic_ct32_matches_the_fast_path() {
        for (x, y) in [(0, 0), (13, 7), (70, 40), (127, 63)] {
            let bits = Layout::P32.bit_address(4, 2, x, y);
            assert_eq!(bits / 32, address_32(4, 2, x, y));
        }
        assert_eq!(Layout::Z32.bit_address(0, 1, 0, 0), 0x18 * 2048, "Z flips blocks");
        assert_eq!(Layout::P8.bit_address(0, 2, 0, 64), 32 * 2048, "T8 page is 128 wide");
    }

    #[test]
    fn every_format_round_trips_and_keeps_foreign_bits() {
        let mut memory = LocalMemory::default();
        let buffer = |psm| Buffer { base: 0x100, width: 2, psm };
        memory.write(buffer(psm::CT32), 13, 7, 0x8899_aabb);
        memory.write(buffer(psm::CT24), 13, 7, 0x0011_2233);
        memory.write(buffer(psm::T8H), 13, 7, 0x44);
        memory.write(buffer(psm::T4HL), 13, 7, 0x5);
        assert_eq!(memory.read(buffer(psm::CT32), 13, 7), 0x4511_2233);
        assert_eq!(memory.read(buffer(psm::T4HH), 13, 7), 0x4);

        memory.write(buffer(psm::T4), 0, 0, 0x3);
        memory.write(buffer(psm::T4), 1, 0, 0xc);
        assert_eq!(
            [memory.read(buffer(psm::T4), 0, 0), memory.read(buffer(psm::T4), 1, 0)],
            [3, 0xc]
        );
        memory.write(buffer(psm::CT16), 5, 5, 0x1_2345);
        assert_eq!(memory.read(buffer(psm::CT16), 5, 5), 0x2345);
        memory.write(buffer(psm::Z16S), 9, 3, 0xbeef);
        assert_eq!(memory.read(buffer(psm::Z16S), 9, 3), 0xbeef);
        assert_eq!(memory.read(buffer(0x3f), 0, 0), 0, "unknown format");
    }

    #[test]
    fn rgba5551_conversions() {
        assert_eq!(pack_5551(0x80ff_08f8), 0x8000 | 0x1f << 10 | 1 << 5 | 0x1f);
        assert_eq!(expand_5551(0x8000 | 0x1f << 10 | 1 << 5 | 0x1f), 0x80f8_08f8);
        assert_eq!(pack_5551(0x7f07_0707), 0, "low bits and alpha < 0x80 drop");
    }

    #[test]
    fn writes_respect_mask_and_ct24_alpha() {
        let mut memory = LocalMemory::default();
        let ct32 = Buffer { base: 0, width: 1, psm: psm::CT32 };
        let ct24 = Buffer { psm: psm::CT24, ..ct32 };
        memory.write_pixel(ct32, 3, 4, 0x8040_2010, 0);
        assert_eq!(memory.read_32(0, 1, 3, 4), 0x8040_2010);
        memory.write_pixel(ct24, 3, 4, 0x00ff_ffff, 0);
        assert_eq!(memory.read_32(0, 1, 3, 4), 0x80ff_ffff, "alpha kept");
        memory.write_pixel(ct32, 3, 4, 0, 0xffff_0000);
        assert_eq!(memory.read_32(0, 1, 3, 4), 0x80ff_0000, "masked bits kept");
    }
}
