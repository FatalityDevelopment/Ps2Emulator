//! IOP interrupt controller, drives the IOP's hardware interrupt line.

/// IOP interrupt sources (bit numbers in `I_STAT`/`I_MASK`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
#[allow(missing_docs)]
pub enum IopInterrupt {
    VblankStart = 0,
    Sbus = 1,
    Cdvd = 2,
    Dma = 3,
    Timer0 = 4,
    Timer1 = 5,
    Timer2 = 6,
    Sio0 = 7,
    Sio1 = 8,
    Spu2 = 9,
    Pio = 10,
    VblankEnd = 11,
    Dvd = 12,
    Pcmcia = 13,
    Timer3 = 14,
    Timer4 = 15,
    Timer5 = 16,
    Sio2 = 17,
    Usb = 22,
    Ilink = 23,
}

/// `I_STAT` physical address (IOP side).
pub const I_STAT: u32 = 0x1f80_1070;
/// `I_MASK` physical address.
pub const I_MASK: u32 = 0x1f80_1074;
/// `I_CTRL` physical address (global enable).
pub const I_CTRL: u32 = 0x1f80_1078;

/// IOP INTC state.
#[derive(Debug, Clone, Default)]
pub struct IopIntc {
    stat: u32,
    mask: u32,
    ctrl: u32,
}

ps2_state::fields!(IopIntc { stat, mask, ctrl });

impl IopIntc {
    /// Latches an interrupt request.
    pub fn raise(&mut self, source: IopInterrupt) {
        self.stat |= 1 << source as u32;
    }

    /// Whether the IOP interrupt line is asserted.
    #[inline]
    pub fn pending(&self) -> bool {
        self.ctrl & 1 != 0 && self.stat & self.mask != 0
    }

    /// Current `I_STAT`.
    pub fn stat(&self) -> u32 {
        self.stat
    }

    /// Reads a register. Reading `I_CTRL` clears it (that is how the IOP
    /// kernel disables interrupts atomically).
    pub(crate) fn read(&mut self, addr: u32) -> Option<u32> {
        let value = self.peek(addr);
        if addr == I_CTRL {
            self.ctrl = 0;
        }
        value
    }

    /// A register as a read returns it, without clearing `I_CTRL`.
    pub(crate) fn peek(&self, addr: u32) -> Option<u32> {
        match addr {
            I_STAT => Some(self.stat),
            I_MASK => Some(self.mask),
            I_CTRL => Some(self.ctrl),
            _ => None,
        }
    }

    /// `I_STAT` is acknowledged by writing 0 bits (it is ANDed).
    pub(crate) fn write(&mut self, addr: u32, value: u32) -> bool {
        match addr {
            I_STAT => self.stat &= value,
            I_MASK => self.mask = value,
            I_CTRL => self.ctrl = value,
            _ => return false,
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn needs_ctrl_mask_and_stat() {
        let mut intc = IopIntc::default();
        intc.raise(IopInterrupt::VblankStart);
        intc.write(I_MASK, 1);
        assert!(!intc.pending(), "I_CTRL clear");
        intc.write(I_CTRL, 1);
        assert!(intc.pending());
        assert_eq!(intc.read(I_CTRL), Some(1));
        assert!(!intc.pending(), "reading I_CTRL disables interrupts");
        intc.write(I_CTRL, 1);
        intc.write(I_STAT, !1);
        assert!(!intc.pending(), "acknowledged by writing 0");
    }
}
