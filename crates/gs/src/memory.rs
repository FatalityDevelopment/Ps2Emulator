//! GS local memory: 4 MiB of swizzled VRAM.
//!
//! Memory is organised in 8 KiB pages of 32 blocks of 256 bytes; a block
//! is 4 columns of 64 bytes. Each pixel storage mode (PSM) lays pixels out
//! differently inside that hierarchy, so a buffer is addressed by its base
//! block (`BP`, units of 256 bytes), its width (`BW`, units of 64 pixels)
//! and a PSM. The block and column arrangements below are the hardware
//! layouts tabulated in PCSX2's `GSTables.cpp`, written as bit
//! permutations; the unit tests check them against entries of those
//! tables.

/// VRAM size in bytes.
pub const VRAM_SIZE: usize = 4 * 1024 * 1024;
/// Blocks in VRAM (block numbers wrap here).
const BLOCKS: u32 = (VRAM_SIZE / 256) as u32;

/// Pixel storage modes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Psm {
    /// 32-bit colour.
    Ct32,
    /// 24-bit colour (upper byte of each 32-bit pixel untouched).
    Ct24,
    /// 16-bit colour.
    Ct16,
    /// 16-bit colour, alternate block arrangement.
    Ct16s,
    /// 8-bit index.
    T8,
    /// 4-bit index.
    T4,
    /// 8-bit index in bits 24–31 of a 32-bit pixel.
    T8h,
    /// 4-bit index in bits 24–27 of a 32-bit pixel.
    T4hl,
    /// 4-bit index in bits 28–31 of a 32-bit pixel.
    T4hh,
    /// 32-bit depth.
    Z32,
    /// 24-bit depth.
    Z24,
    /// 16-bit depth.
    Z16,
    /// 16-bit depth, alternate block arrangement.
    Z16s,
}

impl Psm {
    /// Decodes a 6-bit PSM field; `None` for unassigned codes.
    pub fn from_bits(bits: u64) -> Option<Self> {
        Some(match bits & 0x3f {
            0x00 => Self::Ct32,
            0x01 => Self::Ct24,
            0x02 => Self::Ct16,
            0x0a => Self::Ct16s,
            0x13 => Self::T8,
            0x14 => Self::T4,
            0x1b => Self::T8h,
            0x24 => Self::T4hl,
            0x2c => Self::T4hh,
            0x30 => Self::Z32,
            0x31 => Self::Z24,
            0x32 => Self::Z16,
            0x3a => Self::Z16s,
            _ => return None,
        })
    }

    /// Bits per pixel in a host transfer.
    pub fn transfer_bits(self) -> u32 {
        match self {
            Self::Ct32 | Self::Z32 => 32,
            Self::Ct24 | Self::Z24 => 24,
            Self::Ct16 | Self::Ct16s | Self::Z16 | Self::Z16s => 16,
            Self::T8 | Self::T8h => 8,
            Self::T4 | Self::T4hl | Self::T4hh => 4,
        }
    }

    /// The memory layout this mode is stored with.
    fn layout(self) -> Layout {
        match self {
            Self::Ct32 | Self::Ct24 | Self::T8h | Self::T4hl | Self::T4hh => Layout::P32,
            Self::Z32 | Self::Z24 => Layout::Z32,
            Self::Ct16 => Layout::P16,
            Self::Ct16s => Layout::P16s,
            Self::Z16 => Layout::Z16,
            Self::Z16s => Layout::Z16s,
            Self::T8 => Layout::P8,
            Self::T4 => Layout::P4,
        }
    }

    /// Bits of the stored unit (32-bit word, halfword, byte, nibble) this
    /// mode owns: (shift, mask).
    fn field(self) -> (u32, u32) {
        match self {
            Self::Ct24 | Self::Z24 => (0, 0x00ff_ffff),
            Self::T8h => (24, 0xff),
            Self::T4hl => (24, 0xf),
            Self::T4hh => (28, 0xf),
            Self::Ct16 | Self::Ct16s | Self::Z16 | Self::Z16s => (0, 0xffff),
            Self::T8 => (0, 0xff),
            Self::T4 => (0, 0xf),
            Self::Ct32 | Self::Z32 => (0, u32::MAX),
        }
    }
}

