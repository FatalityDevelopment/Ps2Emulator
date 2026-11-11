//! A small x86-64 assembler: the instructions the block compiler emits,
//! with labels for jumps. It only produces bytes, on any host.

/// A general-purpose register (its encoding number).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
pub(crate) enum Reg {
    Rax = 0,
    Rcx = 1,
    Rdx = 2,
    Rbx = 3,
    Rsp = 4,
    Rbp = 5,
    Rsi = 6,
    Rdi = 7,
    R8 = 8,
    R9 = 9,
    R10 = 10,
    R11 = 11,
    R12 = 12,
    R13 = 13,
    R14 = 14,
    R15 = 15,
}

/// Two-operand integer operations `destination = destination op source`
/// (`Cmp` and `Test` only set the flags); the value is the opcode of the
/// `r/m64, r64` form.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
pub(crate) enum Alu {
    Add = 0x01,
    Or = 0x09,
    And = 0x21,
    Sub = 0x29,
    Xor = 0x31,
    Cmp = 0x39,
    Test = 0x85,
}

/// Shifts by a constant; the value is the opcode extension.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Shift {
    Left = 4,
    Right = 5,
    RightArithmetic = 7,
}

/// Jump conditions (the low nibble of the `Jcc` opcode).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Condition {
    Zero = 4,
    NotZero = 5,
}

/// A jump target, bound to a position with [`Assembler::bind`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AsmLabel(usize);

/// Why [`Assembler::finish`] failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AsmError {
    /// A jump refers to a label that was never bound.
    UnboundLabel,
    /// A label was bound twice.
    DuplicateLabel,
}

/// Machine code under construction.
#[derive(Debug, Default)]
pub(crate) struct Assembler {
    code: Vec<u8>,
    /// Position of each label, once bound.
    labels: Vec<Option<usize>>,
    /// Positions of 32-bit displacements to patch, with their label.
    fixups: Vec<(usize, AsmLabel)>,
    duplicate: bool,
}

impl Assembler {
    /// A new, unbound label.
    pub(crate) fn label(&mut self) -> AsmLabel {
        self.labels.push(None);
        AsmLabel(self.labels.len() - 1)
    }

    /// Binds `label` to the current position.
    pub(crate) fn bind(&mut self, label: AsmLabel) {
        self.duplicate |= self.labels[label.0].replace(self.code.len()).is_some();
    }

    /// `mov destination, immediate` (the short zero-extending form when the
    /// value fits 32 bits).
    pub(crate) fn mov_immediate(&mut self, destination: Reg, value: u64) {
        let register = destination as u8;
        if let Ok(value) = u32::try_from(value) {
            if register >= 8 {
                self.code.push(0x41);
            }
            self.code.push(0xb8 + (register & 7));
            self.code.extend(value.to_le_bytes());
        } else {
            self.code.push(0x48 | (register >> 3));
            self.code.push(0xb8 + (register & 7));
            self.code.extend(value.to_le_bytes());
        }
    }

    /// `mov destination, source`.
    pub(crate) fn mov(&mut self, destination: Reg, source: Reg) {
        self.register_form(0x89, source, destination);
    }

    /// `mov destination, [base + displacement]` (64 bits).
    pub(crate) fn load(&mut self, destination: Reg, base: Reg, displacement: i32) {
        self.memory_form(0x8b, destination, base, displacement);
    }

    /// `mov [base + displacement], source` (64 bits).
    pub(crate) fn store(&mut self, base: Reg, displacement: i32, source: Reg) {
        self.memory_form(0x89, source, base, displacement);
    }

    /// `operation destination, source` (64 bits).
    pub(crate) fn alu(&mut self, operation: Alu, destination: Reg, source: Reg) {
        self.register_form(operation as u8, source, destination);
    }

    /// `shl`/`shr`/`sar destination, count` (64 bits; `count` < 64).
    pub(crate) fn shift(&mut self, shift: Shift, destination: Reg, count: u8) {
        let register = destination as u8;
        self.code.extend([
            0x48 | (register >> 3),
            0xc1,
            0xc0 | ((shift as u8) << 3) | (register & 7),
        ]);
        self.code.push(count);
    }

    /// `jmp label`.
    pub(crate) fn jump(&mut self, label: AsmLabel) {
        self.code.push(0xe9);
        self.displacement_to(label);
    }

    /// `jcc label`.
    pub(crate) fn jump_if(&mut self, condition: Condition, label: AsmLabel) {
        self.code.extend([0x0f, 0x80 | condition as u8]);
        self.displacement_to(label);
    }

    /// `ret`.
    pub(crate) fn ret(&mut self) {
        self.code.push(0xc3);
    }

    /// Resolves the jumps and returns the code.
    pub(crate) fn finish(mut self) -> Result<Vec<u8>, AsmError> {
        if self.duplicate {
            return Err(AsmError::DuplicateLabel);
        }
        for &(at, label) in &self.fixups {
            let target = self.labels[label.0].ok_or(AsmError::UnboundLabel)?;
            // Relative to the end of the 4-byte displacement.
            let relative = target as i64 - (at as i64 + 4);
            let relative = i32::try_from(relative).expect("blocks are far smaller than 2 GiB");
            self.code[at..at + 4].copy_from_slice(&relative.to_le_bytes());
        }
        Ok(self.code)
    }

