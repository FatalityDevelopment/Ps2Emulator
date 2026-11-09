//! Graphics Synthesizer (GS).
//!
//! Models the privileged register file mapped at `0x1200_0000` (display
//! configuration, `CSR`, `IMR`), the vertical sync behaviour the BIOS and
//! games synchronise on, the general registers written through the GIF,
//! 4 MiB of swizzled local memory with host → local and local → local
//! transfers, the SIGNAL/FINISH/LABEL events, and the [`Gif`] that unpacks
//! GIF packets into register writes. Drawing (the rasterizer)
//! and local → host transfers are not implemented yet.

mod gif;
mod memory;

pub use gif::{Gif, GifFormat, GifTag};
pub use memory::{LocalMemory, Psm, VRAM_SIZE};

/// Base physical address of the privileged registers.
pub const GS_BASE: u32 = 0x1200_0000;
/// End of the privileged register window.
pub const GS_END: u32 = 0x1200_2000;

/// Display timing in EE cycles (EE clock: 294.912 MHz).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoTiming {
    /// One field (half an interlaced frame).
    pub field_cycles: u64,
    /// Portion of the field spent in vertical blank.
    pub vblank_cycles: u64,
}

impl VideoTiming {
    /// NTSC: 59.94 fields/s, ~22.5 blanked lines of 262.5.
    pub const NTSC: Self = Self { field_cycles: 4_920_115, vblank_cycles: 421_718 };
    /// PAL: 50 fields/s, ~25 blanked lines of 312.5.
    pub const PAL: Self = Self { field_cycles: 5_898_240, vblank_cycles: 471_859 };
}

/// Register offsets from [`GS_BASE`].
pub mod reg {
    /// Display mode (`PMODE`); display registers continue every 0x10 up to `BGCOLOR`.
    pub const PMODE: u32 = 0x0000;
    /// Last display register (`BGCOLOR`).
    pub const BGCOLOR: u32 = 0x00e0;
    /// Control/status.
    pub const CSR: u32 = 0x1000;
    /// Interrupt mask.
    pub const IMR: u32 = 0x1010;
    /// Host-local transfer direction.
    pub const BUSDIR: u32 = 0x1040;
    /// Signal/label ids.
    pub const SIGLBLID: u32 = 0x1080;
}

/// General register addresses (written through the GIF).
pub mod gp {
    /// Drawing primitive.
    pub const PRIM: u8 = 0x00;
    /// Vertex colour and texture Q.
    pub const RGBAQ: u8 = 0x01;
    /// Vertex position with fog, drawing kick.
    pub const XYZF2: u8 = 0x04;
    /// Vertex position, drawing kick.
    pub const XYZ2: u8 = 0x05;
    /// Vertex position with fog, no kick.
    pub const XYZF3: u8 = 0x0c;
    /// Vertex position, no kick.
    pub const XYZ3: u8 = 0x0d;
    /// Transfer buffers: source/destination base, width and format.
    pub const BITBLTBUF: u8 = 0x50;
    /// Transfer rectangle origins and pixel order.
    pub const TRXPOS: u8 = 0x51;
    /// Transfer rectangle size.
    pub const TRXREG: u8 = 0x52;
    /// Transfer direction; writing it starts the transfer.
    pub const TRXDIR: u8 = 0x53;
    /// Host → local transfer data.
    pub const HWREG: u8 = 0x54;
    /// Sets `SIGLBLID.SIGID` and the SIGNAL event.
    pub const SIGNAL: u8 = 0x60;
    /// Sets the FINISH event once drawing completes.
    pub const FINISH: u8 = 0x61;
    /// Sets `SIGLBLID.LBLID`.
    pub const LABEL: u8 = 0x62;
    /// Number of general registers.
    pub const COUNT: usize = 0x63;
}

