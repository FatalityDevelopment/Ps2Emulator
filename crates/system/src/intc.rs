//! EE interrupt controller (INTC), drives the EE's INT0 line.

/// INTC interrupt sources (bit numbers in `I_STAT`/`I_MASK`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
#[allow(missing_docs)]
pub enum Interrupt {
    Gs = 0,
    Sbus = 1,
    VblankStart = 2,
    VblankEnd = 3,
    Vif0 = 4,
    Vif1 = 5,
    Vu0 = 6,
    Vu1 = 7,
    Ipu = 8,
    Timer0 = 9,
    Timer1 = 10,
    Timer2 = 11,
    Timer3 = 12,
    Sfifo = 13,
    Vu0Watchdog = 14,
}

/// `I_STAT` physical address.
pub const I_STAT: u32 = 0x1000_f000;
/// `I_MASK` physical address.
pub const I_MASK: u32 = 0x1000_f010;

const VALID_BITS: u32 = 0x7fff;

/// INTC state.
#[derive(Debug, Clone, Default)]
pub struct Intc {
    stat: u32,
    mask: u32,
}

ps2_state::fields!(Intc { stat, mask });

impl Intc {
    /// Latches an interrupt request.
    pub fn raise(&mut self, source: Interrupt) {
        self.stat |= 1 << source as u32;
    }

    /// Whether INT0 should be asserted.
    #[inline]
    pub fn pending(&self) -> bool {
        self.stat & self.mask != 0
    }

    /// Current `I_STAT`.
    pub fn stat(&self) -> u32 {
        self.stat
    }

    /// Current `I_MASK`.
    pub fn mask(&self) -> u32 {
        self.mask
    }

    pub(crate) fn read(&self, addr: u32) -> Option<u32> {
        match addr {
            I_STAT => Some(self.stat),
            I_MASK => Some(self.mask),
            _ => None,
        }
    }

    /// `I_STAT` bits are cleared by writing 1; `I_MASK` bits toggle on 1.
    pub(crate) fn write(&mut self, addr: u32, value: u32) -> bool {
        match addr {
            I_STAT => self.stat &= !value,
            I_MASK => self.mask ^= value & VALID_BITS,
            _ => return false,
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stat_is_write_one_to_clear_and_mask_toggles() {
        let mut intc = Intc::default();
        intc.raise(Interrupt::VblankStart);
        assert!(!intc.pending());
        intc.write(I_MASK, 1 << 2);
        assert!(intc.pending());
        intc.write(I_STAT, 1 << 2);
        assert!(!intc.pending());
        intc.write(I_MASK, 1 << 2);
        assert_eq!(intc.mask(), 0);
    }
}
