//! Transfers between the host (EE) and GS local memory.
//!
//! `BITBLTBUF`, `TRXPOS` and `TRXREG` describe the rectangle; writing
//! `TRXDIR` starts it. Host→local data then arrives through `HWREG` or GIF
//! IMAGE packets; local→local copies happen at once. Supported formats:
//! PSMCT32 and PSMCT24 (packed 3 bytes per pixel in the data stream).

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
    /// Bytes not yet forming a whole pixel (PSMCT24).
    pending: Vec<u8>,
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
                if !matches!(psm, psm::CT32 | psm::CT24) {
                    self.skipped += 1;
                    return;
                }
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
                    pending: Vec::new(),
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
        let Some(upload) = self.upload.as_mut() else { return };
        let pixel_size = if upload.buffer.psm == psm::CT24 { 3 } else { 4 };
        upload.pending.extend_from_slice(bytes);
        let whole = upload.pending.len() / pixel_size * pixel_size;
        let pending = std::mem::take(&mut upload.pending);
        let end_y = ((self.trxpos >> 48) & 0x7ff) as u32 + upload.height_px;
        for pixel in pending[..whole].chunks_exact(pixel_size) {
            if upload.y >= end_y || upload.width_px == 0 {
                break;
            }
            let mut word = [0u8; 4];
            word[..pixel_size].copy_from_slice(pixel);
            let (x, y) = (upload.x, upload.y);
            memory.write_pixel(upload.buffer, x, y, u32::from_le_bytes(word), 0);
            upload.x += 1;
            if upload.x >= upload.x0 + upload.width_px {
                upload.x = upload.x0;
                upload.y += 1;
            }
        }
        upload.pending = pending[whole..].to_vec();
        if upload.y >= end_y {
            self.upload = None;
        }
    }

    /// Local→local PSMCT32 rectangle copy.
    fn copy(&mut self, width_px: u32, height_px: u32, memory: &mut LocalMemory) {
        let field = |value: u64, shift: u32, mask: u64| ((value >> shift) & mask) as u32;
        let (src_psm, dst_psm) = (field(self.bitbltbuf, 24, 0x3f), field(self.bitbltbuf, 56, 0x3f));
        if src_psm != u32::from(psm::CT32) || dst_psm != u32::from(psm::CT32) {
            self.skipped += 1;
            return;
        }
        let (src_base, src_width) =
            (field(self.bitbltbuf, 0, 0x3fff), field(self.bitbltbuf, 16, 0x3f));
        let destination = Buffer {
            base: field(self.bitbltbuf, 32, 0x3fff),
            width: field(self.bitbltbuf, 48, 0x3f),
            psm: psm::CT32,
        };
        let (sx, sy) = (field(self.trxpos, 0, 0x7ff), field(self.trxpos, 16, 0x7ff));
        let (dx, dy) = (field(self.trxpos, 32, 0x7ff), field(self.trxpos, 48, 0x7ff));
        for y in 0..height_px {
            for x in 0..width_px {
                let value = memory.read_32(src_base, src_width, sx + x, sy + y);
                memory.write_pixel(destination, dx + x, dy + y, value, 0);
            }
        }
    }
}