/// `CSR` bits.
mod csr {
    pub(super) const SIGNAL: u64 = 1 << 0;
    pub(super) const FINISH: u64 = 1 << 1;
    pub(super) const VSINT: u64 = 1 << 3;
    /// SIGNAL, FINISH, HSINT, VSINT, EDWINT: write 1 to clear.
    pub(super) const EVENTS: u64 = 0x1f;
    pub(super) const RESET: u64 = 1 << 9;
    pub(super) const FIELD: u64 = 1 << 13;
    /// FIFO empty, revision 0x1b, id 0x55.
    pub(super) const CONSTANT: u64 = (1 << 14) | (0x1b << 16) | (0x55 << 24);
}

/// `IMR` bits masking the GS interrupt sources.
const IMR_SIGMSK: u64 = 1 << 8;
const IMR_FINISHMSK: u64 = 1 << 9;
const IMR_VSMSK: u64 = 1 << 11;
const IMR_RESET: u64 = 0x7f00;
const DISPLAY_REGISTERS: usize = (reg::BGCOLOR / 0x10) as usize + 1;

/// A host → local transfer in progress.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Upload {
    psm: Psm,
    bp: u32,
    bw: u32,
    /// Destination rectangle origin and size.
    x0: u32,
    y0: u32,
    width: u32,
    height: u32,
    /// Next pixel, relative to the origin.
    x: u32,
    y: u32,
    /// Bits received but not yet forming a whole pixel (24-bit modes
    /// straddle doublewords).
    pending: u128,
    pending_bits: u32,
}

/// GS state.
#[derive(Debug, Clone)]
pub struct Gs {
    display: [u64; DISPLAY_REGISTERS],
    csr: u64,
    imr: u64,
    busdir: u64,
    siglblid: u64,
    /// General registers, as last written.
    gp: [u64; gp::COUNT],
    vram: LocalMemory,
    upload: Option<Upload>,
    /// Drawing kicks (vertex writes that would rasterize), for diagnostics.
    pub kicks: u64,
}

impl Default for Gs {
    fn default() -> Self {
        Self {
            display: [0; DISPLAY_REGISTERS],
            csr: 0,
            imr: IMR_RESET,
            busdir: 0,
            siglblid: 0,
            gp: [0; gp::COUNT],
            vram: LocalMemory::default(),
            upload: None,
            kicks: 0,
        }
    }
}

impl Gs {
    /// Reads a 64-bit privileged register at `offset` from [`GS_BASE`].
    pub fn read64(&self, offset: u32) -> u64 {
        match offset & !7 {
            reg::CSR => self.csr | csr::CONSTANT,
            reg::IMR => self.imr,
            reg::BUSDIR => self.busdir,
            reg::SIGLBLID => self.siglblid,
            o if o <= reg::BGCOLOR => self.display[(o / 0x10) as usize],
            _ => 0,
        }
    }

    /// Writes a 64-bit privileged register.
    pub fn write64(&mut self, offset: u32, value: u64) {
        match offset & !7 {
            reg::CSR => self.write_csr(value),
            reg::IMR => self.imr = value & 0x7f00,
            reg::BUSDIR => self.busdir = value & 1,
            reg::SIGLBLID => self.siglblid = value,
            o if o <= reg::BGCOLOR => self.display[(o / 0x10) as usize] = value,
            _ => {}
        }
    }

    /// Reads one 32-bit half of a register.
    pub fn read32(&self, offset: u32) -> u32 {
        (self.read64(offset) >> ((offset & 4) * 8)) as u32
    }

    /// Writes one 32-bit half of a register, keeping the other half.
    ///
    /// `CSR` is special: its event bits are write-1-to-clear, so only the
    /// written half is applied.
    pub fn write32(&mut self, offset: u32, value: u32) {
        let shift = (offset & 4) * 8;
        let value = u64::from(value) << shift;
        if offset & !7 == reg::CSR {
            self.write_csr(value);
        } else {
            let keep = self.read64(offset) & !(u64::from(u32::MAX) << shift);
            self.write64(offset, keep | value);
        }
    }

