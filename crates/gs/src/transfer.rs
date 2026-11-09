//! Transfers between the host (EE) and GS local memory.
//!
//! `BITBLTBUF`, `TRXPOS` and `TRXREG` describe the rectangle; writing
//! `TRXDIR` starts it. Host→local data then arrives through `HWREG` or GIF
//! IMAGE packets; local→local copies happen at once (converting between
//! formats by stored bits). Every pixel storage format is supported; the
//! data stream packs pixels at the format's size (24-bit pixels straddle
//! doublewords, 4-bit pixels fill the low nibble first). Local→host
//! readback is not implemented.

use crate::memory::{Buffer, LocalMemory, psm};

/// An active host→local transfer.
#[derive(Debug, Clone, Default)]
struct Upload {
    buffer: Buffer,
    x0: u32,
    width_px: u32,
    height_px: u32,
    x: u32,
    y: u32,
    /// Bits per pixel in the data stream.
    bits: u32,
    /// Stream bits not yet forming a whole pixel, and how many there are.
    pending: u128,
    pending_bits: u32,
}

/// Transfer registers and progress.
#[derive(Debug, Clone, Default)]
pub struct Transfers {
    bitbltbuf: u64,
    trxpos: u64,
    trxreg: u64,
    upload: Option<Upload>,
    /// Transfers skipped because of unsupported formats or directions.
    pub skipped: u64,
}

impl Transfers {
    pub(crate) fn set_bitbltbuf(&mut self, value: u64) {
        self.bitbltbuf = value;
    }

    pub(crate) fn set_trxpos(&mut self, value: u64) {
        self.trxpos = value;
    }

    pub(crate) fn set_trxreg(&mut self, value: u64) {
        self.trxreg = value;
    }

    /// `TRXDIR`: 0 = host→local, 1 = local→host, 2 = local→local, 3 = off.
    pub(crate) fn start(&mut self, direction: u64, memory: &mut LocalMemory) {
        let field = |value: u64, shift: u32, mask: u64| ((value >> shift) & mask) as u32;
        let (width_px, height_px) = (field(self.trxreg, 0, 0xfff), field(self.trxreg, 32, 0xfff));
        self.upload = None;
        match direction & 3 {
            0 => {
                let psm = field(self.bitbltbuf, 56, 0x3f) as u8;
                let Some(bits) = psm::bits(psm) else {
                    self.skipped += 1;
                    return;
                };
                let (x0, y0) = (field(self.trxpos, 32, 0x7ff), field(self.trxpos, 48, 0x7ff));
                let buffer = Buffer {
                    base: field(self.bitbltbuf, 32, 0x3fff),
                    width: field(self.bitbltbuf, 48, 0x3f),
                    psm,
                };
                self.upload = Some(Upload {
                    buffer,
                    x0,
                    width_px,
                    height_px,
                    x: x0,
                    y: y0,
                    bits,
                    pending: 0,
                    pending_bits: 0,
                });
            }
            2 => self.copy(width_px, height_px, memory),
            // Local→host readback is not implemented; "off" cancels.
            1 => self.skipped += 1,
            _ => {}
        }
    }

    /// Host data for the active upload (`HWREG` or a GIF IMAGE quadword).
    pub(crate) fn write(&mut self, bytes: &[u8], memory: &mut LocalMemory) {
        for chunk in bytes.chunks(8) {
            let mut doubleword = [0u8; 8];
            doubleword[..chunk.len()].copy_from_slice(chunk);
            self.write_doubleword(u64::from_le_bytes(doubleword), chunk.len() as u32 * 8, memory);
        }
    }

    /// Unpacks the pixels completed by `count` more stream bits.
    fn write_doubleword(&mut self, data: u64, count: u32, memory: &mut LocalMemory) {
        let end_y = ((self.trxpos >> 48) & 0x7ff) as u32;
        let Some(upload) = self.upload.as_mut() else { return };
        let end_y = end_y + upload.height_px;
        upload.pending |= u128::from(data) << upload.pending_bits;
        upload.pending_bits += count;
        while upload.pending_bits >= upload.bits {
            if upload.y >= end_y || upload.width_px == 0 {
                break;
            }
            let pixel = (upload.pending & ((1 << upload.bits) - 1)) as u32;
            upload.pending >>= upload.bits;
            upload.pending_bits -= upload.bits;
            memory.write(upload.buffer, upload.x, upload.y, pixel);
            upload.x += 1;
            if upload.x >= upload.x0 + upload.width_px {
                upload.x = upload.x0;
                upload.y += 1;
            }
        }
        if upload.y >= end_y || upload.width_px == 0 {
            self.upload = None;
        }
    }

