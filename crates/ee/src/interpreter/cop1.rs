//! COP1 instructions. See [`crate::fpu`] for the PS2 float format rules.

use crate::{
    Ee, Exception, Instruction,
    fpu::{self, SIGN, flag, round_toward_zero},
};

/// `fmt` field values for COP1 arithmetic.
const FMT_S: usize = 0x10;
const FMT_W: usize = 0x14;

impl Ee {
    /// COP1 (opcode 0x11).
    pub(super) fn cop1_group(&mut self, i: Instruction) {
        if !self.require_coprocessor(1) {
            return;
        }
        match i.rs() {
            0x00 => self.set_gpr32(i.rt(), self.fpu().reg(i.fs())),
            0x02 => self.set_gpr32(i.rt(), self.fpu().control(i.fs())),
            0x04 => self.set_fpr(i.fs(), self.gpr32(i.rt())),
            0x06 => {
                let value = self.gpr32(i.rt());
                self.fpu_mut().set_control(i.fs(), value);
            }
            0x08 => self.bc1(i),
            FMT_S => self.cop1_single(i),
            FMT_W if i.funct() == 0x20 => self.op_cvt_s_w(i),
            _ => self.raise(Exception::ReservedInstruction),
        }
    }

    fn bc1(&mut self, i: Instruction) {
        let condition = self.fpu().condition();
        match i.rt() {
            0x00 => self.branch(!condition, i),
            0x01 => self.branch(condition, i),
            0x02 => self.branch_likely(!condition, i),
            0x03 => self.branch_likely(condition, i),
            _ => self.raise(Exception::ReservedInstruction),
        }
    }

    /// Single-precision (`.S`) arithmetic.
    fn cop1_single(&mut self, i: Instruction) {
        let (fs, ft, fd) = (i.fs(), i.ft(), i.fd());
        let (s, t) = (self.fpu().value(fs), self.fpu().value(ft));
        match i.funct() {
            0x00 => self.write_fd(fd, s + t),
            0x01 => self.write_fd(fd, s - t),
            0x02 => self.write_fd(fd, s * t),
            0x03 => self.op_div_s(i),
            0x04 => self.op_sqrt_s(i),
            0x05 => self.write_raw(fd, self.fpu().reg(fs) & !SIGN),
            0x06 => self.set_fpr(fd, self.fpu().reg(fs)),
            0x07 => self.write_raw(fd, self.fpu().reg(fs) ^ SIGN),
            0x16 => self.op_rsqrt_s(i),
            0x18 => self.write_acc(s + t),
            0x19 => self.write_acc(s - t),
            0x1a => self.write_acc(s * t),
            0x1c => self.write_fd(fd, self.fpu().acc_value() + rounded_product(s, t)),
            0x1d => self.write_fd(fd, self.fpu().acc_value() - rounded_product(s, t)),
            0x1e => self.write_acc(self.fpu().acc_value() + rounded_product(s, t)),
            0x1f => self.write_acc(self.fpu().acc_value() - rounded_product(s, t)),
            0x24 => self.fpu_mut().set_reg(fd, s as i32 as u32),
            0x28 => self.write_raw(fd, max_bits(self.fpu().reg(fs), self.fpu().reg(ft))),
            0x29 => self.write_raw(fd, min_bits(self.fpu().reg(fs), self.fpu().reg(ft))),
            0x30 => self.fpu_mut().set_condition(false),
            0x32 => self.fpu_mut().set_condition(s == t),
            0x34 => self.fpu_mut().set_condition(s < t),
            0x36 => self.fpu_mut().set_condition(s <= t),
            _ => self.raise(Exception::ReservedInstruction),
        }
    }

    /// Sets the raw bits of FPR `index`.
    pub(crate) fn set_fpr(&mut self, index: usize, bits: u32) {
        self.fpu_mut().set_reg(index, bits);
    }

    /// Rounds an arithmetic result into `fd`, updating O/U flags.
    fn write_fd(&mut self, fd: usize, exact: f64) {
        let bits = self.fpu_mut().round(exact);
        self.fpu_mut().set_reg(fd, bits);
    }

    /// Rounds an arithmetic result into `ACC`, updating O/U flags.
    fn write_acc(&mut self, exact: f64) {
        let bits = self.fpu_mut().round(exact);
        self.fpu_mut().set_acc(bits);
    }

