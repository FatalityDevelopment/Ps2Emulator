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

/// The general-purpose registers by number.
const GPR: [Reg; 16] = [
    Reg::Rax,
    Reg::Rcx,
    Reg::Rdx,
    Reg::Rbx,
    Reg::Rsp,
    Reg::Rbp,
    Reg::Rsi,
    Reg::Rdi,
    Reg::R8,
    Reg::R9,
    Reg::R10,
    Reg::R11,
    Reg::R12,
    Reg::R13,
    Reg::R14,
    Reg::R15,
];

/// An SSE register, `xmm0` to `xmm15`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Xmm(pub(crate) u8);

/// Two-operand SSE operations on four 32-bit lanes, `destination =
/// destination op source` (or `op source` for the one-operand ones): the
/// mandatory prefix and the opcode byte after `0x0f`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Packed {
    /// `addps`.
    FloatAdd,
    /// `subps`.
    FloatSub,
    /// `mulps`.
    FloatMul,
    /// `divps`.
    FloatDiv,
    /// `sqrtps` (one operand).
    FloatSqrt,
    /// `pand`.
    And,
    /// `pandn`: `!destination & source`.
    AndNot,
    /// `por`.
    Or,
    /// `pxor`.
    Xor,
    /// `paddd`.
    Add,
    /// `psubd`.
    Sub,
    /// `pcmpeqd`.
    Equal,
    /// `pcmpgtd` (signed).
    Greater,
    /// `cvttps2dq` (one operand).
    FloatToInt,
    /// `cvtdq2ps` (one operand).
    IntToFloat,
    /// `packssdw`.
    PackWords,
    /// `packsswb`.
    PackBytes,
    /// `pshufb` (SSSE3).
    ShuffleBytes,
    /// `paddb`.
    AddBytes,
    /// `paddw`.
    AddHalves,
    /// `psubb`.
    SubBytes,
    /// `psubw`.
    SubHalves,
    /// `paddsb`.
    AddBytesSigned,
    /// `paddsw`.
    AddHalvesSigned,
    /// `psubsb`.
    SubBytesSigned,
    /// `psubsw`.
    SubHalvesSigned,
    /// `paddusb`.
    AddBytesUnsigned,
    /// `paddusw`.
    AddHalvesUnsigned,
    /// `psubusb`.
    SubBytesUnsigned,
    /// `psubusw`.
    SubHalvesUnsigned,
    /// `pcmpeqb`.
    EqualBytes,
    /// `pcmpeqw`.
    EqualHalves,
    /// `pcmpgtb`.
    GreaterBytes,
    /// `pcmpgtw`.
    GreaterHalves,
    /// `pmaxsw`.
    MaxHalves,
    /// `pminsw`.
    MinHalves,
    /// `packuswb`.
    PackBytesUnsigned,
    /// `punpcklbw`.
    InterleaveLowBytes,
    /// `punpcklwd`.
    InterleaveLowHalves,
    /// `punpckldq`.
    InterleaveLowWords,
    /// `punpcklqdq`.
    InterleaveLowDoubles,
    /// `punpckhbw`.
    InterleaveHighBytes,
    /// `punpckhwd`.
    InterleaveHighHalves,
    /// `punpckhdq`.
    InterleaveHighWords,
    /// `punpckhqdq`.
    InterleaveHighDoubles,
}

