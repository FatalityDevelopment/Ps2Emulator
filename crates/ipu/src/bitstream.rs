//! The IPU input: a FIFO of quadwords read as one MSB-first bitstream.
//!
//! Bytes are taken in memory order (quadwords are little-endian), each
//! byte from its most significant bit, so 32 bits read at a byte boundary
//! are the next four stream bytes as a big-endian word. The hardware holds
//! two quadwords in its decoder (`IPU_BP.FP`) and eight more in the FIFO
//! (`IPU_BP.IFC`); here they form one queue.

use std::collections::VecDeque;

/// Quadwords the decoder and FIFO hold together.
pub(crate) const CAPACITY: usize = 10;

/// The input bitstream.
#[derive(Debug, Clone, Default)]
pub(crate) struct Bitstream {
    qwords: VecDeque<u128>,
    /// Bits consumed from the front quadword (`IPU_BP.BP`).
    bp: u32,
    /// Bits still to skip once data arrives (an `FB` beyond the data).
    skip: u32,
}

impl Bitstream {
    /// Whether another quadword fits.
    pub(crate) fn has_space(&self) -> bool {
        self.qwords.len() < CAPACITY
    }

    pub(crate) fn push(&mut self, qword: u128) {
        self.qwords.push_back(qword);
        self.apply_skip();
    }

    /// `BCLR`: drops all data and sets the bit pointer.
    pub(crate) fn clear(&mut self, bp: u32) {
        self.qwords.clear();
        self.bp = bp & 0x7f;
        self.skip = 0;
    }

    /// Bits available to read.
    pub(crate) fn available(&self) -> u32 {
        if self.skip > 0 {
            return 0;
        }
        (self.qwords.len() as u32 * 128).saturating_sub(self.bp)
    }

    /// `IPU_BP`: `BP`, `IFC` (bits 8..12) and `FP` (bits 16..18).
    pub(crate) fn register(&self) -> u32 {
        let fp = self.qwords.len().min(2) as u32;
        let ifc = self.qwords.len() as u32 - fp;
        (self.bp & 0x7f) | (ifc << 8) | (fp << 16)
    }

    /// Input FIFO count for `IPU_CTRL.IFC`.
    pub(crate) fn fifo_count(&self) -> u32 {
        self.qwords.len().saturating_sub(2) as u32
    }

    /// Skips `bits`, deferring what is not there yet.
    pub(crate) fn advance(&mut self, bits: u32) {
        self.skip += bits;
        self.apply_skip();
    }

    fn apply_skip(&mut self) {
        let have = (self.qwords.len() as u32 * 128).saturating_sub(self.bp);
        let now = self.skip.min(have);
        self.skip -= now;
        self.bp += now;
        while self.bp >= 128 && !self.qwords.is_empty() {
            self.qwords.pop_front();
            self.bp -= 128;
        }
    }

    fn byte(&self, index: usize) -> u8 {
        self.qwords.get(index / 16).map_or(0, |q| q.to_le_bytes()[index % 16])
    }

    /// The next `bits` (at most 32) as an unsigned value, without
    /// consuming them. Missing data reads as zero.
    pub(crate) fn peek(&self, bits: u32) -> u32 {
        debug_assert!(bits <= 32);
        if bits == 0 {
            return 0;
        }
        let start = self.bp as usize / 8;
        let window = (0..5).fold(0u64, |acc, k| (acc << 8) | u64::from(self.byte(start + k)));
        let shifted = window << (self.bp % 8) << 24;
        (shifted >> (64 - bits)) as u32
    }

    /// Reads and consumes `bits` (at most 32).
    pub(crate) fn read(&mut self, bits: u32) -> u32 {
        let value = self.peek(bits);
        self.advance(bits);
        value
    }

    /// Reads `out.len()` bytes in stream order (they need not be aligned).
    pub(crate) fn read_bytes(&mut self, out: &mut [u8]) {
        for byte in out {
            *byte = self.read(8) as u8;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stream(bytes: &[u8]) -> Bitstream {
        let mut stream = Bitstream::default();
        for chunk in bytes.chunks(16) {
            let mut qword = [0u8; 16];
            qword[..chunk.len()].copy_from_slice(chunk);
            stream.push(u128::from_le_bytes(qword));
        }
        stream
    }

    #[test]
    fn reads_msb_first_in_byte_order() {
        let mut s = stream(&[0x12, 0x34, 0x56, 0x78, 0x9a]);
        assert_eq!(s.peek(32), 0x1234_5678);
        assert_eq!(s.read(4), 0x1);
        assert_eq!(s.read(12), 0x234);
        assert_eq!(s.peek(20), 0x56789);
        assert_eq!(s.register() & 0x7f, 16);
    }

    #[test]
    fn crosses_quadwords_and_frees_them() {
        let mut bytes = [0u8; 32];
        bytes[15] = 0xab;
        bytes[16] = 0xcd;
        let mut s = stream(&bytes);
        s.advance(120);
        assert_eq!(s.read(16), 0xabcd);
        assert_eq!((s.register(), s.available()), (8 | (1 << 16), 120));
    }

    #[test]
    fn skips_past_the_data_wait_for_more() {
        let mut s = stream(&[0xff; 16]);
        s.advance(130);
        assert_eq!(s.available(), 0);
        let mut next = [0u8; 16];
        next[0] = 0b0011_0000;
        s.push(u128::from_le_bytes(next));
        assert_eq!((s.available(), s.read(4)), (126, 0b1100));
    }
}
