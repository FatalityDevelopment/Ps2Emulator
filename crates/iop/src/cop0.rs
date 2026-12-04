//! COP0: system control coprocessor of the R3000A.

/// COP0 register numbers.
pub mod reg {
    /// Breakpoint on execute address.
    pub const BPC: usize = 3;
    /// Breakpoint on data access address.
    pub const BDA: usize = 5;
    /// Jump destination (debug).
    pub const JUMPDEST: usize = 6;
    /// Breakpoint control.
    pub const DCIC: usize = 7;
    /// Faulting virtual address.
    pub const BAD_VADDR: usize = 8;
    /// Data access breakpoint mask.
    pub const BDAM: usize = 9;
    /// Execute breakpoint mask.
    pub const BPCM: usize = 11;
    /// Processor status.
    pub const STATUS: usize = 12;
    /// Exception cause.
    pub const CAUSE: usize = 13;
    /// Exception return address.
    pub const EPC: usize = 14;
    /// Processor revision.
    pub const PRID: usize = 15;
}

/// `Status` bits.
pub(crate) mod status {
    /// Current interrupt enable.
    pub(crate) const IEC: u32 = 1 << 0;
    /// The 3-level KU/IE stack (KUo IEo KUp IEp KUc IEc).
    pub(crate) const MODE_STACK: u32 = 0x3f;
    /// Isolate cache: stores do not reach memory.
    pub(crate) const ISC: u32 = 1 << 16;
    /// Bootstrap exception vectors.
    pub(crate) const BEV: u32 = 1 << 22;
}

/// `Cause` bits.
pub(crate) mod cause {
    pub(crate) const EXC_CODE: u32 = 0x1f << 2;
    /// Hardware interrupt line from the IOP INTC.
    pub(crate) const IP2: u32 = 1 << 10;
    pub(crate) const IP_MASK: u32 = 0xff << 8;
    pub(crate) const CE_SHIFT: u32 = 28;
    pub(crate) const CE: u32 = 0b11 << CE_SHIFT;
    pub(crate) const BD: u32 = 1 << 31;
}

const PRID_IOP: u32 = 0x1f;
/// `Cause` bits writable by `MTC0` (software interrupts).
const CAUSE_WRITABLE: u32 = 0x300;

/// COP0 register file.
#[derive(Debug, Clone)]
pub struct Cop0 {
    regs: [u32; 16],
}

ps2_state::fields!(Cop0 { regs });

impl Default for Cop0 {
    fn default() -> Self {
        let mut regs = [0; 16];
        regs[reg::STATUS] = status::BEV;
        regs[reg::PRID] = PRID_IOP;
        Self { regs }
    }
}

impl Cop0 {
    /// Reads a register as seen by `MFC0` (unmapped registers read 0).
    pub fn read(&self, index: usize) -> u32 {
        self.regs.get(index).copied().unwrap_or(0)
    }

    /// Writes a register as `MTC0` does.
    pub fn write(&mut self, index: usize, value: u32) {
        match index {
            reg::CAUSE => {
                let cause = self.regs[reg::CAUSE];
                self.regs[reg::CAUSE] = (cause & !CAUSE_WRITABLE) | (value & CAUSE_WRITABLE);
            }
            reg::PRID | reg::BAD_VADDR => {}
            _ if index < self.regs.len() => self.regs[index] = value,
            _ => {}
        }
    }

    pub(crate) fn set(&mut self, index: usize, value: u32) {
        self.regs[index] = value;
    }

    /// Current `Status`.
    pub fn status(&self) -> u32 {
        self.regs[reg::STATUS]
    }

    /// Current `Cause`.
    pub fn cause(&self) -> u32 {
        self.regs[reg::CAUSE]
    }

    pub(crate) fn set_status(&mut self, value: u32) {
        self.regs[reg::STATUS] = value;
    }

    pub(crate) fn set_cause(&mut self, value: u32) {
        self.regs[reg::CAUSE] = value;
    }

    /// Whether stores are currently isolated from memory.
    #[inline]
    pub fn cache_isolated(&self) -> bool {
        self.status() & status::ISC != 0
    }

    /// Whether an unmasked interrupt is pending and enabled.
    #[inline]
    pub(crate) fn interrupt_pending(&self) -> bool {
        let status = self.status();
        let pending = self.cause() & status & cause::IP_MASK;
        status & status::IEC != 0 && pending != 0
    }

    /// Pushes the mode stack on exception entry (kernel mode, IE off).
    pub(crate) fn enter_exception(&mut self) {
        let status = self.status();
        let stack = (status << 2) & status::MODE_STACK;
        self.set_status((status & !status::MODE_STACK) | stack);
    }

    /// `RFE`: pops the mode stack (the oldest entry is kept).
    pub(crate) fn return_from_exception(&mut self) {
        let status = self.status();
        self.set_status((status & !0xf) | ((status & status::MODE_STACK) >> 2));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mode_stack_push_and_pop() {
        let mut cop0 = Cop0::default();
        cop0.set_status(0b00_01_01);
        cop0.enter_exception();
        assert_eq!(cop0.status() & status::MODE_STACK, 0b01_01_00);
        cop0.return_from_exception();
        assert_eq!(cop0.status() & status::MODE_STACK, 0b01_01_01);
    }

    #[test]
    fn only_software_interrupt_bits_of_cause_are_writable() {
        let mut cop0 = Cop0::default();
        cop0.write(reg::CAUSE, 0xffff_ffff);
        assert_eq!(cop0.cause(), CAUSE_WRITABLE);
        assert_eq!(cop0.read(reg::PRID), PRID_IOP);
    }
}