impl Packed {
    /// The mandatory prefix (if any) and the opcode bytes after `0x0f`.
    const fn encoding(self) -> (Option<u8>, &'static [u8]) {
        match self {
            Self::FloatAdd => (None, &[0x58]),
            Self::FloatSub => (None, &[0x5c]),
            Self::FloatMul => (None, &[0x59]),
            Self::FloatDiv => (None, &[0x5e]),
            Self::FloatSqrt => (None, &[0x51]),
            Self::And => (Some(0x66), &[0xdb]),
            Self::AndNot => (Some(0x66), &[0xdf]),
            Self::Or => (Some(0x66), &[0xeb]),
            Self::Xor => (Some(0x66), &[0xef]),
            Self::Add => (Some(0x66), &[0xfe]),
            Self::Sub => (Some(0x66), &[0xfa]),
            Self::Equal => (Some(0x66), &[0x76]),
            Self::Greater => (Some(0x66), &[0x66]),
            Self::FloatToInt => (Some(0xf3), &[0x5b]),
            Self::IntToFloat => (None, &[0x5b]),
            Self::PackWords => (Some(0x66), &[0x6b]),
            Self::PackBytes => (Some(0x66), &[0x63]),
            Self::ShuffleBytes => (Some(0x66), &[0x38, 0x00]),
            Self::AddBytes => (Some(0x66), &[0xfc]),
            Self::AddHalves => (Some(0x66), &[0xfd]),
            Self::SubBytes => (Some(0x66), &[0xf8]),
            Self::SubHalves => (Some(0x66), &[0xf9]),
            Self::AddBytesSigned => (Some(0x66), &[0xec]),
            Self::AddHalvesSigned => (Some(0x66), &[0xed]),
            Self::SubBytesSigned => (Some(0x66), &[0xe8]),
            Self::SubHalvesSigned => (Some(0x66), &[0xe9]),
            Self::AddBytesUnsigned => (Some(0x66), &[0xdc]),
            Self::AddHalvesUnsigned => (Some(0x66), &[0xdd]),
            Self::SubBytesUnsigned => (Some(0x66), &[0xd8]),
            Self::SubHalvesUnsigned => (Some(0x66), &[0xd9]),
            Self::EqualBytes => (Some(0x66), &[0x74]),
            Self::EqualHalves => (Some(0x66), &[0x75]),
            Self::GreaterBytes => (Some(0x66), &[0x64]),
            Self::GreaterHalves => (Some(0x66), &[0x65]),
            Self::MaxHalves => (Some(0x66), &[0xee]),
            Self::MinHalves => (Some(0x66), &[0xea]),
            Self::PackBytesUnsigned => (Some(0x66), &[0x67]),
            Self::InterleaveLowBytes => (Some(0x66), &[0x60]),
            Self::InterleaveLowHalves => (Some(0x66), &[0x61]),
            Self::InterleaveLowWords => (Some(0x66), &[0x62]),
            Self::InterleaveLowDoubles => (Some(0x66), &[0x6c]),
            Self::InterleaveHighBytes => (Some(0x66), &[0x68]),
            Self::InterleaveHighHalves => (Some(0x66), &[0x69]),
            Self::InterleaveHighWords => (Some(0x66), &[0x6a]),
            Self::InterleaveHighDoubles => (Some(0x66), &[0x6d]),
        }
    }
}

/// Shifts of each 32-bit lane by a constant; the value is the opcode
/// extension of `66 0f 72 /n ib`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LaneShift {
    /// `psrld`.
    Right = 2,
    /// `psrad`.
    RightArithmetic = 4,
    /// `pslld`.
    Left = 6,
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
    /// Unsigned less than (carry set).
    Below = 2,
    Zero = 4,
    NotZero = 5,
    /// The sign flag is set.
    Negative = 8,
    /// Signed less than.
    Less = 0xc,
}

/// Bytes moved by a memory access.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Size {
    Byte,
    Half,
    Word,
    Double,
}