/// Distinct memory arrangements.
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

    /// Block number within a page for block coordinates (bx, by).
    fn block_in_page(self, bx: u32, by: u32) -> u32 {
        let bit = |v: u32, n: u32| (v >> n) & 1;
        match self {
            // 8 blocks wide, 4 high.
            Self::P32 | Self::Z32 | Self::P8 => {
                bit(bx, 0) | bit(by, 0) << 1 | bit(bx, 1) << 2 | bit(by, 1) << 3 | bit(bx, 2) << 4
            }
            // 4 blocks wide, 8 high.
            Self::P16 | Self::Z16 | Self::P4 => {
                bit(by, 0) | bit(bx, 0) << 1 | bit(by, 1) << 2 | bit(bx, 1) << 3 | bit(by, 2) << 4
            }
            Self::P16s | Self::Z16s => {
                bit(by, 0) | bit(bx, 0) << 1 | bit(by, 2) << 2 | bit(by, 1) << 3 | bit(bx, 1) << 4
            }
        }
    }

    /// Depth buffers use the colour arrangement with block bits 3–4 flipped.
    fn block_xor(self) -> u32 {
        match self {
            Self::Z32 | Self::Z16 | Self::Z16s => 0x18,
            _ => 0,
        }
    }

    /// Index of pixel (x, y) inside its block, in units of the stored
    /// pixel size (word, halfword, byte or nibble).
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
            // Odd column pairs swap halves (bit 2 of x flips with y bits 1, 2).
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

    /// Stored pixel size in bits.
    fn unit_bits(self) -> u32 {
        match self {
            Self::P32 | Self::Z32 => 32,
            Self::P16 | Self::P16s | Self::Z16 | Self::Z16s => 16,
            Self::P8 => 8,
            Self::P4 => 4,
        }
    }

    /// Bit address of pixel (x, y) in a buffer at block `bp`, `bw` × 64
    /// pixels wide. Coordinates wrap at 2048.
    fn bit_address(self, bp: u32, bw: u32, x: u32, y: u32) -> u32 {
        let (x, y) = (x & 0x7ff, y & 0x7ff);
        let (page_w, page_h, block_w, block_h) = self.geometry();
        // 8- and 4-bit pages are 128 wide, but BW still counts 64 pixels.
        let pages_wide = (bw * 64 / page_w).max(1);
        let page = (y / page_h) * pages_wide + x / page_w;
        let (bx, by) = ((x % page_w) / block_w, (y % page_h) / block_h);
        let block = ((bp + page * 32 + self.block_in_page(bx, by)) ^ self.block_xor()) % BLOCKS;
        let index = self.index_in_block(x % block_w, y % block_h);
        block * 256 * 8 + index * self.unit_bits()
    }
}

/// GS local memory.
#[derive(Clone)]
pub struct LocalMemory {
    data: Box<[u8]>,
}

impl Default for LocalMemory {
    fn default() -> Self {
        Self { data: vec![0; VRAM_SIZE].into_boxed_slice() }
    }
}

impl std::fmt::Debug for LocalMemory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LocalMemory").finish_non_exhaustive()
    }
}

impl LocalMemory {
    /// Raw contents.
    pub fn as_bytes(&self) -> &[u8] {
        &self.data
    }

    /// Reads pixel (x, y) of a `psm` buffer at block `bp`, `bw` × 64 wide.
    pub fn read_pixel(&self, psm: Psm, bp: u32, bw: u32, x: u32, y: u32) -> u32 {
        let (shift, mask) = psm.field();
        (self.read_unit(psm.layout(), bp, bw, x, y) >> shift) & mask
    }

    /// Writes pixel (x, y), leaving bits the mode does not own untouched.
    pub fn write_pixel(&mut self, psm: Psm, bp: u32, bw: u32, x: u32, y: u32, value: u32) {
        let layout = psm.layout();
        let (shift, mask) = psm.field();
        let old = self.read_unit(layout, bp, bw, x, y);
        let new = (old & !(mask << shift)) | ((value & mask) << shift);
        self.write_unit(layout, bp, bw, x, y, new);
    }

    fn read_unit(&self, layout: Layout, bp: u32, bw: u32, x: u32, y: u32) -> u32 {
        let bits = layout.bit_address(bp, bw, x, y);
        let byte = (bits / 8) as usize;
        match layout.unit_bits() {
            32 => u32::from_le_bytes(self.data[byte..byte + 4].try_into().expect("4 bytes")),
            16 => u32::from(u16::from_le_bytes([self.data[byte], self.data[byte + 1]])),
            8 => u32::from(self.data[byte]),
            _ => u32::from(self.data[byte] >> (bits & 4)) & 0xf,
        }
    }

