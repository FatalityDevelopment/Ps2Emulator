//! GS local memory: 4 MiB organised in 8 KiB pages of 32 blocks of 256 bytes.
//!
//! Pixels are not stored linearly: each pixel format has its own page,
//! block and column swizzle. Only PSMCT32/PSMCT24 (32-bit words) are
//! implemented so far; the tables are PCSX2's (`GSTables.cpp`).

/// Local memory size in 32-bit words (4 MiB).
pub const WORDS: usize = 1 << 20;

/// Pixel storage formats (`PSM`).
pub mod psm {
    /// 32-bit RGBA.
    pub const CT32: u8 = 0x00;
    /// 24-bit RGB (stored in 32-bit words, alpha untouched).
    pub const CT24: u8 = 0x01;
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
        memory.write_pixel(ct32, 3, 4, 0x8040_2010, 0);
        assert_eq!(memory.read_32(0, 1, 3, 4), 0x8040_2010);
        memory.write_pixel(ct24, 3, 4, 0x00ff_ffff, 0);
        assert_eq!(memory.read_32(0, 1, 3, 4), 0x80ff_ffff, "alpha kept");
        memory.write_pixel(ct32, 3, 4, 0, 0xffff_0000);
        assert_eq!(memory.read_32(0, 1, 3, 4), 0x80ff_0000, "masked bits kept");
    }
}
