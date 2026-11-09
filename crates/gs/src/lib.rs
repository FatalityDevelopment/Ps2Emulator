//! Graphics Synthesizer (GS).
//!
//! Currently models the privileged register file mapped at `0x1200_0000`
//! (display configuration, `CSR`, `IMR`) and the vertical sync behaviour the
//! BIOS and games synchronise on. Rendering (GIF packets, the rasterizer)
//! is not implemented yet.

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

/// `CSR` bits.
mod csr {
    pub(super) const VSINT: u64 = 1 << 3;
    /// SIGNAL, FINISH, HSINT, VSINT, EDWINT: write 1 to clear.
    pub(super) const EVENTS: u64 = 0x1f;
    pub(super) const RESET: u64 = 1 << 9;
    pub(super) const FIELD: u64 = 1 << 13;
    /// FIFO empty, revision 0x1b, id 0x55.
    pub(super) const CONSTANT: u64 = (1 << 14) | (0x1b << 16) | (0x55 << 24);
}

/// `IMR` bit masking the vsync interrupt.
const IMR_VSMSK: u64 = 1 << 11;
const IMR_RESET: u64 = 0x7f00;
const DISPLAY_REGISTERS: usize = (reg::BGCOLOR / 0x10) as usize + 1;

/// GS state.
#[derive(Debug, Clone)]
pub struct Gs {
    display: [u64; DISPLAY_REGISTERS],
    csr: u64,
    imr: u64,
    busdir: u64,
    siglblid: u64,
}

impl Default for Gs {
    fn default() -> Self {
        Self { display: [0; DISPLAY_REGISTERS], csr: 0, imr: IMR_RESET, busdir: 0, siglblid: 0 }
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

    fn write_csr(&mut self, value: u64) {
        if value & csr::RESET != 0 {
            *self = Self::default();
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

    #[test]
    fn display_registers_merge_32_bit_halves() {
        let mut gs = Gs::default();
        gs.write32(0x0080, 0x1111_2222);
        gs.write32(0x0084, 0x3333_4444);
        assert_eq!(gs.read64(0x0080), 0x3333_4444_1111_2222);
    }
}
