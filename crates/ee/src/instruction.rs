//! Raw R5900 instruction word and its bit fields.

use std::fmt;

/// A 32-bit EE instruction word with accessors for each encoding field.
///
/// ```text
///  31    26 25  21 20  16 15  11 10   6 5     0
/// | opcode |  rs  |  rt  |  rd  |  sa  | funct |   R-type
/// | opcode |  rs  |  rt  |      immediate      |   I-type
/// | opcode |          target (26 bits)         |   J-type
/// ```
///
/// COP1 instructions reuse the same bit positions as `fmt`/`ft`/`fs`/`fd`.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Instruction(pub u32);

impl Instruction {
    /// Primary opcode, bits 31..26.
    #[inline]
    pub const fn opcode(self) -> u32 {
        self.0 >> 26
    }

    /// Source register `rs` (also COP `fmt`/sub-opcode), bits 25..21.
    #[inline]
    pub const fn rs(self) -> usize {
        ((self.0 >> 21) & 0x1f) as usize
    }

    /// Target register `rt` (also COP1 `ft`, REGIMM sub-opcode), bits 20..16.
    #[inline]
    pub const fn rt(self) -> usize {
        ((self.0 >> 16) & 0x1f) as usize
    }

    /// Destination register `rd` (also COP1 `fs`), bits 15..11.
    #[inline]
    pub const fn rd(self) -> usize {
        ((self.0 >> 11) & 0x1f) as usize
    }

    /// Shift amount `sa` (also COP1 `fd`, MMI sub-opcode), bits 10..6.
    #[inline]
    pub const fn sa(self) -> u32 {
        (self.0 >> 6) & 0x1f
    }

    /// Function field, bits 5..0.
    #[inline]
    pub const fn funct(self) -> u32 {
        self.0 & 0x3f
    }

    /// Zero-extended 16-bit immediate.
    #[inline]
    pub const fn imm(self) -> u32 {
        self.0 & 0xffff
    }

    /// Sign-extended 16-bit immediate.
    #[inline]
    pub const fn simm(self) -> i32 {
        self.0 as i16 as i32
    }

    /// Sign-extended 16-bit immediate as a 64-bit value.
    #[inline]
    pub const fn simm64(self) -> u64 {
        self.0 as i16 as i64 as u64
    }

    /// Branch displacement in bytes (`simm << 2`).
    #[inline]
    pub const fn branch_offset(self) -> u32 {
        (self.simm() << 2) as u32
    }

    /// 26-bit jump target field.
    #[inline]
    pub const fn target(self) -> u32 {
        self.0 & 0x03ff_ffff
    }

    /// COP1 `ft` register.
    #[inline]
    pub const fn ft(self) -> usize {
        self.rt()
    }

    /// COP1 `fs` register.
    #[inline]
    pub const fn fs(self) -> usize {
        self.rd()
    }

    /// COP1 `fd` register.
    #[inline]
    pub const fn fd(self) -> usize {
        self.sa() as usize
    }
}

impl fmt::Debug for Instruction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Instruction({:#010x})", self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_r_type_fields() {
        // addu $v0, $a0, $a1
        let i = Instruction(0x0085_1021);
        assert_eq!((i.opcode(), i.rs(), i.rt(), i.rd()), (0, 4, 5, 2));
        assert_eq!((i.sa(), i.funct()), (0, 0x21));
    }

    #[test]
    fn sign_extends_immediates() {
        let i = Instruction(0x2402_fffc); // addiu $v0, $zero, -4
        assert_eq!(i.imm(), 0xfffc);
        assert_eq!(i.simm(), -4);
        assert_eq!(i.simm64(), (-4i64) as u64);
        assert_eq!(i.branch_offset(), (-16i32) as u32);
    }
}
