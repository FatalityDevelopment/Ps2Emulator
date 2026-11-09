//! COP0 instructions: register moves, TLB maintenance and exception return.

use super::ExecResult;
use crate::{
    Ee, Exception, Instruction,
    cop0::{reg, status},
};

impl Ee {
    /// COP0 (opcode 0x10).
    pub(super) fn cop0_group(&mut self, i: Instruction) -> ExecResult {
        if !self.require_coprocessor(0) {
            return Ok(());
        }
        match i.rs() {
            0x00 => self.set_gpr32(i.rt(), self.cop0.read(i.rd())),
            0x04 => self.cop0.write(i.rd(), self.gpr32(i.rt())),
            0x08 => self.bc0(i),
            0x10 => match i.funct() {
                0x01 => self.cop0.tlb_read(),
                0x02 => self.cop0.tlb_write_indexed(),
                0x06 => self.cop0.tlb_write_random(),
                0x08 => self.cop0.tlb_probe(),
                0x18 => self.op_eret(),
                0x38 => self.set_eie(true),
                0x39 => self.set_eie(false),
                _ => self.raise(Exception::ReservedInstruction),
            },
            _ => self.raise(Exception::ReservedInstruction),
        }
        Ok(())
    }

    /// `BC0F`/`BC0T`/`BC0FL`/`BC0TL`, testing the CPCOND0 line.
    fn bc0(&mut self, i: Instruction) {
        let condition = self.cpcond0;
        match i.rt() {
            0x00 => self.branch(!condition, i),
            0x01 => self.branch(condition, i),
            0x02 => self.branch_likely(!condition, i),
            0x03 => self.branch_likely(condition, i),
            _ => self.raise(Exception::ReservedInstruction),
        }
    }

    /// `ERET`: returns from an exception. Has no delay slot.
    fn op_eret(&mut self) {
        let status = self.cop0.status();
        if status & status::ERL != 0 {
            self.cop0.set_status(status & !status::ERL);
            self.set_pc(self.cop0.read(reg::ERROR_EPC));
        } else {
            self.cop0.set_status(status & !status::EXL);
            self.set_pc(self.cop0.read(reg::EPC));
        }
    }

    /// `EI`/`DI`: only effective in kernel mode or when `Status.EDI` is set.
    fn set_eie(&mut self, enable: bool) {
        let status = self.cop0.status();
        if self.cop0.is_kernel_mode() || status & status::EDI != 0 {
            let status = if enable { status | status::EIE } else { status & !status::EIE };
            self.cop0.set_status(status);
        }
    }
}