    /// Bitwise result (`ABS`, `NEG`, `MAX`, `MIN`): clears O/U.
    fn write_raw(&mut self, fd: usize, bits: u32) {
        self.fpu_mut().set_flags(flag::O | flag::U, false);
        self.fpu_mut().set_reg(fd, bits);
    }

    /// `DIV.S`: division by zero sets D (or I for 0/0) and yields ±max.
    fn op_div_s(&mut self, i: Instruction) {
        let (s_bits, t_bits) = (self.fpu().reg(i.fs()), self.fpu().reg(i.ft()));
        self.fpu_mut().set_flags(flag::I | flag::D, false);
        let bits = if fpu::is_zero(t_bits) {
            let flags = if fpu::is_zero(s_bits) { flag::I | flag::SI } else { flag::D | flag::SD };
            self.fpu_mut().set_flags(flags, true);
            fpu::signed_max(s_bits ^ t_bits)
        } else {
            round_toward_zero(self.fpu().value(i.fs()) / self.fpu().value(i.ft())).0
        };
        self.fpu_mut().set_reg(i.fd(), bits);
    }

    /// `SQRT.S fd, ft`: a negative operand sets I and uses its magnitude.
    fn op_sqrt_s(&mut self, i: Instruction) {
        let t_bits = self.fpu().reg(i.ft());
        self.fpu_mut().set_flags(flag::I | flag::D, false);
        let bits = if fpu::is_zero(t_bits) {
            t_bits & SIGN
        } else {
            if t_bits & SIGN != 0 {
                self.fpu_mut().set_flags(flag::I | flag::SI, true);
            }
            round_toward_zero(self.fpu().value(i.ft()).abs().sqrt()).0
        };
        self.fpu_mut().set_reg(i.fd(), bits);
    }

    /// `RSQRT.S fd, fs, ft`: computes `fs / sqrt(ft)`.
    fn op_rsqrt_s(&mut self, i: Instruction) {
        let (s_bits, t_bits) = (self.fpu().reg(i.fs()), self.fpu().reg(i.ft()));
        self.fpu_mut().set_flags(flag::I | flag::D, false);
        let bits = if fpu::is_zero(t_bits) {
            self.fpu_mut().set_flags(flag::D | flag::SD, true);
            fpu::signed_max(s_bits ^ t_bits)
        } else {
            if t_bits & SIGN != 0 {
                self.fpu_mut().set_flags(flag::I | flag::SI, true);
            }
            let root = round_toward_zero(self.fpu().value(i.ft()).abs().sqrt()).0;
            let root = fpu::operand(root);
            round_toward_zero(self.fpu().value(i.fs()) / root).0
        };
        self.fpu_mut().set_reg(i.fd(), bits);
    }

    /// `CVT.S.W`: integer to float, rounding toward zero.
    fn op_cvt_s_w(&mut self, i: Instruction) {
        let integer = self.fpu().reg(i.fs()) as i32;
        self.fpu_mut().set_reg(i.fd(), round_toward_zero(f64::from(integer)).0);
    }
}

/// The FPU rounds the product of a multiply-accumulate before the addition.
fn rounded_product(s: f64, t: f64) -> f64 {
    fpu::operand(round_toward_zero(s * t).0)
}

/// `MAX.S` compares raw bits as sign-magnitude integers.
fn max_bits(a: u32, b: u32) -> u32 {
    let (a, b) = (a as i32, b as i32);
    (if a < 0 && b < 0 { a.min(b) } else { a.max(b) }) as u32
}

/// `MIN.S` compares raw bits as sign-magnitude integers.
fn min_bits(a: u32, b: u32) -> u32 {
    let (a, b) = (a as i32, b as i32);
    (if a < 0 && b < 0 { a.max(b) } else { a.min(b) }) as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bits(value: f32) -> u32 {
        value.to_bits()
    }

    #[test]
    fn min_max_handle_sign_magnitude() {
        assert_eq!(max_bits(bits(-1.0), bits(-2.0)), bits(-1.0));
        assert_eq!(min_bits(bits(-1.0), bits(-2.0)), bits(-2.0));
        assert_eq!(max_bits(bits(-1.0), bits(2.0)), bits(2.0));
        assert_eq!(min_bits(bits(1.0), bits(2.0)), bits(1.0));
    }
}