/// The memory operand `[base + index * scale + displacement]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Indexed {
    pub(crate) base: Reg,
    pub(crate) index: Reg,
    /// 1, 2, 4 or 8.
    pub(crate) scale: u8,
    pub(crate) displacement: i32,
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

    /// `mov destination, immediate` in the long form whatever the value,
    /// so the code's length does not depend on it.
    pub(crate) fn mov_immediate64(&mut self, destination: Reg, value: u64) {
        let register = destination as u8;
        self.code.push(0x48 | (register >> 3));
        self.code.push(0xb8 + (register & 7));
        self.code.extend(value.to_le_bytes());
    }

    /// `jmp qword [base]`. Not for RSP, RBP, R12 or R13, whose plain forms
    /// encode other addressing modes.
    pub(crate) fn jump_through(&mut self, base: Reg) {
        let base = base as u8;
        debug_assert!(!matches!(base & 7, 4 | 5), "no plain [base] form");
        if base >= 8 {
            self.code.push(0x41);
        }
        self.code.extend([0xff, 0x20 | (base & 7)]);
    }

    /// The position the next instruction is assembled at.
    pub(crate) fn position(&self) -> usize {
        self.code.len()
    }

    /// `imul destination, source` (64-bit, low half of the product).
    pub(crate) fn imul(&mut self, destination: Reg, source: Reg) {
        let (reg, rm) = (destination as u8, source as u8);
        self.code.extend([
            0x48 | ((reg >> 3) << 2) | (rm >> 3),
            0x0f,
            0xaf,
            0xc0 | ((reg & 7) << 3) | (rm & 7),
        ]);
    }

    /// The scalar double operation `opcode` (`addsd` 0x58, `mulsd` 0x59,
    /// `subsd` 0x5c, `divsd` 0x5e, `sqrtsd` 0x51 of `source` alone) on `destination` and `source` as `f64` bit patterns,
    /// through `xmm0` and `xmm1`: `movq xmm0, destination; movq xmm1,
    /// source; op xmm0, xmm1; movq destination, xmm0`.
    pub(crate) fn scalar_double(&mut self, opcode: u8, destination: Reg, source: Reg) {
        let (d, s) = (destination as u8, source as u8);
        // movq xmm0, destination / movq xmm1, source
        self.code.extend([0x66, 0x48 | (d >> 3), 0x0f, 0x6e, 0xc0 | (d & 7)]);
        self.code.extend([0x66, 0x48 | (s >> 3), 0x0f, 0x6e, 0xc8 | (s & 7)]);
        // op xmm0, xmm1
        self.code.extend([0xf2, 0x0f, opcode, 0xc1]);
        // movq destination, xmm0
        self.code.extend([0x66, 0x48 | (d >> 3), 0x0f, 0x7e, 0xc0 | (d & 7)]);
    }

    /// `register` as an `i64` converted to `f64` bits, rounded to nearest,
    /// through `xmm0`: `xorps xmm0, xmm0` (which breaks the dependency on
    /// its old value); `cvtsi2sd xmm0, register; movq register, xmm0`.
    pub(crate) fn double_from_integer(&mut self, register: Reg) {
        let r = register as u8;
        self.code.extend([0x0f, 0x57, 0xc0]);
        self.code.extend([0xf2, 0x48 | (r >> 3), 0x0f, 0x2a, 0xc0 | (r & 7)]);
        self.code.extend([0x66, 0x48 | (r >> 3), 0x0f, 0x7e, 0xc0 | (r & 7)]);
    }

    /// `register` as `f64` bits truncated to an `i64` (`1 << 63` if it does
    /// not fit), through `xmm0`: `movq xmm0, register; cvttsd2si register,
    /// xmm0`.
    pub(crate) fn integer_from_double(&mut self, register: Reg) {
        let r = register as u8;
        self.code.extend([0x66, 0x48 | (r >> 3), 0x0f, 0x6e, 0xc0 | (r & 7)]);
        self.code.extend([0xf2, 0x48 | ((r >> 3) << 2), 0x0f, 0x2c, 0xc0 | ((r & 7) << 3)]);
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
    /// `movsxd destination, source32`: the low word of `source`,
    /// sign-extended.
    pub(crate) fn sign_extend32(&mut self, destination: Reg, source: Reg) {
        self.register_form(0x63, destination, source);
    }

    /// `mov destination32, source32`: the low word of `source`,
    /// zero-extended.
    pub(crate) fn zero_extend32(&mut self, destination: Reg, source: Reg) {
        let (reg, rm) = (source as u8, destination as u8);
        let rex = 0x40 | ((reg >> 3) << 2) | (rm >> 3);
        if rex != 0x40 {
            self.code.push(rex);
        }
        self.code.extend([0x89, 0xc0 | ((reg & 7) << 3) | (rm & 7)]);
    }

    /// Shifts `destination` by `cl` (its low 6 bits).
    pub(crate) fn shift_by_cl(&mut self, shift: Shift, destination: Reg) {
        let register = destination as u8;
        self.code.extend([
            0x48 | (register >> 3),
            0xd3,
            0xc0 | ((shift as u8) << 3) | (register & 7),
        ]);
    }

    /// `and destination, immediate` (sign-extended to 64 bits).
    pub(crate) fn and_immediate(&mut self, destination: Reg, immediate: i32) {
        let register = destination as u8;
        self.code.extend([0x48 | (register >> 3), 0x81, 0xe0 | (register & 7)]);
        self.code.extend(immediate.to_le_bytes());
    }

    /// `add destination, immediate` (sign-extended to 64 bits).
    pub(crate) fn add_immediate(&mut self, destination: Reg, immediate: i32) {
        let register = destination as u8;
        self.code.extend([0x48 | (register >> 3), 0x81, 0xc0 | (register & 7)]);
        self.code.extend(immediate.to_le_bytes());
    }

    /// `xor destination, immediate` (sign-extended to 64 bits).
    pub(crate) fn xor_immediate(&mut self, destination: Reg, immediate: i32) {
        let register = destination as u8;
        self.code.extend([0x48 | (register >> 3), 0x81, 0xf0 | (register & 7)]);
        self.code.extend(immediate.to_le_bytes());
    }

    /// `or destination, immediate` (sign-extended to 64 bits).
    pub(crate) fn or_immediate(&mut self, destination: Reg, immediate: i32) {
        let register = destination as u8;
        self.code.extend([0x48 | (register >> 3), 0x81, 0xc8 | (register & 7)]);
        self.code.extend(immediate.to_le_bytes());
    }

    /// `test register, immediate` on the low 32 bits.
    pub(crate) fn test_immediate32(&mut self, register: Reg, immediate: u32) {
        let register = register as u8;
        self.code.extend([0x40 | (register >> 3), 0xf7, 0xc0 | (register & 7)]);
        self.code.extend(immediate.to_le_bytes());
    }

    /// `destination = condition ? 1 : 0` from the flags, through `cl`.
    pub(crate) fn set_if(&mut self, condition: Condition, destination: Reg) {
        // setcc cl
        self.code.extend([0x0f, 0x90 | condition as u8, 0xc1]);
        // movzx destination, cl
        let register = destination as u8;
        self.code.extend([
            0x48 | ((register >> 3) << 2),
            0x0f,
            0xb6,
            0xc0 | ((register & 7) << 3) | 1,
        ]);
    }

    /// Loads `size` bytes at `address` into `destination`, zero- or
    /// sign-extended to 64 bits.
    pub(crate) fn load_indexed(
        &mut self,
        size: Size,
        signed: bool,
        destination: Reg,
        address: Indexed,
    ) {
        let (wide, opcode): (bool, &[u8]) = match (size, signed) {
            (Size::Byte, false) => (true, &[0x0f, 0xb6]),
            (Size::Byte, true) => (true, &[0x0f, 0xbe]),
            (Size::Half, false) => (true, &[0x0f, 0xb7]),
            (Size::Half, true) => (true, &[0x0f, 0xbf]),
            // A 32-bit `mov` clears the upper half.
            (Size::Word, false) => (false, &[0x8b]),
            (Size::Word, true) => (true, &[0x63]),
            (Size::Double, _) => (true, &[0x8b]),
        };
        self.indexed_form(None, wide, false, opcode, destination, address);
    }

    /// Stores the low `size` bytes of `source` at `address`.
    pub(crate) fn store_indexed(&mut self, size: Size, address: Indexed, source: Reg) {
        match size {
            // A REX prefix selects `sil`/`dil` rather than `dh`/`bh`.
            Size::Byte => self.indexed_form(None, false, true, &[0x88], source, address),
            Size::Half => self.indexed_form(Some(0x66), false, false, &[0x89], source, address),
            Size::Word => self.indexed_form(None, false, false, &[0x89], source, address),
            Size::Double => self.indexed_form(None, true, false, &[0x89], source, address),
        }
    }

    /// `movdqu destination, [base + displacement]`.
    pub(crate) fn load_vector(&mut self, destination: Xmm, base: Reg, displacement: i32) {
        self.sse_memory(Some(0xf3), &[0x6f], destination.0, base, displacement);
    }

    /// `movdqu [base + displacement], source`.
    pub(crate) fn store_vector(&mut self, base: Reg, displacement: i32, source: Xmm) {
        self.sse_memory(Some(0xf3), &[0x7f], source.0, base, displacement);
    }

    /// `movdqu destination, [address]`.
    pub(crate) fn load_vector_indexed(&mut self, destination: Xmm, address: Indexed) {
        self.sse_indexed(Some(0xf3), &[0x6f], destination.0, address);
    }

    /// `movdqu [address], source`.
    pub(crate) fn store_vector_indexed(&mut self, address: Indexed, source: Xmm) {
        self.sse_indexed(Some(0xf3), &[0x7f], source.0, address);
    }

    /// `movaps destination, source`.
    pub(crate) fn move_vector(&mut self, destination: Xmm, source: Xmm) {
        self.sse_registers(None, &[0x28], destination.0, source.0);
    }

    /// The packed `operation` on `destination` and `source`.
    pub(crate) fn packed(&mut self, operation: Packed, destination: Xmm, source: Xmm) {
        let (prefix, opcode) = operation.encoding();
        self.sse_registers(prefix, opcode, destination.0, source.0);
    }

    /// Shifts each lane of `register` by `count` (< 32).
    pub(crate) fn lane_shift(&mut self, shift: LaneShift, register: Xmm, count: u8) {
        self.sse_registers(Some(0x66), &[0x72], shift as u8, register.0);
        self.code.push(count);
    }

    /// Shifts each 16-bit integer of `register` by `count` (< 16).
    pub(crate) fn half_shift(&mut self, shift: LaneShift, register: Xmm, count: u8) {
        self.sse_registers(Some(0x66), &[0x71], shift as u8, register.0);
        self.code.push(count);
    }

    /// `pshuflw destination, source, order; pshufhw destination,
    /// destination, order`: 16-bit integer `k` of each half of
    /// `destination` is integer `(order >> 2k) & 3` of that half of
    /// `source`.
    pub(crate) fn shuffle_halves(&mut self, destination: Xmm, source: Xmm, order: u8) {
        self.sse_registers(Some(0xf2), &[0x70], destination.0, source.0);
        self.code.push(order);
        self.sse_registers(Some(0xf3), &[0x70], destination.0, destination.0);
        self.code.push(order);
    }

    /// `pshufd destination, source, order`: lane `k` of `destination` is
    /// lane `(order >> 2k) & 3` of `source`.
    pub(crate) fn shuffle(&mut self, destination: Xmm, source: Xmm, order: u8) {
        self.sse_registers(Some(0x66), &[0x70], destination.0, source.0);
        self.code.push(order);
    }

    /// `blendps destination, source, lanes` (SSE4.1): lane `k` of
    /// `destination` becomes that of `source` where bit `k` is set.
    pub(crate) fn blend(&mut self, destination: Xmm, source: Xmm, lanes: u8) {
        self.sse_registers(Some(0x66), &[0x3a, 0x0c], destination.0, source.0);
        self.code.push(lanes & 0xf);
    }

    /// `movd destination, source32`: lane 0 is the low word of `source`,
    /// the others zero.
    pub(crate) fn vector_from(&mut self, destination: Xmm, source: Reg) {
        self.sse_registers(Some(0x66), &[0x6e], destination.0, source as u8);
    }

    /// `movd destination32, source`: lane 0, zero-extended.
    pub(crate) fn lane_zero(&mut self, destination: Reg, source: Xmm) {
        self.sse_registers(Some(0x66), &[0x7e], source.0, destination as u8);
    }

    /// `movmskps destination, source`: bit `k` is the top bit of lane `k`.
    pub(crate) fn sign_mask(&mut self, destination: Reg, source: Xmm) {
        self.sse_registers(None, &[0x50], destination as u8, source.0);
    }

    /// `pmovmskb destination, source`: bit `k` is the top bit of byte `k`.
    pub(crate) fn byte_mask(&mut self, destination: Reg, source: Xmm) {
        self.sse_registers(Some(0x66), &[0xd7], destination as u8, source.0);
    }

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
    fn indexed_form(
        &mut self,
        prefix: Option<u8>,
        wide: bool,
        force_rex: bool,
        opcode: &[u8],
        reg: Reg,
        address: Indexed,
    ) {
        let (reg, base, index) = (reg as u8, address.base as u8, address.index as u8);
        debug_assert_ne!(index, Reg::Rsp as u8, "rsp cannot be an index");
        let scale = match address.scale {
            1 => 0,
            2 => 1,
            4 => 2,
            8 => 3,
            _ => unreachable!("scales are 1, 2, 4 or 8"),
        };
        self.code.extend(prefix);
        let rex =
            0x40 | (u8::from(wide) << 3) | ((reg >> 3) << 2) | ((index >> 3) << 1) | (base >> 3);
        if rex != 0x40 || (force_rex && (4..8).contains(&reg)) {
            self.code.push(rex);
        }
        self.code.extend(opcode);
        // mod 10 (32-bit displacement), r/m 100 (a SIB byte follows).
        self.code.push(0x84 | ((reg & 7) << 3));
        self.code.push((scale << 6) | ((index & 7) << 3) | (base & 7));
        self.code.extend(address.displacement.to_le_bytes());
    }

    /// `[prefix] [REX] 0f opcode /r` with registers (numbers 0-15, SSE or
    /// general-purpose as the instruction takes them) in `reg` and `r/m`.
    fn sse_registers(&mut self, prefix: Option<u8>, opcode: &[u8], reg: u8, rm: u8) {
        self.code.extend(prefix);
        let rex = 0x40 | ((reg >> 3) << 2) | (rm >> 3);
        if rex != 0x40 {
            self.code.push(rex);
        }
        self.code.push(0x0f);
        self.code.extend(opcode);
        self.code.push(0xc0 | ((reg & 7) << 3) | (rm & 7));
    }

    /// `[prefix] [REX] 0f opcode /r` with `[base + disp32]` as `r/m`.
    fn sse_memory(
        &mut self,
        prefix: Option<u8>,
        opcode: &[u8],
        reg: u8,
        base: Reg,
        displacement: i32,
    ) {
        let base = base as u8;
        self.code.extend(prefix);
        let rex = 0x40 | ((reg >> 3) << 2) | (base >> 3);
        if rex != 0x40 {
            self.code.push(rex);
        }
        self.code.push(0x0f);
        self.code.extend(opcode);
        self.code.push(0x80 | ((reg & 7) << 3) | (base & 7));
        // RSP and R12 as a base are spelled with a SIB byte.
        if base & 7 == 4 {
            self.code.push(0x24);
        }
        self.code.extend(displacement.to_le_bytes());
    }

    /// `[prefix] [REX] 0f opcode /r` with an indexed memory operand.
    fn sse_indexed(&mut self, prefix: Option<u8>, opcode: &[u8], reg: u8, address: Indexed) {
        let mut full = vec![0x0f];
        full.extend(opcode);
        // `indexed_form` takes the register as a `Reg`; SSE registers share
        // the numbering.
        let reg = GPR[usize::from(reg & 15)];
        self.indexed_form(prefix, false, false, &full, reg, address);
    }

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
    fn extensions_compares_and_indexed_accesses() {
        let memory = Indexed { base: Reg::Rsi, index: Reg::Rcx, scale: 1, displacement: 0 };
        let slots = Indexed { base: Reg::Rdi, index: Reg::Rcx, scale: 8, displacement: 0x10 };
        // movsxd rax, edx / movsxd r9, r10d
        assert_eq!(assemble(|a| a.sign_extend32(Reg::Rax, Reg::Rdx)), [0x48, 0x63, 0xc2]);
        assert_eq!(assemble(|a| a.sign_extend32(Reg::R9, Reg::R10)), [0x4d, 0x63, 0xca]);
        // mov eax, eax / mov r8d, r8d
        assert_eq!(assemble(|a| a.zero_extend32(Reg::Rax, Reg::Rax)), [0x89, 0xc0]);
        assert_eq!(assemble(|a| a.zero_extend32(Reg::R8, Reg::R8)), [0x45, 0x89, 0xc0]);
        // shl rdx, cl / sar r11, cl
        assert_eq!(assemble(|a| a.shift_by_cl(Shift::Left, Reg::Rdx)), [0x48, 0xd3, 0xe2]);
        assert_eq!(
            assemble(|a| a.shift_by_cl(Shift::RightArithmetic, Reg::R11)),
            [0x49, 0xd3, 0xfb]
        );
        // and rcx, 0x7f
        assert_eq!(
            assemble(|a| a.add_immediate(Reg::R12, -2)),
            [0x49, 0x81, 0xc4, 0xfe, 0xff, 0xff, 0xff]
        );
        assert_eq!(
            assemble(|a| a.xor_immediate(Reg::Rdx, 7)),
            [0x48, 0x81, 0xf2, 0x07, 0x00, 0x00, 0x00]
        );
        assert_eq!(
            assemble(|a| a.or_immediate(Reg::R9, 7)),
            [0x49, 0x81, 0xc9, 0x07, 0x00, 0x00, 0x00]
        );
        assert_eq!(
            assemble(|a| a.test_immediate32(Reg::R8, 3)),
            [0x41, 0xf7, 0xc0, 0x03, 0x00, 0x00, 0x00]
        );
        assert_eq!(
            assemble(|a| a.and_immediate(Reg::Rcx, 0x7f)),
            [0x48, 0x81, 0xe1, 0x7f, 0, 0, 0]
        );
        // setl cl; movzx r8, cl
        assert_eq!(
            assemble(|a| a.set_if(Condition::Less, Reg::R8)),
            [0x0f, 0x9c, 0xc1, 0x4c, 0x0f, 0xb6, 0xc1]
        );
        // movsx rax, byte [rsi + rcx + 0]
        assert_eq!(
            assemble(|a| a.load_indexed(Size::Byte, true, Reg::Rax, memory)),
            [0x48, 0x0f, 0xbe, 0x84, 0x0e, 0, 0, 0, 0]
        );
        // mov r10d, [rsi + rcx + 0]
        assert_eq!(
            assemble(|a| a.load_indexed(Size::Word, false, Reg::R10, memory)),
            [0x44, 0x8b, 0x94, 0x0e, 0, 0, 0, 0]
        );
        // mov rdx, [rdi + rcx * 8 + 0x10]
        assert_eq!(
            assemble(|a| a.load_indexed(Size::Double, false, Reg::Rdx, slots)),
            [0x48, 0x8b, 0x94, 0xcf, 0x10, 0, 0, 0]
        );
        // mov [rsi + rcx + 0], dl / mov [rsi + rcx + 0], r9w
        assert_eq!(
            assemble(|a| a.store_indexed(Size::Byte, memory, Reg::Rdx)),
            [0x88, 0x94, 0x0e, 0, 0, 0, 0]
        );
        assert_eq!(
            assemble(|a| a.store_indexed(Size::Half, memory, Reg::R9)),
            [0x66, 0x44, 0x89, 0x8c, 0x0e, 0, 0, 0, 0]
        );
    }

    #[test]
    fn vector_encodings() {
        let (x2, x3, x9, x10, x11, x12) = (Xmm(2), Xmm(3), Xmm(9), Xmm(10), Xmm(11), Xmm(12));
        // movdqu xmm2, [rdi + 0x10] / movdqu [rdi + 8], xmm10
        assert_eq!(
            assemble(|a| a.load_vector(x2, Reg::Rdi, 0x10)),
            [0xf3, 0x0f, 0x6f, 0x97, 0x10, 0, 0, 0]
        );
        assert_eq!(
            assemble(|a| a.store_vector(Reg::Rdi, 8, x10)),
            [0xf3, 0x44, 0x0f, 0x7f, 0x97, 8, 0, 0, 0]
        );
        // movdqu xmm3, [rsi + rcx + 0] / movdqu [rbx + rcx + 0], xmm9
        let memory = Indexed { base: Reg::Rsi, index: Reg::Rcx, scale: 1, displacement: 0 };
        assert_eq!(
            assemble(|a| a.load_vector_indexed(x3, memory)),
            [0xf3, 0x0f, 0x6f, 0x9c, 0x0e, 0, 0, 0, 0]
        );
        let second = Indexed { base: Reg::Rbx, ..memory };
        assert_eq!(
            assemble(|a| a.store_vector_indexed(second, x9)),
            [0xf3, 0x44, 0x0f, 0x7f, 0x8c, 0x0b, 0, 0, 0, 0]
        );
        // movaps xmm9, xmm2 / addps xmm2, xmm3 / pand xmm9, xmm2
        assert_eq!(assemble(|a| a.move_vector(x9, x2)), [0x44, 0x0f, 0x28, 0xca]);
        assert_eq!(assemble(|a| a.packed(Packed::FloatAdd, x2, x3)), [0x0f, 0x58, 0xd3]);
        assert_eq!(assemble(|a| a.packed(Packed::And, x9, x2)), [0x66, 0x44, 0x0f, 0xdb, 0xca]);
        // cvttps2dq xmm2, xmm11 / pcmpgtd xmm12, xmm10
        assert_eq!(
            assemble(|a| a.packed(Packed::FloatToInt, x2, x11)),
            [0xf3, 0x41, 0x0f, 0x5b, 0xd3]
        );
        assert_eq!(
            assemble(|a| a.packed(Packed::Greater, x12, x10)),
            [0x66, 0x45, 0x0f, 0x66, 0xe2]
        );
        // psrad xmm3, 31 / pslld xmm10, 1
        assert_eq!(
            assemble(|a| a.lane_shift(LaneShift::RightArithmetic, x3, 31)),
            [0x66, 0x0f, 0x72, 0xe3, 31]
        );
        assert_eq!(
            assemble(|a| a.lane_shift(LaneShift::Left, x10, 1)),
            [0x66, 0x41, 0x0f, 0x72, 0xf2, 1]
        );
        // pshufd xmm2, xmm11, 0x1b / blendps xmm2, xmm3, 5
        assert_eq!(assemble(|a| a.shuffle(x2, x11, 0x1b)), [0x66, 0x41, 0x0f, 0x70, 0xd3, 0x1b]);
        assert_eq!(assemble(|a| a.blend(x2, x3, 5)), [0x66, 0x0f, 0x3a, 0x0c, 0xd3, 5]);
        // movd xmm2, r8d / movd eax, xmm0 / movmskps r9d, xmm12
        assert_eq!(assemble(|a| a.vector_from(x2, Reg::R8)), [0x66, 0x41, 0x0f, 0x6e, 0xd0]);
        assert_eq!(assemble(|a| a.lane_zero(Reg::Rax, Xmm(0))), [0x66, 0x0f, 0x7e, 0xc0]);
        assert_eq!(assemble(|a| a.sign_mask(Reg::R9, x12)), [0x45, 0x0f, 0x50, 0xcc]);
        // pmovmskb r9d, xmm12 / packssdw, packsswb and pshufb xmm2, xmm3
        assert_eq!(assemble(|a| a.byte_mask(Reg::R9, x12)), [0x66, 0x45, 0x0f, 0xd7, 0xcc]);
        assert_eq!(assemble(|a| a.packed(Packed::PackWords, x2, x3)), [0x66, 0x0f, 0x6b, 0xd3]);
        assert_eq!(assemble(|a| a.packed(Packed::PackBytes, x2, x3)), [0x66, 0x0f, 0x63, 0xd3]);
        assert_eq!(
            assemble(|a| a.packed(Packed::ShuffleBytes, x2, x3)),
            [0x66, 0x0f, 0x38, 0x00, 0xd3]
        );
    }

    #[test]
    fn integer_vector_and_conversion_encodings() {
        let (x2, x3, x11) = (Xmm(2), Xmm(3), Xmm(11));
        // paddw xmm2, xmm3 / punpckhqdq xmm11, xmm2 / psraw xmm11, 3
        assert_eq!(assemble(|a| a.packed(Packed::AddHalves, x2, x3)), [0x66, 0x0f, 0xfd, 0xd3]);
        assert_eq!(
            assemble(|a| a.packed(Packed::InterleaveHighDoubles, x11, x2)),
            [0x66, 0x44, 0x0f, 0x6d, 0xda]
        );
        assert_eq!(
            assemble(|a| a.half_shift(LaneShift::RightArithmetic, x11, 3)),
            [0x66, 0x41, 0x0f, 0x71, 0xe3, 3]
        );
        // pshuflw xmm2, xmm3, 0x1b; pshufhw xmm2, xmm2, 0x1b
        assert_eq!(
            assemble(|a| a.shuffle_halves(x2, x3, 0x1b)),
            [0xf2, 0x0f, 0x70, 0xd3, 0x1b, 0xf3, 0x0f, 0x70, 0xd2, 0x1b]
        );
        // xorps xmm0, xmm0; cvtsi2sd xmm0, r9; movq r9, xmm0
        assert_eq!(
            assemble(|a| a.double_from_integer(Reg::R9)),
            [0x0f, 0x57, 0xc0, 0xf2, 0x49, 0x0f, 0x2a, 0xc1, 0x66, 0x49, 0x0f, 0x7e, 0xc1]
        );
        // movq xmm0, r9; cvttsd2si r9, xmm0
        assert_eq!(
            assemble(|a| a.integer_from_double(Reg::R9)),
            [0x66, 0x49, 0x0f, 0x6e, 0xc1, 0xf2, 0x4c, 0x0f, 0x2c, 0xc8]
        );
    }

    #[test]
    fn indirect_jumps_and_long_immediates() {
        assert_eq!(
            assemble(|a| a.mov_immediate64(Reg::Rcx, 1)),
            [0x48, 0xb9, 1, 0, 0, 0, 0, 0, 0, 0]
        );
        assert_eq!(
            assemble(|a| a.mov_immediate64(Reg::R10, 1 << 40)),
            [0x49, 0xba, 0, 0, 0, 0, 0, 1, 0, 0]
        );
        assert_eq!(assemble(|a| a.jump_through(Reg::Rcx)), [0xff, 0x21]);
        assert_eq!(assemble(|a| a.imul(Reg::Rax, Reg::Rdx)), [0x48, 0x0f, 0xaf, 0xc2]);
        assert_eq!(assemble(|a| a.imul(Reg::R9, Reg::R11)), [0x4d, 0x0f, 0xaf, 0xcb]);
        // movq xmm0, rax; movq xmm1, rdx; addsd xmm0, xmm1; movq rax, xmm0
        assert_eq!(
            assemble(|a| a.scalar_double(0x58, Reg::Rax, Reg::Rdx)),
            [
                0x66, 0x48, 0x0f, 0x6e, 0xc0, 0x66, 0x48, 0x0f, 0x6e, 0xca, 0xf2, 0x0f, 0x58, 0xc1,
                0x66, 0x48, 0x0f, 0x7e, 0xc0
            ]
        );
        // movq xmm0, r9; movq xmm1, r11; mulsd xmm0, xmm1; movq r9, xmm0
        assert_eq!(
            assemble(|a| a.scalar_double(0x59, Reg::R9, Reg::R11)),
            [
                0x66, 0x49, 0x0f, 0x6e, 0xc1, 0x66, 0x49, 0x0f, 0x6e, 0xcb, 0xf2, 0x0f, 0x59, 0xc1,
                0x66, 0x49, 0x0f, 0x7e, 0xc1
            ]
        );
        assert_eq!(assemble(|a| a.jump_through(Reg::R11)), [0x41, 0xff, 0x23]);
        let mut assembler = Assembler::default();
        assembler.ret();
        assert_eq!(assembler.position(), 1);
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
