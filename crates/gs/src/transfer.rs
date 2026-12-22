//! Transfers between the host (EE) and GS local memory.
//!
//! `BITBLTBUF`, `TRXPOS` and `TRXREG` describe the rectangle; writing
//! `TRXDIR` starts it. Host→local data then arrives through `HWREG` or GIF
//! IMAGE packets; local→host data is read back a quadword at a time (by
//! VIF1 with its FIFO reversed); local→local copies happen at once. Every
//! pixel format is
//! supported; data is packed little-endian at the format's size (3 bytes
//! for the 24-bit formats, low nibble first for the 4-bit ones).

use crate::memory::{Buffer, ByteRow, LocalMemory, psm};

/// An active host→local transfer.
#[derive(Debug, Clone, Default)]
struct Upload {
    buffer: Buffer,
    x0: u32,
    width_px: u32,
    height_px: u32,
    x: u32,
    y: u32,
    /// Bits received but not yet forming a whole pixel (LSB first).
    pending: u64,
    /// Number of valid bits in `pending`.
    pending_bits: u32,
}

/// An active local→host transfer.
#[derive(Debug, Clone, Default)]
struct Download {
    buffer: Buffer,
    x0: u32,
    width_px: u32,
    end_y: u32,
    x: u32,
    y: u32,
    /// Bits of a pixel not yet sent (LSB first): 24-bit pixels straddle
    /// quadwords.
    pending: u64,
    pending_bits: u32,
}

ps2_state::fields!(Upload { buffer, x0, width_px, height_px, x, y, pending, pending_bits });
ps2_state::fields!(Download { buffer, x0, width_px, end_y, x, y, pending, pending_bits });
ps2_state::fields!(Transfers { bitbltbuf, trxpos, trxreg, upload, download, skipped });

impl Download {
    fn pixels_left(&self) -> u64 {
        let rows = u64::from(self.end_y.saturating_sub(self.y));
        let done_in_row = u64::from(self.x - self.x0);
        (rows * u64::from(self.width_px)).saturating_sub(done_in_row)
    }
}

/// Transfer registers and progress.
#[derive(Debug, Clone, Default)]
pub struct Transfers {
    bitbltbuf: u64,
    trxpos: u64,
    trxreg: u64,
    upload: Option<Upload>,
    download: Option<Download>,
    /// Transfers skipped because of unsupported formats or directions.
    pub skipped: u64,
}

impl Transfers {
    /// No transfer in progress.
    pub(crate) fn quiet(&self) -> bool {
        self.upload.is_none() && self.download.is_none()
    }

    /// Encodes the registers of a quiet `Transfers`.
    pub(crate) fn save(&self, w: &mut crate::trace::Writer) {
        for value in [self.bitbltbuf, self.trxpos, self.trxreg, self.skipped] {
            w.u64(value);
        }
    }

    pub(crate) fn load(r: &mut crate::trace::Reader) -> Result<Self, String> {
        Ok(Self {
            bitbltbuf: r.u64()?,
            trxpos: r.u64()?,
            trxreg: r.u64()?,
            skipped: r.u64()?,
            ..Self::default()
        })
    }