    fn write_unit(&mut self, layout: Layout, bp: u32, bw: u32, x: u32, y: u32, value: u32) {
        let bits = layout.bit_address(bp, bw, x, y);
        let byte = (bits / 8) as usize;
        match layout.unit_bits() {
            32 => self.data[byte..byte + 4].copy_from_slice(&value.to_le_bytes()),
            16 => self.data[byte..byte + 2].copy_from_slice(&(value as u16).to_le_bytes()),
            8 => self.data[byte] = value as u8,
            _ => {
                let shift = bits & 4;
                let old = self.data[byte] & !(0xf << shift);
                self.data[byte] = old | ((value as u8 & 0xf) << shift);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Index in block for (x, y), checked against rows of PCSX2's tables.
    fn row(layout: Layout, y: u32, width: u32) -> Vec<u32> {
        (0..width).map(|x| layout.index_in_block(x, y)).collect()
    }

    #[test]
    fn column_layouts_match_the_hardware_tables() {
        assert_eq!(row(Layout::P32, 1, 8), [2, 3, 6, 7, 10, 11, 14, 15]);
        assert_eq!(row(Layout::P32, 6, 8), [48, 49, 52, 53, 56, 57, 60, 61]);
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
        let grid = |layout: Layout, w: u32, h: u32| -> Vec<u32> {
            (0..h).flat_map(|by| (0..w).map(move |bx| layout.block_in_page(bx, by))).collect()
        };
        assert_eq!(grid(Layout::P32, 8, 4)[8..16], [2, 3, 6, 7, 18, 19, 22, 23]);
        assert_eq!(grid(Layout::P16, 4, 8)[20..28], [17, 19, 25, 27, 20, 22, 28, 30]);
        assert_eq!(grid(Layout::P16s, 4, 8)[8..20], [8, 10, 24, 26, 9, 11, 25, 27, 4, 6, 20, 22]);
    }

    #[test]
    fn pages_follow_the_buffer_width_and_depth_flips_blocks() {
        // Second page of a 128-pixel-wide 32-bit buffer, then the next row.
        assert_eq!(Layout::P32.bit_address(0, 2, 64, 0), 32 * 256 * 8);
        assert_eq!(Layout::P32.bit_address(0, 2, 0, 32), 64 * 256 * 8);
        // T8 pages are 128 wide: BW 2 is one page per row.
        assert_eq!(Layout::P8.bit_address(0, 2, 0, 64), 32 * 256 * 8);
        assert_eq!(Layout::Z32.bit_address(0, 1, 0, 0), 0x18 * 256 * 8);
    }

    #[test]
    fn pixels_round_trip_and_partial_modes_keep_other_bits() {
        let mut vram = LocalMemory::default();
        vram.write_pixel(Psm::Ct32, 0x100, 4, 13, 7, 0x8899_aabb);
        assert_eq!(vram.read_pixel(Psm::Ct32, 0x100, 4, 13, 7), 0x8899_aabb);
        vram.write_pixel(Psm::Ct24, 0x100, 4, 13, 7, 0x0011_2233);
        assert_eq!(vram.read_pixel(Psm::Ct32, 0x100, 4, 13, 7), 0x8811_2233);
        vram.write_pixel(Psm::T8h, 0x100, 4, 13, 7, 0x44);
        vram.write_pixel(Psm::T4hl, 0x100, 4, 13, 7, 0x5);
        assert_eq!(vram.read_pixel(Psm::Ct32, 0x100, 4, 13, 7), 0x4511_2233);

        vram.write_pixel(Psm::T4, 0, 2, 1, 0, 0xc);
        vram.write_pixel(Psm::T4, 0, 2, 0, 0, 0x3);
        assert_eq!(vram.read_pixel(Psm::T4, 0, 2, 1, 0), 0xc);
        assert_eq!(vram.read_pixel(Psm::T4, 0, 2, 0, 0), 0x3);
        vram.write_pixel(Psm::Ct16, 0x200, 1, 5, 5, 0x1_2345);
        assert_eq!(vram.read_pixel(Psm::Ct16, 0x200, 1, 5, 5), 0x2345);
    }
}