    /// Local→local rectangle copy in any formats (the stored bits of each
    /// source pixel are written to the destination format).
    fn copy(&mut self, width_px: u32, height_px: u32, memory: &mut LocalMemory) {
        let field = |value: u64, shift: u32, mask: u64| ((value >> shift) & mask) as u32;
        let source = Buffer {
            base: field(self.bitbltbuf, 0, 0x3fff),
            width: field(self.bitbltbuf, 16, 0x3f),
            psm: field(self.bitbltbuf, 24, 0x3f) as u8,
        };
        let destination = Buffer {
            base: field(self.bitbltbuf, 32, 0x3fff),
            width: field(self.bitbltbuf, 48, 0x3f),
            psm: field(self.bitbltbuf, 56, 0x3f) as u8,
        };
        if psm::bits(source.psm).is_none() || psm::bits(destination.psm).is_none() {
            self.skipped += 1;
            return;
        }
        let (sx, sy) = (field(self.trxpos, 0, 0x7ff), field(self.trxpos, 16, 0x7ff));
        let (dx, dy) = (field(self.trxpos, 32, 0x7ff), field(self.trxpos, 48, 0x7ff));
        for y in 0..height_px {
            for x in 0..width_px {
                let value = memory.read(source, sx + x, sy + y);
                memory.write(destination, dx + x, dy + y, value);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Sets up a transfer of a `w`×`h` rectangle in `direction`.
    fn transfer(
        bitbltbuf: u64,
        trxpos: u64,
        (w, h): (u64, u64),
        direction: u64,
    ) -> (Transfers, LocalMemory) {
        let mut transfers = Transfers::default();
        let mut memory = LocalMemory::default();
        transfers.set_bitbltbuf(bitbltbuf);
        transfers.set_trxpos(trxpos);
        transfers.set_trxreg(h << 32 | w);
        transfers.start(direction, &mut memory);
        (transfers, memory)
    }

    #[test]
    fn four_bit_upload_fills_low_nibbles_first() {
        let destination = u64::from(psm::T4) << 56 | 2 << 48 | 0x40 << 32;
        let (mut transfers, mut memory) = transfer(destination, 0, (16, 1), 0);
        transfers.write(&0xfedc_ba98_7654_3210u64.to_le_bytes(), &mut memory);
        let buffer = Buffer { base: 0x40, width: 2, psm: psm::T4 };
        let texels: Vec<u32> = (0..16).map(|x| memory.read(buffer, x, 0)).collect();
        assert_eq!(texels, (0..16).collect::<Vec<_>>());
        assert!(transfers.upload.is_none(), "complete");
    }

    #[test]
    fn sixteen_bit_upload_spans_rows() {
        let destination = u64::from(psm::CT16) << 56 | 1 << 48;
        let (mut transfers, mut memory) = transfer(destination, 3 << 32, (2, 2), 0);
        transfers.write(&0x4444_3333_2222_1111u64.to_le_bytes(), &mut memory);
        let buffer = Buffer { base: 0, width: 1, psm: psm::CT16 };
        assert_eq!(memory.read(buffer, 4, 0), 0x2222);
        assert_eq!(memory.read(buffer, 3, 1), 0x3333);
    }

    #[test]
    fn copy_converts_between_formats() {
        // Upload four T4 texels, then copy them into a T8 buffer.
        let t4 = u64::from(psm::T4) << 56 | 2 << 48;
        let (mut transfers, mut memory) = transfer(t4, 0, (4, 1), 0);
        transfers.write(&0x3210u64.to_le_bytes(), &mut memory);
        let bitbltbuf =
            u64::from(psm::T8) << 56 | 2 << 48 | 0x80 << 32 | u64::from(psm::T4) << 24 | 2 << 16;
        transfers.set_bitbltbuf(bitbltbuf);
        transfers.set_trxpos(3 << 48 | 2 << 32);
        transfers.set_trxreg(1 << 32 | 4);
        transfers.start(2, &mut memory);
        let t8 = Buffer { base: 0x80, width: 2, psm: psm::T8 };
        let texels: Vec<u32> = (2..6).map(|x| memory.read(t8, x, 3)).collect();
        assert_eq!(texels, [0, 1, 2, 3]);
    }

    #[test]
    fn unknown_formats_are_skipped() {
        let (transfers, _) = transfer(0x3f << 56, 0, (4, 4), 0);
        assert_eq!(transfers.skipped, 1);
    }
}
