//! Integer arithmetic that can raise an overflow exception.
//!
//! On overflow the destination register is left unchanged.

use crate::{Ee, Exception, Instruction};

impl Ee {
    pub(super) fn op_add(&mut self, i: Instruction) {
        let result = (self.gpr32(i.rs()) as i32).checked_add(self.gpr32(i.rt()) as i32);
        self.write_or_overflow32(i.rd(), result);
    }

    pub(super) fn op_addi(&mut self, i: Instruction) {
        let result = (self.gpr32(i.rs()) as i32).checked_add(i.simm());
        self.write_or_overflow32(i.rt(), result);
    }

    pub(super) fn op_sub(&mut self, i: Instruction) {
        let result = (self.gpr32(i.rs()) as i32).checked_sub(self.gpr32(i.rt()) as i32);
        self.write_or_overflow32(i.rd(), result);
    }

    pub(super) fn op_dadd(&mut self, i: Instruction) {
        let result = (self.gpr64(i.rs()) as i64).checked_add(self.gpr64(i.rt()) as i64);
        self.write_or_overflow64(i.rd(), result);
    }

    pub(super) fn op_daddi(&mut self, i: Instruction) {
        let result = (self.gpr64(i.rs()) as i64).checked_add(i.simm64() as i64);
        self.write_or_overflow64(i.rt(), result);
    }

    pub(super) fn op_dsub(&mut self, i: Instruction) {
        let result = (self.gpr64(i.rs()) as i64).checked_sub(self.gpr64(i.rt()) as i64);
        self.write_or_overflow64(i.rd(), result);
    }

    fn write_or_overflow32(&mut self, rd: usize, result: Option<i32>) {
        match result {
            Some(value) => self.set_gpr32(rd, value as u32),
            None => self.raise(Exception::Overflow),
        }
    }

    fn write_or_overflow64(&mut self, rd: usize, result: Option<i64>) {
        match result {
            Some(value) => self.set_gpr64(rd, value as u64),
            None => self.raise(Exception::Overflow),
        }
    }
}