    /// `BITBLTBUF`, `TRXPOS` and `TRXREG` as last written.
    pub(crate) fn registers(&self) -> (u64, u64, u64) {
        (self.bitbltbuf, self.trxpos, self.trxreg)
    }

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
        self.download = None;
        match direction & 3 {
            0 => {
                let psm = field(self.bitbltbuf, 56, 0x3f) as u8;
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
                    pending: 0,
                    pending_bits: 0,
                });
            }
            2 => self.copy(width_px, height_px, memory),
            1 => {
                let buffer = Buffer {
                    base: field(self.bitbltbuf, 0, 0x3fff),
                    width: field(self.bitbltbuf, 16, 0x3f),
                    psm: field(self.bitbltbuf, 24, 0x3f) as u8,
                };
                let (x0, y0) = (field(self.trxpos, 0, 0x7ff), field(self.trxpos, 16, 0x7ff));
                self.download = (width_px > 0 && height_px > 0).then_some(Download {
                    buffer,
                    x0,
                    width_px,
                    end_y: y0 + height_px,
                    x: x0,
                    y: y0,
                    pending: 0,
                    pending_bits: 0,
                });
            }
            // "Off" cancels.
            _ => {}
        }
    }

    /// Host data for the active upload (`HWREG` or a GIF IMAGE quadword).
    pub(crate) fn write(&mut self, bytes: &[u8], memory: &mut LocalMemory) {
        self.feed(bytes, Some(memory));
    }

    /// Takes host data for the active upload as [`Transfers::write`] does,
    /// position and partial pixel included, without writing memory: for a
    /// renderer that writes the pixels elsewhere and only needs the
    /// transfer's state.
    pub(crate) fn skip(&mut self, bytes: &[u8]) {
        self.feed(bytes, None);
    }

    fn feed(&mut self, bytes: &[u8], mut memory: Option<&mut LocalMemory>) {
        let Some(upload) = self.upload.as_mut() else { return };
        let bits = psm::bits_per_pixel(upload.buffer.psm);
        let mask = (1u64 << bits) - 1;
        let end_y = ((self.trxpos >> 48) & 0x7ff) as u32 + upload.height_px;
        let sent = 8 * bytes.len() as u64;
        let whole = upload.pending_bits == 0 && sent % u64::from(bits) == 0;
        if memory.is_none() && whole && upload.width_px != 0 {
            // Whole pixels: only the position moves.
            let row = u64::from(upload.width_px);
            let done = u64::from(upload.x - upload.x0) + sent / u64::from(bits);
            let rows_left = u64::from(end_y.saturating_sub(upload.y));
            if done / row >= rows_left {
                self.upload = None;
                return;
            }
            upload.y += (done / row) as u32;
            upload.x = upload.x0 + (done % row) as u32;
            return;
        }
        if let Some(memory) = memory.as_deref_mut().filter(|_| {
            upload.buffer.psm == psm::T8 && upload.pending_bits == 0 && upload.width_px != 0
        }) {
            // Most uploads are T8: one pixel per byte, written a run of a
            // line at a time.
            let words = memory.words_mut();
            let mut bytes = bytes;
            while !bytes.is_empty() {
                if upload.y >= end_y {
                    self.upload = None;
                    return;
                }
                let line_end = upload.x0 + upload.width_px;
                let count = bytes.len().min((line_end - upload.x) as usize);
                let (run, rest) = bytes.split_at(count);
                ByteRow::new(upload.buffer, upload.y).write_run(words, upload.x, run);
                upload.x += count as u32;
                if upload.x >= line_end {
                    upload.x = upload.x0;
                    upload.y += 1;
                }
                bytes = rest;
            }
            if upload.y >= end_y {
                self.upload = None;
            }
            return;
        }
        for &byte in bytes {
            upload.pending |= u64::from(byte) << upload.pending_bits;
            upload.pending_bits += 8;
            while upload.pending_bits >= bits {
                if upload.y >= end_y || upload.width_px == 0 {
                    self.upload = None;
                    return;
                }
                let value = (upload.pending & mask) as u32;
                upload.pending >>= bits;
                upload.pending_bits -= bits;
                if let Some(memory) = memory.as_deref_mut() {
                    memory.write(upload.buffer, upload.x, upload.y, value, 0);
                }
                upload.x += 1;
                if upload.x >= upload.x0 + upload.width_px {
                    upload.x = upload.x0;
                    upload.y += 1;
                }
            }
        }
        if upload.y >= end_y {
            self.upload = None;
        }
    }

    /// Quadwords left in the active local→host transfer.
    pub(crate) fn download_qwords(&self) -> u32 {
        self.download.as_ref().map_or(0, |d| {
            let bits = d.pixels_left() * u64::from(psm::bits_per_pixel(d.buffer.psm))
                + u64::from(d.pending_bits);
            bits.div_ceil(128) as u32
        })
    }

    /// The next quadword of the active local→host transfer, pixels packed
    /// at the format's size; the last one is zero-padded. `None` when no
    /// transfer is active.
    pub(crate) fn read_qword(&mut self, memory: &LocalMemory) -> Option<u128> {
        let download = self.download.as_mut()?;
        let bits = psm::bits_per_pixel(download.buffer.psm);
        let (mut out, mut filled) = (0u128, 0u32);
        while filled < 128 {
            if download.pending_bits == 0 {
                if download.y >= download.end_y {
                    break;
                }
                let value = memory.read(download.buffer, download.x, download.y);
                download.pending = u64::from(value);
                download.pending_bits = bits;
                download.x += 1;
                if download.x >= download.x0 + download.width_px {
                    download.x = download.x0;
                    download.y += 1;
                }
            }
            let take = download.pending_bits.min(128 - filled);
            let chunk = download.pending & ((1u64 << take) - 1);
            out |= u128::from(chunk) << filled;
            download.pending >>= take;
            download.pending_bits -= take;
            filled += take;
        }
        if download.y >= download.end_y && download.pending_bits == 0 {
            self.download = None;
        }
        (filled > 0).then_some(out)
    }

    /// Local→local rectangle copy between formats of the same size.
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
        if psm::bits_per_pixel(source.psm) != psm::bits_per_pixel(destination.psm) {
            self.skipped += 1;
            return;
        }
        let (sx, sy) = (field(self.trxpos, 0, 0x7ff), field(self.trxpos, 16, 0x7ff));
        let (dx, dy) = (field(self.trxpos, 32, 0x7ff), field(self.trxpos, 48, 0x7ff));
        for y in 0..height_px {
            for x in 0..width_px {
                let value = memory.read(source, sx + x, sy + y);
                memory.write(destination, dx + x, dy + y, value, 0);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skipping_data_moves_the_transfer_as_writing_it_does() {
        let mut seed = 0x2545_f491_4f6c_dd1d_u64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for psm in [psm::CT32, psm::CT24, psm::CT16, psm::T8, psm::T4, psm::T8H, psm::T4HL] {
            for _ in 0..40 {
                let (width, height) = ((next() % 70) as u32, 1 + (next() % 9) as u32);
                let (mut written, mut memory) = upload(psm, width, height);
                let mut skipped = written.clone();
                // Chunks of any length, some running past the end.
                while written.upload.is_some() {
                    let bytes: Vec<u8> = (0..next() % 40).map(|_| next() as u8).collect();
                    written.write(&bytes, &mut memory);
                    skipped.skip(&bytes);
                    assert_eq!(
                        format!("{:?}", skipped.upload),
                        format!("{:?}", written.upload),
                        "format {psm:#x}, {width}×{height}"
                    );
                }
            }
        }
    }

    fn upload(psm: u8, width: u32, height: u32) -> (Transfers, LocalMemory) {
        let mut transfers = Transfers::default();
        let mut memory = LocalMemory::default();
        transfers.set_bitbltbuf((2 << 48) | (u64::from(psm) << 56));
        transfers.set_trxreg(u64::from(width) | (u64::from(height) << 32));
        transfers.start(0, &mut memory);
        (transfers, memory)
    }

    #[test]
    fn four_bit_uploads_start_with_the_low_nibble() {
        let (mut transfers, mut memory) = upload(psm::T4, 4, 1);
        transfers.write(&[0x21, 0x43], &mut memory);
        let buffer = Buffer { base: 0, width: 2, psm: psm::T4 };
        assert_eq!([0, 1, 2, 3].map(|x| memory.read(buffer, x, 0)), [1, 2, 3, 4]);
        assert!(transfers.upload.is_none(), "complete");
    }

    #[test]
    fn sixteen_and_24_bit_pixels_may_straddle_writes() {
        let (mut transfers, mut memory) = upload(psm::CT16, 2, 1);
        transfers.write(&[0x34, 0x12, 0x78], &mut memory);
        transfers.write(&[0x56], &mut memory);
        let buffer = Buffer { base: 0, width: 2, psm: psm::CT16 };
        assert_eq!([memory.read(buffer, 0, 0), memory.read(buffer, 1, 0)], [0x1234, 0x5678]);

        let (mut transfers, mut memory) = upload(psm::CT24, 2, 1);
        transfers.write(&[1, 2, 3, 4], &mut memory);
        transfers.write(&[5, 6], &mut memory);
        let buffer = Buffer { base: 0, width: 2, psm: psm::CT24 };
        assert_eq!([memory.read(buffer, 0, 0), memory.read(buffer, 1, 0)], [0x030201, 0x060504]);
    }

    #[test]
    fn data_past_the_rectangle_is_ignored() {
        let (mut transfers, mut memory) = upload(psm::T8, 1, 1);
        transfers.write(&[7, 8, 9], &mut memory);
        let buffer = Buffer { base: 0, width: 2, psm: psm::T8 };
        assert_eq!((memory.read(buffer, 0, 0), memory.read(buffer, 1, 0)), (7, 0));
    }

    #[test]
    fn downloads_pack_pixels_into_quadwords() {
        let (mut transfers, mut memory) = upload(psm::CT24, 6, 1);
        let bytes: Vec<u8> = (1..=18).collect();
        transfers.write(&bytes, &mut memory);
        // Read the 6×1 CT24 rectangle back from (0, 0) of the same buffer.
        transfers.set_bitbltbuf((2 << 16) | (u64::from(psm::CT24) << 24));
        transfers.start(1, &mut memory);
        assert_eq!(transfers.download_qwords(), 2, "18 bytes");
        let first = transfers.read_qword(&memory).unwrap().to_le_bytes();
        assert_eq!(&first[..], &bytes[..16], "the sixth pixel straddles");
        let second = transfers.read_qword(&memory).unwrap().to_le_bytes();
        assert_eq!(&second[..2], &bytes[16..]);
        assert_eq!(&second[2..], &[0; 14], "zero-padded");
        assert_eq!(transfers.download_qwords(), 0);
        assert_eq!(transfers.read_qword(&memory), None);
    }

    #[test]
    fn copies_need_formats_of_the_same_size() {
        let (mut transfers, mut memory) = upload(psm::T8, 1, 1);
        transfers.write(&[0x5a], &mut memory);
        // T8 at block 0 → T8 at block 64, then T8 → CT16 (skipped).
        transfers.set_bitbltbuf((2 << 16) | (0x13 << 24) | (64 << 32) | (2 << 48) | (0x13 << 56));
        transfers.start(2, &mut memory);
        assert_eq!(memory.read(Buffer { base: 64, width: 2, psm: psm::T8 }, 0, 0), 0x5a);
        transfers.set_bitbltbuf((2 << 16) | (0x13 << 24) | (2 << 48) | (0x02 << 56));
        transfers.start(2, &mut memory);
        assert_eq!(transfers.skipped, 1);
    }
}