    /// Enters vertical blank. Returns `true` if the GS interrupt fires.
    pub fn vblank_start(&mut self) -> bool {
        self.csr |= csr::VSINT;
        self.imr & IMR_VSMSK == 0
    }

    /// Leaves vertical blank: the next field begins.
    pub fn vblank_end(&mut self) {
        self.csr ^= csr::FIELD;
    }

    /// Local memory.
    pub fn vram(&self) -> &LocalMemory {
        &self.vram
    }

    /// The last value written to general register `addr`.
    pub fn register(&self, addr: u8) -> u64 {
        self.gp.get(usize::from(addr)).copied().unwrap_or(0)
    }

    /// Writes general register `addr` (from the GIF). Returns `true` if
    /// the GS interrupt fires (an unmasked SIGNAL or FINISH).
    pub fn write_register(&mut self, addr: u8, value: u64) -> bool {
        let Some(slot) = self.gp.get_mut(usize::from(addr)) else { return false };
        *slot = value;
        match addr {
            gp::XYZ2 | gp::XYZF2 => self.kicks += 1,
            gp::TRXDIR => self.start_transfer(value & 3),
            gp::HWREG => self.upload_data(value),
            gp::SIGNAL => {
                let (id, mask) = (value & 0xffff_ffff, value >> 32);
                self.siglblid = (self.siglblid & !mask) | (id & mask);
                return self.raise(csr::SIGNAL, IMR_SIGMSK);
            }
            // Drawing is immediate, so FINISH fires at once.
            gp::FINISH => return self.raise(csr::FINISH, IMR_FINISHMSK),
            gp::LABEL => {
                let (id, mask) = ((value & 0xffff_ffff) << 32, value & !0xffff_ffff);
                self.siglblid = (self.siglblid & !mask) | (id & mask);
            }
            _ => {}
        }
        false
    }

    /// Feeds host → local transfer data from the GIF's IMAGE mode.
    pub fn write_image(&mut self, qword: u128) {
        self.upload_data(qword as u64);
        self.upload_data((qword >> 64) as u64);
    }

    /// Sets a `CSR` event; returns whether its interrupt is unmasked.
    fn raise(&mut self, event: u64, mask: u64) -> bool {
        self.csr |= event;
        self.imr & mask == 0
    }

    /// `TRXDIR`: 0 starts a host → local upload, 2 copies local → local at
    /// once. Local → host (1) is not implemented; 3 stops a transfer.
    fn start_transfer(&mut self, direction: u64) {
        let bitblt = self.gp[usize::from(gp::BITBLTBUF)];
        let pos = self.gp[usize::from(gp::TRXPOS)];
        let size = self.gp[usize::from(gp::TRXREG)];
        let field = |v: u64, shift: u32, bits: u32| ((v >> shift) & ((1 << bits) - 1)) as u32;
        let (width, height) = (field(size, 0, 12), field(size, 32, 12));
        self.upload = None;
        match direction {
            0 => {
                let Some(psm) = Psm::from_bits(bitblt >> 56) else { return };
                self.upload = Some(Upload {
                    psm,
                    bp: field(bitblt, 32, 14),
                    bw: field(bitblt, 48, 6),
                    x0: field(pos, 32, 11),
                    y0: field(pos, 48, 11),
                    width,
                    height,
                    x: 0,
                    y: 0,
                    pending: 0,
                    pending_bits: 0,
                });
            }
            2 => {
                let (Some(src_psm), Some(dst_psm)) =
                    (Psm::from_bits(bitblt >> 24), Psm::from_bits(bitblt >> 56))
                else {
                    return;
                };
                let (sbp, sbw) = (field(bitblt, 0, 14), field(bitblt, 16, 6));
                let (dbp, dbw) = (field(bitblt, 32, 14), field(bitblt, 48, 6));
                let (sx, sy) = (field(pos, 0, 11), field(pos, 16, 11));
                let (dx, dy) = (field(pos, 32, 11), field(pos, 48, 11));
                for y in 0..height {
                    for x in 0..width {
                        let pixel = self.vram.read_pixel(src_psm, sbp, sbw, sx + x, sy + y);
                        self.vram.write_pixel(dst_psm, dbp, dbw, dx + x, dy + y, pixel);
                    }
                }
            }
            _ => {}
        }
    }