    /// A 32-bit displacement to `label`, patched by [`Self::finish`].
    fn displacement_to(&mut self, label: AsmLabel) {
        self.fixups.push((self.code.len(), label));
        self.code.extend([0; 4]);
    }

    /// `REX.W opcode /r` with a register as `r/m`.
    fn register_form(&mut self, opcode: u8, reg: Reg, rm: Reg) {
        let (reg, rm) = (reg as u8, rm as u8);
        self.code.extend([
            0x48 | ((reg >> 3) << 2) | (rm >> 3),
            opcode,
            0xc0 | ((reg & 7) << 3) | (rm & 7),
        ]);
    }

    /// `REX.W opcode /r` with `[base + disp32]` as `r/m`.
    fn memory_form(&mut self, opcode: u8, reg: Reg, base: Reg, displacement: i32) {
        let (reg, base) = (reg as u8, base as u8);
        self.code.extend([
            0x48 | ((reg >> 3) << 2) | (base >> 3),
            opcode,
            0x80 | ((reg & 7) << 3) | (base & 7),
        ]);
        // RSP and R12 as a base are spelled with a SIB byte.
        if base & 7 == 4 {
            self.code.push(0x24);
        }
        self.code.extend(displacement.to_le_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assemble(build: impl FnOnce(&mut Assembler)) -> Vec<u8> {
        let mut assembler = Assembler::default();
        build(&mut assembler);
        assembler.finish().unwrap()
    }

    #[test]
    fn encodings_follow_the_instruction_formats() {
        // Encoded by hand from the Intel manual (REX.W, ModRM, SIB).
        assert_eq!(assemble(|a| a.load(Reg::Rax, Reg::Rdi, 8)), [0x48, 0x8b, 0x87, 8, 0, 0, 0]);
        assert_eq!(
            assemble(|a| a.store(Reg::Rdi, 0x10, Reg::R9)),
            [0x4c, 0x89, 0x8f, 0x10, 0, 0, 0]
        );
        assert_eq!(
            assemble(|a| a.load(Reg::R10, Reg::R12, -8)),
            [0x4d, 0x8b, 0x94, 0x24, 0xf8, 0xff, 0xff, 0xff],
            "R12 base takes a SIB byte"
        );
        assert_eq!(assemble(|a| a.alu(Alu::Add, Reg::Rcx, Reg::Rdx)), [0x48, 0x01, 0xd1]);
        assert_eq!(assemble(|a| a.alu(Alu::Xor, Reg::R8, Reg::Rax)), [0x49, 0x31, 0xc0]);
        assert_eq!(assemble(|a| a.alu(Alu::Test, Reg::R11, Reg::R11)), [0x4d, 0x85, 0xdb]);
        assert_eq!(assemble(|a| a.mov(Reg::Rax, Reg::Rsi)), [0x48, 0x89, 0xf0]);
        assert_eq!(assemble(|a| a.mov_immediate(Reg::Rcx, 5)), [0xb9, 5, 0, 0, 0]);
        assert_eq!(assemble(|a| a.mov_immediate(Reg::R9, 5)), [0x41, 0xb9, 5, 0, 0, 0]);
        assert_eq!(
            assemble(|a| a.mov_immediate(Reg::R8, 0x1122_3344_5566_7788)),
            [0x49, 0xb8, 0x88, 0x77, 0x66, 0x55, 0x44, 0x33, 0x22, 0x11]
        );
        assert_eq!(assemble(|a| a.shift(Shift::Left, Reg::Rdx, 3)), [0x48, 0xc1, 0xe2, 3]);
        assert_eq!(
            assemble(|a| a.shift(Shift::RightArithmetic, Reg::R10, 63)),
            [0x49, 0xc1, 0xfa, 63]
        );
        assert_eq!(assemble(Assembler::ret), [0xc3]);
    }

    #[test]
    fn jumps_are_resolved_in_both_directions() {
        let code = assemble(|a| {
            let (back, forward) = (a.label(), a.label());
            a.bind(back);
            a.jump_if(Condition::NotZero, forward); // 6 bytes: skips the jmp
            a.jump(back); // 5 bytes: back to offset 0
            a.bind(forward);
            a.ret();
        });
        assert_eq!(code, [0x0f, 0x85, 5, 0, 0, 0, 0xe9, 0xf5, 0xff, 0xff, 0xff, 0xc3]);
    }

    #[test]
    fn labels_must_be_bound_exactly_once() {
        let mut unbound = Assembler::default();
        let label = unbound.label();
        unbound.jump(label);
        assert_eq!(unbound.finish(), Err(AsmError::UnboundLabel));

        let mut twice = Assembler::default();
        let label = twice.label();
        twice.bind(label);
        twice.bind(label);
        assert_eq!(twice.finish(), Err(AsmError::DuplicateLabel));
    }
}
