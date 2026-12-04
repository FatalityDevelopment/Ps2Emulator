//! The IPU input: a FIFO of quadwords read as one MSB-first bitstream.
//!
//! Bytes are taken in memory order (quadwords are little-endian), each
//! byte from its most significant bit, so 32 bits read at a byte boundary
//! are the next four stream bytes as a big-endian word. The hardware holds
//! two quadwords in its decoder (`IPU_BP.FP`) and eight more in the FIFO
//! (`IPU_BP.IFC`); here they form one queue.
//!
//! Decoding works by checkpoints: reads move a position without freeing
//! data, [`Bitstream::commit`] drops what has been consumed, and a decode
//! step that looked past the data (see [`Bitstream::starved`]) is undone
//! with [`Bitstream::rewind`] and retried when more arrives.

use std::{cell::Cell, collections::VecDeque};

/// Quadwords the decoder and FIFO hold together.
pub(crate) const CAPACITY: usize = 10;

/// The input bitstream.
#[derive(Debug, Clone, Default)]
pub(crate) struct Bitstream {
    qwords: VecDeque<u128>,
    /// Read position in bits from the start of the front quadword. It may
    /// pass the end of the data (an `FB` skip waiting for data).
    pos: u32,
    /// A read since the last [`Bitstream::clear_starved`] needed bits that
    /// have not arrived.
    starved: Cell<bool>,
}

ps2_state::fields!(Bitstream { qwords, pos, starved });

impl Bitstream {
    /// Whether another quadword fits (always, while a decode step waits for
    /// more data than the FIFO holds).
    pub(crate) fn has_space(&self) -> bool {
        self.qwords.len() < CAPACITY || self.starved.get()
    }

    pub(crate) fn push(&mut self, qword: u128) {
        self.qwords.push_back(qword);
    }

    /// `BCLR`: drops all data and sets the bit pointer.
    pub(crate) fn clear(&mut self, bp: u32) {
        self.qwords.clear();
        self.pos = bp & 0x7f;
        self.starved.set(false);
    }

    fn total(&self) -> u32 {
        self.qwords.len() as u32 * 128
    }

    /// Bits available to read.
    pub(crate) fn available(&self) -> u32 {
        self.total().saturating_sub(self.pos)
    }

    /// Whether a read since [`Bitstream::clear_starved`] lacked data.
    pub(crate) fn starved(&self) -> bool {
        self.starved.get()
    }

    pub(crate) fn clear_starved(&self) {
        self.starved.set(false);
    }

    /// The read position, for [`Bitstream::rewind`].
    pub(crate) fn position(&self) -> u32 {
        self.pos
    }

    /// Returns to a position saved since the last commit.
    pub(crate) fn rewind(&mut self, pos: u32) {
        self.pos = pos;
    }

    /// Frees fully consumed quadwords.
    pub(crate) fn commit(&mut self) {
        while self.pos >= 128 && !self.qwords.is_empty() {
            self.qwords.pop_front();
            self.pos -= 128;
        }
    }

    /// `IPU_BP`: `BP`, `IFC` (bits 8..12) and `FP` (bits 16..18).
    pub(crate) fn register(&self) -> u32 {
        let fp = self.qwords.len().min(2) as u32;
        let ifc = self.qwords.len() as u32 - fp;
        (self.pos & 0x7f) | (ifc.min(8) << 8) | (fp << 16)
    }

    /// Input FIFO count for `IPU_CTRL.IFC`.
    pub(crate) fn fifo_count(&self) -> u32 {
        self.qwords.len().saturating_sub(2).min(8) as u32
    }

    /// Skips `bits` (possibly past the data).
    pub(crate) fn advance(&mut self, bits: u32) {
        self.pos += bits;
    }

    /// Moves to the next byte boundary.
    pub(crate) fn align(&mut self) {
        self.pos = (self.pos + 7) & !7;
    }

    fn byte(&self, index: usize) -> u8 {
        self.qwords.get(index / 16).map_or(0, |q| q.to_le_bytes()[index % 16])
    }

    /// The next `bits` (at most 32) as an unsigned value, without
    /// consuming them. Missing data reads as zero and marks the stream
    /// starved.
    pub(crate) fn peek(&self, bits: u32) -> u32 {
        debug_assert!(bits <= 32);
        if bits == 0 {
            return 0;
        }
        if self.pos + bits > self.total() {
            self.starved.set(true);
        }
        let start = self.pos as usize / 8;
        let window = (0..5).fold(0u64, |acc, k| (acc << 8) | u64::from(self.byte(start + k)));
        let shifted = window << (self.pos % 8) << 24;
        (shifted >> (64 - bits)) as u32
    }

    /// The next `bits` as a two's complement value.
    pub(crate) fn peek_signed(&self, bits: u32) -> i32 {
        let shift = 32 - bits;
        ((self.peek(bits) << shift) as i32) >> shift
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
        assert_eq!(s.peek_signed(4), 5);
        assert_eq!(s.register() & 0x7f, 16);
        assert!(!s.starved());
    }

    #[test]
    fn commit_frees_quadwords_and_rewind_undoes_reads() {
        let mut bytes = [0u8; 32];
        bytes[15] = 0xab;
        bytes[16] = 0xcd;
        let mut s = stream(&bytes);
        s.advance(120);
        let mark = s.position();
        assert_eq!(s.read(16), 0xabcd);
        s.rewind(mark);
        assert_eq!(s.read(16), 0xabcd);
        s.commit();
        assert_eq!((s.register(), s.available()), (8 | (1 << 16), 120));
    }

    #[test]
    fn reads_past_the_data_starve_and_skips_wait_for_data() {
        let mut s = stream(&[0xff; 16]);
        s.advance(130);
        s.commit();
        assert_eq!(s.available(), 0);
        s.peek(1);
        assert!(s.starved() && s.has_space());
        s.clear_starved();
        let mut next = [0u8; 16];
        next[0] = 0b0011_0000;
        s.push(u128::from_le_bytes(next));
        assert_eq!((s.available(), s.read(4)), (126, 0b1100));
        assert!(!s.starved());
    }
}
