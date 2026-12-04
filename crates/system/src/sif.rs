//! SIF (subsystem interface) registers shared between the EE and the IOP.
//!
//! The EE sees them at `0x1000_f200`, the IOP at `0x1d00_0000`. Each side
//! sets bits in its own flag register and clears bits in the other's.

const MSCOM: u32 = 0x1000_f200;
const SMCOM: u32 = 0x1000_f210;
const MSFLG: u32 = 0x1000_f220;
const SMFLG: u32 = 0x1000_f230;
/// EE-side control register; bit 18 interrupts the IOP (SBUS).
pub const CTRL: u32 = 0x1000_f240;
const BD6: u32 = 0x1000_f260;

/// IOP-side register window.
pub const IOP_BASE: u32 = 0x1d00_0000;
/// End of the IOP-side window.
pub const IOP_END: u32 = 0x1d00_0100;
/// EE `CTRL` bit that raises the IOP SBUS interrupt.
pub const CTRL_IOP_INTERRUPT: u32 = 1 << 18;
/// Bits the IOP always reads as set in `CTRL`.
const CTRL_IOP_READ_SET: u32 = 0xf000_0002;

/// SIF mailbox state.
#[derive(Debug, Clone, Default)]
pub struct Sif {
    /// Main (EE) to sub (IOP) command word.
    pub mscom: u32,
    /// Sub (IOP) to main (EE) command word.
    pub smcom: u32,
    /// Main to sub flags.
    pub msflg: u32,
    /// Sub to main flags.
    pub smflg: u32,
    /// Control register.
    pub ctrl: u32,
    /// BD6 register.
    pub bd6: u32,
}

ps2_state::fields!(Sif { mscom, smcom, msflg, smflg, ctrl, bd6 });

impl Sif {
    pub(crate) fn read(&self, addr: u32) -> Option<u32> {
        Some(match addr {
            MSCOM => self.mscom,
            SMCOM => self.smcom,
            MSFLG => self.msflg,
            SMFLG => self.smflg,
            CTRL => self.ctrl,
            BD6 => self.bd6,
            _ => return None,
        })
    }

    /// EE-side writes: `MSFLG` bits are set, `SMFLG` bits are cleared.
    pub(crate) fn write(&mut self, addr: u32, value: u32) -> bool {
        match addr {
            MSCOM => self.mscom = value,
            MSFLG => self.msflg |= value,
            SMFLG => self.smflg &= !value,
            CTRL => self.ctrl = value,
            BD6 => self.bd6 = value,
            // SMCOM is written by the IOP only.
            _ => return false,
        }
        true
    }

    /// IOP-side reads (`0x1d00_00x0`).
    pub(crate) fn iop_read(&self, addr: u32) -> Option<u32> {
        Some(match addr & 0xf0 {
            0x00 => self.mscom,
            0x10 => self.smcom,
            0x20 => self.msflg,
            0x30 => self.smflg,
            0x40 => self.ctrl | CTRL_IOP_READ_SET,
            0x60 => 0,
            _ => return None,
        })
    }

    /// IOP-side writes: `SMFLG` bits are set, `MSFLG` bits are cleared, and
    /// `CTRL` bits 4..7 toggle.
    pub(crate) fn iop_write(&mut self, addr: u32, value: u32) -> bool {
        match addr & 0xf0 {
            // MSCOM is written by the EE only.
            0x00 => {}
            0x10 => self.smcom = value,
            0x20 => self.msflg &= !value,
            0x30 => self.smflg |= value,
            0x40 => {
                if value & 0xa0 != 0 {
                    self.ctrl = (self.ctrl & !0xf000) | 0x2000;
                }
                self.ctrl ^= value & 0xf0;
            }
            0x60 => self.bd6 = 0,
            _ => return false,
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flag_registers_are_set_by_owner_and_cleared_by_peer() {
        let mut sif = Sif::default();
        sif.iop_write(IOP_BASE + 0x30, 0x1_0000);
        assert_eq!(sif.read(SMFLG), Some(0x1_0000));
        sif.write(SMFLG, 0x1_0000);
        assert_eq!(sif.smflg, 0);

        sif.write(MSFLG, 0x2);
        assert_eq!(sif.iop_read(IOP_BASE + 0x20), Some(0x2));
        sif.iop_write(IOP_BASE + 0x20, 0x2);
        assert_eq!(sif.msflg, 0);
    }
}