    /// Writes the pixels in one doubleword of upload data.
    fn upload_data(&mut self, data: u64) {
        let Some(upload) = &mut self.upload else { return };
        upload.pending |= u128::from(data) << upload.pending_bits;
        upload.pending_bits += 64;
        let bits = upload.psm.transfer_bits();
        while upload.pending_bits >= bits {
            let pixel = (upload.pending & ((1 << bits) - 1)) as u32;
            upload.pending >>= bits;
            upload.pending_bits -= bits;
            let (x, y) = (upload.x0 + upload.x, upload.y0 + upload.y);
            self.vram.write_pixel(upload.psm, upload.bp, upload.bw, x, y, pixel);
            upload.x += 1;
            if upload.x == upload.width {
                upload.x = 0;
                upload.y += 1;
                if upload.y >= upload.height {
                    self.upload = None;
                    return;
                }
            }
        }
    }

    fn write_csr(&mut self, value: u64) {
        if value & csr::RESET != 0 {
            // Registers reset; the DRAM keeps its contents.
            let vram = std::mem::take(&mut self.vram);
            *self = Self { vram, ..Self::default() };
            return;
        }
        self.csr &= !(value & csr::EVENTS);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn csr_reports_identity_and_clears_events() {
        let mut gs = Gs::default();
        assert_eq!(gs.read32(reg::CSR) >> 16, 0x551b);
        assert!(!gs.vblank_start(), "vsync masked at reset");
        assert_ne!(gs.read64(reg::CSR) & csr::VSINT, 0);
        gs.write32(reg::CSR, csr::VSINT as u32);
        assert_eq!(gs.read64(reg::CSR) & csr::VSINT, 0);
    }

    #[test]
    fn unmasked_vsync_interrupts_and_field_toggles() {
        let mut gs = Gs::default();
        gs.write64(reg::IMR, 0);
        assert!(gs.vblank_start());
        let field = gs.read64(reg::CSR) & csr::FIELD;
        gs.vblank_end();
        assert_ne!(gs.read64(reg::CSR) & csr::FIELD, field);
    }

    /// BITBLTBUF/TRXPOS/TRXREG for a host → local upload.
    fn begin_upload(
        gs: &mut Gs,
        psm: u64,
        bp: u64,
        bw: u64,
        (x, y): (u64, u64),
        (w, h): (u64, u64),
    ) {
        gs.write_register(gp::BITBLTBUF, (psm << 56) | (bw << 48) | (bp << 32));
        gs.write_register(gp::TRXPOS, (y << 48) | (x << 32));
        gs.write_register(gp::TRXREG, (h << 32) | w);
        gs.write_register(gp::TRXDIR, 0);
    }

    #[test]
    fn host_upload_fills_the_rectangle_row_by_row() {
        let mut gs = Gs::default();
        begin_upload(&mut gs, 0x00, 0x40, 1, (10, 20), (3, 2));
        for pair in [(1u64, 2u64), (3, 4), (5, 6)] {
            gs.write_register(gp::HWREG, pair.0 | (pair.1 << 32));
        }
        let pixel = |gs: &Gs, x, y| gs.vram().read_pixel(Psm::Ct32, 0x40, 1, x, y);
        assert_eq!([pixel(&gs, 10, 20), pixel(&gs, 12, 20)], [1, 3]);
        assert_eq!([pixel(&gs, 10, 21), pixel(&gs, 12, 21)], [4, 6]);
        assert!(gs.upload.is_none(), "complete");
        gs.write_register(gp::HWREG, 0xffff);
        assert_eq!(pixel(&gs, 13, 21), 0, "extra data is dropped");
    }

    #[test]
    fn upload_of_24_bit_pixels_straddles_doublewords() {
        let mut gs = Gs::default();
        begin_upload(&mut gs, 0x01, 0, 1, (0, 0), (8, 1));
        // 8 pixels × 3 bytes = 24 bytes: pixel n is 0x0n0n0n.
        let bytes: Vec<u8> = (1..=8u8).flat_map(|n| [n; 3]).collect();
        for chunk in bytes.chunks(16) {
            let mut qword = [0u8; 16];
            qword[..chunk.len()].copy_from_slice(chunk);
            gs.write_image(u128::from_le_bytes(qword));
        }
        assert_eq!(gs.vram().read_pixel(Psm::Ct24, 0, 1, 2, 0), 0x03_0303);
        assert_eq!(gs.vram().read_pixel(Psm::Ct24, 0, 1, 7, 0), 0x08_0808);
    }

    #[test]
    fn local_copy_converts_between_formats() {
        let mut gs = Gs::default();
        begin_upload(&mut gs, 0x14, 0, 2, (0, 0), (16, 1));
        gs.write_register(gp::HWREG, 0xfedc_ba98_7654_3210);
        // Copy 4 texels from T4 at (0,0) to T8 at block 0x80, (2,3).
        gs.write_register(
            gp::BITBLTBUF,
            (0x13 << 56) | (2 << 48) | (0x80 << 32) | (0x14 << 24) | (2 << 16),
        );
        gs.write_register(gp::TRXPOS, (3 << 48) | (2 << 32));
        gs.write_register(gp::TRXREG, (1 << 32) | 4);
        gs.write_register(gp::TRXDIR, 2);
        let texel = |x| gs.vram().read_pixel(Psm::T8, 0x80, 2, x, 3);
        assert_eq!([texel(2), texel(3), texel(4), texel(5)], [0, 1, 2, 3]);
    }

    #[test]
    fn signal_finish_and_label_raise_events() {
        let mut gs = Gs::default();
        assert!(!gs.write_register(gp::FINISH, 0), "masked at reset");
        assert_ne!(gs.read64(reg::CSR) & csr::FINISH, 0);
        gs.write64(reg::IMR, 0);
        assert!(gs.write_register(gp::SIGNAL, (0xff << 32) | 0x1234));
        assert_eq!(gs.read64(reg::SIGLBLID), 0x34);
        gs.write_register(gp::LABEL, (0xffff_0000 << 32) | 0xabcd_0000);
        assert_eq!(gs.read64(reg::SIGLBLID), (0xabcd_0000 << 32) | 0x34);
        gs.write32(reg::CSR, (csr::SIGNAL | csr::FINISH) as u32);
        assert_eq!(gs.read64(reg::CSR) & 3, 0);
    }

    #[test]
    fn reset_keeps_local_memory() {
        let mut gs = Gs::default();
        begin_upload(&mut gs, 0x00, 0, 1, (0, 0), (2, 1));
        gs.write_register(gp::HWREG, 0x7777);
        gs.write64(reg::IMR, 0);
        gs.write64(reg::CSR, csr::RESET);
        assert_eq!(gs.read64(reg::IMR), IMR_RESET);
        assert_eq!(gs.vram().read_pixel(Psm::Ct32, 0, 1, 0, 0), 0x7777);
    }

    #[test]
    fn drawing_kicks_are_counted() {
        let mut gs = Gs::default();
        gs.write_register(gp::XYZ2, 0);
        gs.write_register(gp::XYZ3, 0);
        assert_eq!((gs.kicks, gs.register(gp::XYZ3)), (1, 0));
    }

    #[test]
    fn display_registers_merge_32_bit_halves() {
        let mut gs = Gs::default();
        gs.write32(0x0080, 0x1111_2222);
        gs.write32(0x0084, 0x3333_4444);
        assert_eq!(gs.read64(0x0080), 0x3333_4444_1111_2222);
    }
}
