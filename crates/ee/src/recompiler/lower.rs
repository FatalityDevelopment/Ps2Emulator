//! Lowering EE instructions to `ps2_jit` operations.
//!
//! Each instruction is lowered on its own: operands are loaded from their
//! GPR slots and results stored back. A GPR slot holds the low doubleword,
//! which is all non-MMI instructions read or write, so the upper halves
//! are preserved for free. A last pass ([`cache_registers`]) then keeps
//! recently used slots in host registers.

use std::collections::{HashMap, HashSet};

use ps2_jit::{Label, LaneShiftKind, Lanes, Op, Region, Temp, Vector, Width};

use super::{
    BRANCH_TARGET, BUDGET, CODE_LINE_SIZE, CODE_LINE_SLOTS, CODE_LINES, COP1_USABLE, DELAY_SLOT,
};
use crate::{
    Instruction,
    cpu::{ARCH_SLOTS, FPU_SLOT, HI_SLOT, LO_SLOT, sign_extend32},
    fpu::{self, FCR0_REVISION, FCR31_WRITABLE, SIGN, flag},
    memory::SCRATCHPAD_BASE,
};

const A: Temp = Temp(0);
const B: Temp = Temp(1);
const C: Temp = Temp(2);
const D: Temp = Temp(3);
const E: Temp = Temp(4);
/// Whether the block's branch is taken ([`Taken`]), kept across its delay
/// slot.
const TAKEN: Temp = Temp(5);
/// The vectors packed (MMI) instructions work in: `rs`, `rt` and scratch.
const S: Vector = Vector(0);
const T: Vector = Vector(1);
const X: Vector = Vector(2);
/// The temporaries [`cache_registers`] uses.
const CACHING: [Temp; 5] = [Temp(6), Temp(7), Temp(8), Temp(9), Temp(10)];

/// Slot of FPR `n`.
const fn fpr(n: usize) -> usize {
    FPU_SLOT + n
}
/// Slot of FCR31.
const FCR31: usize = FPU_SLOT + fpu::FCR31;
/// Slot of the FPU accumulator.
const FPU_ACC: usize = FPU_SLOT + fpu::ACC;
/// The `f64` exponent bias minus the `f32` one.
const REBIAS: u64 = 1023 - 127;
/// The `f64` exponents of `f32::MIN_POSITIVE` (2^-126) and of the first
/// magnitude that overflows the PS2 range (2^128).
const SMALLEST_EXPONENT: u64 = 1023 - 126;
const OVERFLOW_EXPONENT: u64 = 1023 + 128;

/// Return address register of `JAL` and the linking branches.
const RA: usize = 31;
/// Physical addresses are the low 29 bits of KSEG0/KSEG1 and the fixed
/// KUSEG mappings (see `Ee::translate`).
const PHYSICAL_MASK: u32 = 0x1fff_ffff;

/// A lowered block.
pub(super) struct Lowered {
    pub(super) ops: Vec<Op>,
    /// Most instructions the block executes.
    pub(super) len: u32,
}

/// Lowers the block starting at virtual address `start`, whose
/// instructions are `words` (up to the end of its page), for main RAM of
/// `ram` bytes. `None` if not even the first instruction compiles.
///
/// The block first takes its length from the cycle budget, returning
/// `start` at once if the budget is shorter; exits after fewer
/// instructions give the difference back.
pub(super) fn block(words: &[u32], start: u32, ram: usize) -> Option<Lowered> {
    let mut builder = Builder {
        ops: Vec::new(),
        stubs: Vec::new(),
        labels: 0,
        ram,
        start,
        length_at: 0,
        cold: Vec::new(),
    };
    builder.take_budget();
    for (k, &word) in words.iter().enumerate() {
        let pc = start.wrapping_add(4 * k as u32);
        let i = Instruction(word);
        let mark = builder.mark();
        if let Some(branch) = Branch::decode(i) {
            let delay = words.get(k + 1).map(|&word| Instruction(word));
            if let Some(delay) = delay.filter(|&delay| Branch::decode(delay).is_none())
                && builder.branch(branch, i, pc, k, delay)
            {
                return Some(builder.finish(k + 2));
            }
            builder.reset(mark);
            return builder.end(k, pc);
        }
        let exit = builder.stub(Stub::Return { count: k, pc });
        if !builder.plain(i, exit) {
            builder.reset(mark);
            return builder.end(k, pc);
        }
    }
    builder.end(words.len(), start.wrapping_add(4 * words.len() as u32))
}

/// How a block leaves other than at its end.
#[derive(Debug, Clone, Copy)]
enum Stub {
    /// After `count` instructions, returns to continue at `pc`.
    Return { count: usize, pc: u32 },
    /// After `count` instructions, continues at `pc` through a link.
    Link { count: usize, pc: u32 },
    /// Leaves before the delay slot (instruction `count`, at `slot`): its
    /// branch has been executed and decided. A register target (`None`) is
    /// in [`BRANCH_TARGET`] already.
    DelaySlot { count: usize, slot: u32, taken: Taken, target: Option<u32> },
    /// The block does not fit the budget: returns before running.
    NoRoom,
}

/// What [`TAKEN`] says about a branch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Taken {
    /// Nothing: it is always taken.
    Always,
    IfZero,
    IfNotZero,
}

/// When a branch is taken.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Condition {
    Always,
    Equal,
    NotEqual,
    LessOrEqualZero,
    GreaterThanZero,
    LessThanZero,
    GreaterOrEqualZero,
    /// The FPU condition flag is clear (`BC1F`).
    FpuFalse,
    /// The FPU condition flag is set (`BC1T`).
    FpuTrue,
}

/// Where a branch goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Destination {
    /// Relative to the delay slot.
    Relative,
    /// In the 256 MiB region of the delay slot (`J`, `JAL`).
    Region,
    /// The low word of a GPR (`JR`, `JALR`).
    Register,
}

/// A decoded branch or jump.
#[derive(Debug, Clone, Copy)]
struct Branch {
    condition: Condition,
    destination: Destination,
    /// Skips the delay slot when not taken.
    likely: bool,
    /// Register receiving the return address.
    link: Option<usize>,
}

impl Branch {
    fn decode(i: Instruction) -> Option<Self> {
        use Condition::*;
        let branch = |condition, likely, link| Branch {
            condition,
            destination: Destination::Relative,
            likely,
            link,
        };
        let jump =
            |destination, link| Branch { condition: Always, destination, likely: false, link };
        Some(match i.opcode() {
            0x00 => match i.funct() {
                0x08 => jump(Destination::Register, None),
                0x09 => jump(Destination::Register, Some(i.rd())),
                _ => return None,
            },
            0x01 => match i.rt() {
                0x00 => branch(LessThanZero, false, None),
                0x01 => branch(GreaterOrEqualZero, false, None),
                0x02 => branch(LessThanZero, true, None),
                0x03 => branch(GreaterOrEqualZero, true, None),
                0x10 => branch(LessThanZero, false, Some(RA)),
                0x11 => branch(GreaterOrEqualZero, false, Some(RA)),
                0x12 => branch(LessThanZero, true, Some(RA)),
                0x13 => branch(GreaterOrEqualZero, true, Some(RA)),
                _ => return None,
            },
            0x02 => jump(Destination::Region, None),
            0x03 => jump(Destination::Region, Some(RA)),
            0x11 if i.rs() == 0x08 => match i.rt() {
                0x00 => branch(FpuFalse, false, None),
                0x01 => branch(FpuTrue, false, None),
                0x02 => branch(FpuFalse, true, None),
                0x03 => branch(FpuTrue, true, None),
                _ => return None,
            },
            0x04 => branch(Equal, false, None),
            0x05 => branch(NotEqual, false, None),
            0x06 => branch(LessOrEqualZero, false, None),
            0x07 => branch(GreaterThanZero, false, None),
            0x14 => branch(Equal, true, None),
            0x15 => branch(NotEqual, true, None),
            0x16 => branch(LessOrEqualZero, true, None),
            0x17 => branch(GreaterThanZero, true, None),
            _ => return None,
        })
    }
}

struct Builder {
    ops: Vec<Op>,
    /// Rarely run code, placed after the block's.
    cold: Vec<Op>,
    /// Side exits, emitted after the block's code.
    stubs: Vec<(Label, Stub)>,
    labels: u16,
    /// Main RAM size in bytes.
    ram: usize,
    /// Address of the first instruction.
    start: u32,
    /// Index of the operation loading the block's length.
    length_at: usize,
}

impl Builder {
    fn mark(&self) -> (usize, usize, usize) {
        (self.ops.len(), self.cold.len(), self.stubs.len())
    }

    /// Drops what was lowered since `mark`.
    fn reset(&mut self, (ops, cold, stubs): (usize, usize, usize)) {
        self.ops.truncate(ops);
        self.cold.truncate(cold);
        self.stubs.truncate(stubs);
    }

    fn label(&mut self) -> Label {
        self.labels += 1;
        Label(self.labels)
    }

    fn stub(&mut self, stub: Stub) -> Label {
        let label = self.label();
        self.stubs.push((label, stub));
        label
    }

    fn op(&mut self, op: Op) {
        self.ops.push(op);
    }

    /// `budget -= length`, leaving through [`Stub::NoRoom`] if the budget
    /// is shorter (the length is filled in by [`Builder::finish`]).
    fn take_budget(&mut self) {
        let no_room = self.stub(Stub::NoRoom);
        self.op(Op::Load(A, BUDGET));
        self.length_at = self.ops.len();
        self.op(Op::AddImmediate(A, 0));
        self.op(Op::JumpIfNegative(A, no_room));
        self.op(Op::Store(BUDGET, A));
    }

    /// `budget += cycles`.
    fn give_back(&mut self, cycles: usize) {
        if cycles != 0 {
            self.op(Op::Load(A, BUDGET));
            self.op(Op::AddImmediate(A, cycles as i32));
            self.op(Op::Store(BUDGET, A));
        }
    }

    /// `return pc` (zero-extended: no link, no delay slot).
    fn return_to(&mut self, pc: u32) {
        self.op(Op::Const(A, u64::from(pc)));
        self.op(Op::Return(A));
    }

    /// Ends the block before instruction `count` (at `pc`), where the
    /// next block, if any, follows on.
    fn end(mut self, count: usize, pc: u32) -> Option<Lowered> {
        if count == 0 {
            return None;
        }
        self.op(Op::Link(pc));
        Some(self.finish(count))
    }

    /// Sets the block's length to `len` and appends the side exits.
    fn finish(mut self, len: usize) -> Lowered {
        self.ops[self.length_at] = Op::AddImmediate(A, -(len as i32));
        let cold = std::mem::take(&mut self.cold);
        self.ops.extend(cold);
        // Most instructions cannot leave: their exits are left out.
        let used = jump_targets(&self.ops);
        for (label, stub) in std::mem::take(&mut self.stubs) {
            if !used.contains(&label) {
                continue;
            }
            self.op(Op::Label(label));
            match stub {
                Stub::Return { count, pc } => {
                    self.give_back(len - count);
                    self.return_to(pc);
                }
                Stub::Link { count, pc } => {
                    self.give_back(len - count);
                    self.op(Op::Link(pc));
                }
                Stub::DelaySlot { count, slot, taken, target } => {
                    self.give_back(len - count);
                    // Taken: the slot runs next, then the target.
                    let not_taken = self.label();
                    self.jump_unless(taken, not_taken);
                    if let Some(target) = target {
                        self.op(Op::Const(A, u64::from(target)));
                        self.op(Op::Store(BRANCH_TARGET, A));
                    }
                    self.op(Op::Const(A, DELAY_SLOT | u64::from(slot)));
                    self.op(Op::Return(A));
                    // Not taken: the slot is an ordinary instruction.
                    self.op(Op::Label(not_taken));
                    self.return_to(slot);
                }
                Stub::NoRoom => {
                    let start = self.start;
                    self.return_to(start);
                }
            }
        }
        Lowered { ops: cache_registers(self.ops), len: len as u32 }
    }

    /// `temp = GPR[r]` (low doubleword).
    fn get(&mut self, temp: Temp, r: usize) {
        self.op(if r == 0 { Op::Const(temp, 0) } else { Op::Load(temp, 2 * r) });
    }

    /// `GPR[r] = temp` (low doubleword).
    fn set(&mut self, r: usize, temp: Temp) {
        if r != 0 {
            self.op(Op::Store(2 * r, temp));
        }
    }

    /// `GPR[r] = temp as i32 as u64`.
    fn set32(&mut self, r: usize, temp: Temp) {
        self.op(Op::SignExtend32(temp));
        self.set(r, temp);
    }

    /// `A = GPR[rs] op GPR[rt]`.
    fn binary(&mut self, i: Instruction, op: fn(Temp, Temp) -> Op) {
        self.get(A, i.rs());
        self.get(B, i.rt());
        self.op(op(A, B));
    }

    /// `A = GPR[rs] op immediate`.
    fn immediate(&mut self, i: Instruction, value: u64, op: fn(Temp, Temp) -> Op) {
        self.get(A, i.rs());
        let short = i32::try_from(value as i64).ok();
        let op = match (op(A, B), short) {
            (Op::Add(..), Some(value)) => Op::AddImmediate(A, value),
            (Op::And(..), Some(value)) => Op::AndImmediate(A, value),
            (Op::Or(..), Some(value)) => Op::OrImmediate(A, value),
            (Op::Xor(..), Some(value)) => Op::XorImmediate(A, value),
            (op, _) => {
                self.op(Op::Const(B, value));
                op
            }
        };
        self.op(op);
    }

    /// `A = GPR[rt]` prepared by `extend`, shifted by `GPR[rs] & mask`.
    fn shift_by(
        &mut self,
        i: Instruction,
        extend: Option<fn(Temp) -> Op>,
        mask: u64,
        op: fn(Temp, Temp) -> Op,
    ) {
        self.get(A, i.rt());
        if let Some(extend) = extend {
            self.op(extend(A));
        }
        self.get(B, i.rs());
        self.op(Op::Const(C, mask));
        self.op(Op::And(B, C));
        self.op(op(A, B));
    }

    /// Lowers an instruction that is not a branch. Returns `false` (having
    /// emitted garbage the caller drops) if it does not compile. Side
    /// exits jump to `exit`.
    fn plain(&mut self, i: Instruction, exit: Label) -> bool {
        let (rt, rd, sa) = (i.rt(), i.rd(), i.sa() as u8);
        match i.opcode() {
            0x00 => match i.funct() {
                // SLL, SRL, SRA
                0x00 => {
                    self.get(A, rt);
                    self.op(Op::ShiftLeft(A, sa));
                    self.set32(rd, A);
                }
                0x02 => {
                    self.get(A, rt);
                    self.op(Op::ZeroExtend32(A));
                    self.op(Op::ShiftRight(A, sa));
                    self.set32(rd, A);
                }
                0x03 => {
                    self.get(A, rt);
                    self.op(Op::SignExtend32(A));
                    self.op(Op::ShiftRightArithmetic(A, sa));
                    self.set32(rd, A);
                }
                // SLLV, SRLV, SRAV
                0x04 => {
                    self.shift_by(i, None, 0x1f, Op::ShiftLeftBy);
                    self.set32(rd, A);
                }
                0x06 => {
                    self.shift_by(i, Some(Op::ZeroExtend32), 0x1f, Op::ShiftRightBy);
                    self.set32(rd, A);
                }
                0x07 => {
                    self.shift_by(i, Some(Op::SignExtend32), 0x1f, Op::ShiftRightArithmeticBy);
                    self.set32(rd, A);
                }
                // MOVZ, MOVN
                0x0a | 0x0b => {
                    let skip = self.label();
                    self.get(A, rt);
                    self.op(if i.funct() == 0x0a {
                        Op::JumpIfNotZero(A, skip)
                    } else {
                        Op::JumpIfZero(A, skip)
                    });
                    self.get(B, i.rs());
                    self.set(rd, B);
                    self.op(Op::Label(skip));
                }
                // SYNC: memory ordering is always strict.
                0x0f => {}
                // MFHI, MTHI, MFLO, MTLO
                0x10 => self.move_from(rd, HI_SLOT),
                0x11 => self.move_to(HI_SLOT, i.rs()),
                0x12 => self.move_from(rd, LO_SLOT),
                0x13 => self.move_to(LO_SLOT, i.rs()),
                // MULT, MULTU
                0x18 => self.multiply(i, 0, true, false),
                0x19 => self.multiply(i, 0, false, false),
                // DIV, DIVU
                0x1a => self.divide(i, 0, true),
                0x1b => self.divide(i, 0, false),
                // DSLLV, DSRLV, DSRAV
                0x14 => {
                    self.shift_by(i, None, 0x3f, Op::ShiftLeftBy);
                    self.set(rd, A);
                }
                0x16 => {
                    self.shift_by(i, None, 0x3f, Op::ShiftRightBy);
                    self.set(rd, A);
                }
                0x17 => {
                    self.shift_by(i, None, 0x3f, Op::ShiftRightArithmeticBy);
                    self.set(rd, A);
                }
                // ADDU, SUBU
                0x21 => {
                    self.binary(i, Op::Add);
                    self.set32(rd, A);
                }
                0x23 => {
                    self.binary(i, Op::Sub);
                    self.set32(rd, A);
                }
                // AND, OR, XOR, NOR
                0x24 => {
                    self.binary(i, Op::And);
                    self.set(rd, A);
                }
                0x25 => {
                    self.binary(i, Op::Or);
                    self.set(rd, A);
                }
                0x26 => {
                    self.binary(i, Op::Xor);
                    self.set(rd, A);
                }
                0x27 => {
                    self.binary(i, Op::Or);
                    self.op(Op::Const(B, u64::MAX));
                    self.op(Op::Xor(A, B));
                    self.set(rd, A);
                }
                // SLT, SLTU
                0x2a => {
                    self.binary(i, Op::SetLess);
                    self.set(rd, A);
                }
                0x2b => {
                    self.binary(i, Op::SetLessUnsigned);
                    self.set(rd, A);
                }
                // ADD, SUB: an overflow leaves for the interpreter to raise.
                0x20 | 0x22 => {
                    self.get(B, rt);
                    self.op(Op::SignExtend32(B));
                    let op = if i.funct() == 0x20 { Op::Add } else { Op::Sub };
                    self.checked32(i.rs(), op, rd, exit);
                }
                // DADDU, DSUBU
                0x2d => {
                    self.binary(i, Op::Add);
                    self.set(rd, A);
                }
                0x2f => {
                    self.binary(i, Op::Sub);
                    self.set(rd, A);
                }
                // DSLL, DSRL, DSRA and their +32 forms
                0x38 | 0x3a | 0x3b | 0x3c | 0x3e | 0x3f => {
                    let bits = if i.funct() >= 0x3c { sa + 32 } else { sa };
                    self.get(A, rt);
                    self.op(match i.funct() & 3 {
                        0 => Op::ShiftLeft(A, bits),
                        2 => Op::ShiftRight(A, bits),
                        _ => Op::ShiftRightArithmetic(A, bits),
                    });
                    self.set(rd, A);
                }
                _ => return false,
            },
            // ADDI: an overflow leaves for the interpreter to raise.
            0x08 => {
                self.op(Op::Const(B, i.simm64()));
                self.checked32(i.rs(), Op::Add, rt, exit);
            }
            // ADDIU, SLTI, SLTIU, ANDI, ORI, XORI, LUI, DADDIU
            0x09 => {
                self.immediate(i, i.simm64(), Op::Add);
                self.set32(rt, A);
            }
            0x0a => {
                self.immediate(i, i.simm64(), Op::SetLess);
                self.set(rt, A);
            }
            0x0b => {
                self.immediate(i, i.simm64(), Op::SetLessUnsigned);
                self.set(rt, A);
            }
            0x0c => {
                self.immediate(i, u64::from(i.imm()), Op::And);
                self.set(rt, A);
            }
            0x0d => {
                self.immediate(i, u64::from(i.imm()), Op::Or);
                self.set(rt, A);
            }
            0x0e => {
                self.immediate(i, u64::from(i.imm()), Op::Xor);
                self.set(rt, A);
            }
            0x0f => {
                self.op(Op::Const(A, sign_extend32(i.imm() << 16)));
                self.set(rt, A);
            }
            0x19 => {
                self.immediate(i, i.simm64(), Op::Add);
                self.set(rt, A);
            }
            0x11 => return self.cop1(i, exit),
            0x1c => match i.funct() {
                // MADD, MADDU
                0x00 => self.multiply(i, 0, true, true),
                0x01 => self.multiply(i, 0, false, true),
                // MFHI1, MTHI1, MFLO1, MTLO1
                0x10 => self.move_from(rd, HI_SLOT + 1),
                0x11 => self.move_to(HI_SLOT + 1, i.rs()),
                0x12 => self.move_from(rd, LO_SLOT + 1),
                0x13 => self.move_to(LO_SLOT + 1, i.rs()),
                // MULT1, MULTU1, MADD1, MADDU1
                0x18 => self.multiply(i, 1, true, false),
                0x19 => self.multiply(i, 1, false, false),
                0x20 => self.multiply(i, 1, true, true),
                0x21 => self.multiply(i, 1, false, true),
                // DIV1, DIVU1
                0x1a => self.divide(i, 1, true),
                0x1b => self.divide(i, 1, false),
                _ => return self.packed(i),
            },
            0x1e => self.load_quad(i, exit),
            0x1f => self.store_quad(i, exit),
            0x20 => self.load(i, Width::Byte, true, exit),
            0x21 => self.load(i, Width::Half, true, exit),
            0x23 => self.load(i, Width::Word, true, exit),
            0x24 => self.load(i, Width::Byte, false, exit),
            0x25 => self.load(i, Width::Half, false, exit),
            0x27 => self.load(i, Width::Word, false, exit),
            0x28 => self.store(i, Width::Byte, exit),
            0x29 => self.store(i, Width::Half, exit),
            0x2b => self.store(i, Width::Word, exit),
            // CACHE and PREF: caches are not modelled.
            0x2f | 0x33 => {}
            0x31 => {
                // LWC1
                self.require_cop1(exit);
                self.address(i);
                self.memory_access(4, false, exit, |l, region| {
                    let width = Width::Word;
                    l.op(Op::LoadMemory { temp: B, address: A, width, signed: false, region });
                });
                self.op(Op::Store(fpr(rt), B));
            }
            0x37 => self.load(i, Width::Double, false, exit),
            0x39 => {
                // SWC1
                self.require_cop1(exit);
                self.address(i);
                self.op(Op::Load(E, fpr(rt)));
                self.memory_access(4, true, exit, |l, region| {
                    l.op(Op::StoreMemory { address: A, value: E, width: Width::Word, region });
                });
            }
            0x3f => self.store(i, Width::Double, exit),
            _ => return false,
        }
        true
    }

    /// `GPR[rd] = state[slot]` (`MFHI` and the like).
    /// `GPR[rd] = GPR[rs] op B` in 32 bits (`B` sign-extended), leaving
    /// through `exit` before writing anything if the result overflows.
    fn checked32(&mut self, rs: usize, op: fn(Temp, Temp) -> Op, rd: usize, exit: Label) {
        self.get(A, rs);
        self.op(Op::SignExtend32(A));
        self.op(op(A, B));
        // Exact in 64 bits: it overflowed if it is no 32-bit value.
        self.op(Op::Move(C, A));
        self.op(Op::SignExtend32(C));
        self.op(Op::Xor(C, A));
        self.op(Op::JumpIfNotZero(C, exit));
        self.set(rd, A);
    }

    fn move_from(&mut self, rd: usize, slot: usize) {
        self.op(Op::Load(A, slot));
        self.set(rd, A);
    }

    /// `state[slot] = GPR[rs]` (`MTHI` and the like).
    fn move_to(&mut self, slot: usize, rs: usize) {
        self.get(A, rs);
        self.op(Op::Store(slot, A));
    }

    /// `MULT`/`MULTU` (and `MADD`/`MADDU` with `accumulate`) on pipeline
    /// `pipe`: the 64-bit result splits into sign-extended words in the
    /// pipeline's halves of LO and HI, and LO's goes to `rd` too.
    fn multiply(&mut self, i: Instruction, pipe: usize, signed: bool, accumulate: bool) {
        let extend = if signed { Op::SignExtend32 } else { Op::ZeroExtend32 };
        self.get(A, i.rs());
        self.op(extend(A));
        self.get(B, i.rt());
        self.op(extend(B));
        self.op(Op::Mul(A, B));
        if accumulate {
            // HI:LO from the low words of the pipeline's halves.
            self.op(Op::Load(C, LO_SLOT + pipe));
            self.op(Op::ZeroExtend32(C));
            self.op(Op::Load(D, HI_SLOT + pipe));
            self.op(Op::ShiftLeft(D, 32));
            self.op(Op::Or(C, D));
            self.op(Op::Add(A, C));
        }
        self.op(Op::Move(B, A));
        self.op(Op::SignExtend32(B));
        self.op(Op::Store(LO_SLOT + pipe, B));
        self.op(Op::ShiftRight(A, 32));
        self.op(Op::SignExtend32(A));
        self.op(Op::Store(HI_SLOT + pipe, A));
        self.set(i.rd(), B);
    }

    /// `DIV`/`DIVU` on pipeline `pipe`: the quotient goes to its half of LO
    /// and the remainder to that of HI, both sign-extended words.
    ///
    /// The quotient is that of the operands as `f64`s, truncated. That is
    /// exact: two 32-bit integers divide either evenly or to at least
    /// 2^-32 (relatively) short of the next integer, far more than `f64`
    /// rounding moves the result. Nothing here can fault, unlike the
    /// host's integer division.
    fn divide(&mut self, i: Instruction, pipe: usize, signed: bool) {
        let extend = if signed { Op::SignExtend32 } else { Op::ZeroExtend32 };
        let (by_zero, done) = (self.label(), self.label());
        self.get(A, i.rs());
        self.op(extend(A));
        self.get(B, i.rt());
        self.op(extend(B));
        self.op(Op::JumpIfZero(B, by_zero));
        // C = the quotient, A = the remainder.
        self.op(Op::Move(C, A));
        self.op(Op::IntToFloat(C));
        self.op(Op::Move(D, B));
        self.op(Op::IntToFloat(D));
        self.op(Op::FloatDiv(C, D));
        self.op(Op::FloatToInt(C));
        self.op(Op::Move(D, C));
        self.op(Op::Mul(D, B));
        self.op(Op::Sub(A, D));
        self.op(Op::Jump(done));
        // By zero: -1, or 1 for a negative dividend, which remains.
        self.op(Op::Label(by_zero));
        if signed {
            self.op(Op::Move(C, A));
            self.op(Op::ShiftRightArithmetic(C, 63));
            self.op(Op::ShiftLeft(C, 1));
            self.op(Op::XorImmediate(C, -1));
        } else {
            self.op(Op::Const(C, u64::MAX));
        }
        self.op(Op::Label(done));
        self.op(Op::SignExtend32(C));
        self.op(Op::Store(LO_SLOT + pipe, C));
        self.op(Op::SignExtend32(A));
        self.op(Op::Store(HI_SLOT + pipe, A));
    }

    /// The packed (128-bit) instructions of MMI that map onto a few vector
    /// operations. Returns `false` for the others.
    fn packed(&mut self, i: Instruction) -> bool {
        use Lanes::*;
        self.op(Op::LoadVector(S, 2 * i.rs()));
        self.op(Op::LoadVector(T, 2 * i.rt()));
        // `rs op rt`, and `rt op rs` for the interleaving instructions,
        // whose even places are `rt`'s.
        let st = |operation| Some((S, Op::Lanes(operation, S, T)));
        let ts = |operation| Some((T, Op::Lanes(operation, T, S)));
        let words = |order| Some((T, Op::Shuffle(T, T, order)));
        let halves = |order| Some((T, Op::ShuffleHalves(T, T, order)));
        let shift = |kind| Some((T, Op::LaneShift(kind, T, i.sa() as u8)));
        let half_shift = |kind| Some((T, Op::HalfShift(kind, T, i.sa() as u8 & 0xf)));
        // The vector holding the result, after the last operation.
        let (result, last) = match (i.funct(), i.sa()) {
            // MMI0
            (0x08, sa) => match sa {
                0x00 => st(Add),
                0x01 => st(Sub),
                0x02 => st(Greater),
                0x04 => st(AddHalves),
                0x05 => st(SubHalves),
                0x06 => st(GreaterHalves),
                0x07 => st(MaxHalves),
                0x08 => st(AddBytes),
                0x09 => st(SubBytes),
                0x0a => st(GreaterBytes),
                // PEXTLW
                0x12 => ts(InterleaveLowWords),
                // PPACW: the even words of each, side by side.
                0x13 => {
                    self.op(Op::Shuffle(S, S, 0b10_00));
                    self.op(Op::Shuffle(T, T, 0b10_00));
                    ts(InterleaveLowDoubles)
                }
                0x14 => st(AddHalvesSigned),
                0x15 => st(SubHalvesSigned),
                // PEXTLH
                0x16 => ts(InterleaveLowHalves),
                // PPACH: sign-extended, the low halves pack unchanged.
                0x17 => {
                    for vector in [S, T] {
                        self.op(Op::LaneShift(LaneShiftKind::Left, vector, 16));
                        self.op(Op::LaneShift(LaneShiftKind::RightArithmetic, vector, 16));
                    }
                    ts(PackWords)
                }
                0x18 => st(AddBytesSigned),
                0x19 => st(SubBytesSigned),
                // PEXTLB
                0x1a => ts(InterleaveLowBytes),
                // PPACB: zero-extended, the low bytes pack unchanged.
                0x1b => {
                    self.op(Op::Const(A, 0x00ff_00ff));
                    self.op(Op::Splat(X, A));
                    self.op(Op::Lanes(And, S, X));
                    self.op(Op::Lanes(And, T, X));
                    ts(PackBytesUnsigned)
                }
                // PMAXW
                0x03 => self.select_greater(S, T),
                _ => None,
            },
            // MMI1
            (0x28, sa) => match sa {
                0x02 => st(Equal),
                // PMINW
                0x03 => self.select_greater(T, S),
                0x06 => st(EqualHalves),
                0x07 => st(MinHalves),
                0x0a => st(EqualBytes),
                // PEXTUW
                0x12 => ts(InterleaveHighWords),
                0x14 => st(AddHalvesUnsigned),
                0x15 => st(SubHalvesUnsigned),
                // PEXTUH
                0x16 => ts(InterleaveHighHalves),
                0x18 => st(AddBytesUnsigned),
                0x19 => st(SubBytesUnsigned),
                // PEXTUB
                0x1a => ts(InterleaveHighBytes),
                _ => None,
            },
            // MMI2
            (0x09, sa) => match sa {
                // PMFHI, PMFLO
                0x08 => Some((T, Op::LoadVector(T, HI_SLOT))),
                0x09 => Some((T, Op::LoadVector(T, LO_SLOT))),
                // PINTH: rt's lower halves and rs's upper ones.
                0x0a => {
                    self.op(Op::Shuffle(S, S, 0b11_10));
                    ts(InterleaveLowHalves)
                }
                // PCPYLD
                0x0e => ts(InterleaveLowDoubles),
                0x12 => st(And),
                0x13 => st(Xor),
                // PEXEH, PREVH, PEXEW, PROT3W
                0x1a => halves(0b11_00_01_10),
                0x1b => halves(0b00_01_10_11),
                0x1e => words(0b11_00_01_10),
                0x1f => words(0b11_00_10_01),
                _ => None,
            },
            // MMI3
            (0x29, sa) => match sa {
                // PMTHI, PMTLO
                0x08 | 0x09 => {
                    let slot = if sa == 0x08 { HI_SLOT } else { LO_SLOT };
                    self.op(Op::StoreVector(slot, S));
                    return true;
                }
                // PINTEH: the even halves of each.
                0x0a => {
                    self.op(Op::LaneShift(LaneShiftKind::Left, T, 16));
                    self.op(Op::LaneShift(LaneShiftKind::Right, T, 16));
                    self.op(Op::LaneShift(LaneShiftKind::Left, S, 16));
                    st(Or)
                }
                // PCPYUD
                0x0e => st(InterleaveHighDoubles),
                0x12 => st(Or),
                // PNOR
                0x13 => {
                    self.op(Op::Lanes(Or, S, T));
                    self.op(Op::Lanes(Equal, X, X));
                    Some((S, Op::Lanes(Xor, S, X)))
                }
                // PEXCH, PCPYH, PEXCW
                0x1a => halves(0b11_01_10_00),
                0x1b => halves(0),
                0x1e => words(0b11_01_10_00),
                _ => None,
            },
            // PSLLH, PSRLH, PSRAH, PSLLW, PSRLW, PSRAW
            (0x34, _) => half_shift(LaneShiftKind::Left),
            (0x36, _) => half_shift(LaneShiftKind::Right),
            (0x37, _) => half_shift(LaneShiftKind::RightArithmetic),
            (0x3c, _) => shift(LaneShiftKind::Left),
            (0x3e, _) => shift(LaneShiftKind::Right),
            (0x3f, _) => shift(LaneShiftKind::RightArithmetic),
            _ => None,
        }
        .unzip();
        let (Some(result), Some(last)) = (result, last) else { return false };
        self.op(last);
        if i.rd() != 0 {
            self.op(Op::StoreVector(2 * i.rd(), result));
        }
        true
    }

    /// The words of `S` or `T` chosen by `S > T`: those of `greater` where
    /// it holds, of `other` elsewhere (as [`Builder::packed`]'s result and
    /// last operation).
    fn select_greater(&mut self, greater: Vector, other: Vector) -> Option<(Vector, Op)> {
        self.op(Op::MoveVector(X, S));
        self.op(Op::Lanes(Lanes::Greater, X, T));
        self.op(Op::Lanes(Lanes::And, greater, X));
        self.op(Op::Lanes(Lanes::AndNot, X, other));
        Some((greater, Op::Lanes(Lanes::Or, greater, X)))
    }

    /// Leaves through `exit` unless COP1 is usable (the interpreter then
    /// raises the exception).
    fn require_cop1(&mut self, exit: Label) {
        self.op(Op::Load(A, COP1_USABLE));
        self.op(Op::JumpIfZero(A, exit));
    }

    /// `FCR31 = FCR31 & !flags | temp << bit` for a 0/1 `temp` (`bit` is
    /// that of `flags`, or `flags` is cleared when `temp` is `None`).
    fn set_fcr31(&mut self, flags: u32, value: Option<Temp>) {
        self.op(Op::Load(C, FCR31));
        self.op(Op::Const(D, u64::from(!flags)));
        self.op(Op::And(C, D));
        if let Some(value) = value {
            self.op(Op::ShiftLeft(value, flags.trailing_zeros() as u8));
            self.op(Op::Or(C, value));
        }
        self.op(Op::Store(FCR31, C));
    }

    /// `temp` = FPR `reg` as a signed key ordered like the PS2 operand it
    /// holds (see `fpu::operand`): zero and denormals are 0 whatever their
    /// sign, an all-ones exponent is the largest magnitude, and otherwise
    /// the magnitude bits, negated for a negative value. Uses `C` and `D`.
    fn float_key(&mut self, temp: Temp, reg: usize) {
        let (nonzero, normal, done) = (self.label(), self.label(), self.label());
        self.op(Op::Load(temp, fpr(reg)));
        self.op(Op::Move(C, temp));
        self.op(Op::Const(D, 0x7f80_0000));
        self.op(Op::And(C, D));
        self.op(Op::JumpIfNotZero(C, nonzero));
        self.op(Op::Const(temp, 0));
        self.op(Op::Jump(done));
        self.op(Op::Label(nonzero));
        self.op(Op::Xor(C, D));
        self.op(Op::JumpIfNotZero(C, normal));
        self.op(Op::Const(D, u64::from(SIGN)));
        self.op(Op::And(temp, D));
        self.op(Op::Const(D, 0x7f7f_ffff));
        self.op(Op::Or(temp, D));
        self.op(Op::Label(normal));
        self.op(Op::Move(C, temp));
        self.op(Op::ShiftRight(C, 31));
        self.op(Op::Const(D, u64::from(!SIGN)));
        self.op(Op::And(temp, D));
        self.op(Op::JumpIfZero(C, done));
        self.op(Op::Const(C, 0));
        self.op(Op::Sub(C, temp));
        self.op(Op::Move(temp, C));
        self.op(Op::Label(done));
    }

    /// COP1 (opcode 0x11), but for the arithmetic (left to the interpreter).
    /// `temp` = FPR `reg` (or [`FPU_ACC`]) at `slot` as the `f64` operand
    /// [`fpu::operand`] makes of it: a zero exponent reads as signed zero,
    /// an all-ones one as `±f32::MAX`, otherwise the same value (the `f32`
    /// exponent rebiased, the mantissa shifted). Uses `C` and `D`.
    fn float_operand(&mut self, temp: Temp, slot: usize) {
        self.op(Op::Load(temp, slot));
        self.float_from_bits(temp);
    }

    /// `temp` = the PS2 float in `temp`'s low word as an `f64` operand
    /// (see [`Builder::float_operand`]). Uses `C` and `D`.
    fn float_from_bits(&mut self, temp: Temp) {
        let (nonzero, normal, done) = (self.label(), self.label(), self.label());
        self.op(Op::ZeroExtend32(temp));
        self.op(Op::Move(C, temp));
        self.op(Op::ShiftRight(C, 23));
        self.op(Op::Const(D, 0xff));
        self.op(Op::And(C, D));
        self.op(Op::JumpIfNotZero(C, nonzero));
        // Signed zero.
        self.op(Op::ShiftRight(temp, 31));
        self.op(Op::ShiftLeft(temp, 63));
        self.op(Op::Jump(done));
        self.op(Op::Label(nonzero));
        self.op(Op::Xor(C, D));
        self.op(Op::JumpIfNotZero(C, normal));
        self.op(Op::Const(D, u64::from(SIGN)));
        self.op(Op::And(temp, D));
        self.op(Op::Const(D, 0x7f7f_ffff));
        self.op(Op::Or(temp, D));
        self.op(Op::Label(normal));
        // sign << 63 | (exponent + REBIAS) << 52 | mantissa << 29.
        self.op(Op::Move(C, temp));
        self.op(Op::ShiftRight(C, 31));
        self.op(Op::ShiftLeft(C, 63));
        self.op(Op::Move(D, temp));
        self.op(Op::ShiftLeft(D, 33));
        self.op(Op::ShiftRight(D, 56));
        self.op(Op::ShiftLeft(D, 52));
        self.op(Op::ShiftLeft(temp, 41));
        self.op(Op::ShiftRight(temp, 12));
        self.op(Op::Or(temp, D));
        self.op(Op::Or(temp, C));
        self.op(Op::Const(D, REBIAS << 52));
        self.op(Op::Add(temp, D));
        self.op(Op::Label(done));
    }

    /// `A` = the `f64` (bits) in `A` rounded into PS2 format as
    /// [`fpu::round_toward_zero`] does: at or above 2^128 the signed
    /// maximum (overflow), below 2^-126 but not zero signed zero
    /// (underflow), otherwise truncated to 23 mantissa bits. With `flags`,
    /// FCR31's O and U are cleared and the status sets O/SO or U/SU, as
    /// `FpuMut::round` does. Uses `B` to `E`.
    fn float_round(&mut self, flags: bool) {
        let (overflow, small, zero, done) =
            (self.label(), self.label(), self.label(), self.label());
        let set = |l: &mut Self, status: u32| {
            if flags {
                l.op(Op::Load(D, FCR31));
                l.op(Op::Const(E, u64::from(!(flag::O | flag::U))));
                l.op(Op::And(D, E));
                if status != 0 {
                    l.op(Op::Const(E, u64::from(status)));
                    l.op(Op::Or(D, E));
                }
                l.op(Op::Store(FCR31, D));
            }
        };
        // B = exponent, C = sign as a PS2 float.
        self.op(Op::Move(B, A));
        self.op(Op::ShiftLeft(B, 1));
        self.op(Op::ShiftRight(B, 53));
        self.op(Op::Move(C, A));
        self.op(Op::ShiftRight(C, 63));
        self.op(Op::ShiftLeft(C, 31));
        self.op(Op::Const(D, OVERFLOW_EXPONENT - 1));
        self.op(Op::SetLessUnsigned(D, B));
        self.op(Op::JumpIfNotZero(D, overflow));
        self.op(Op::Move(D, B));
        self.op(Op::Const(E, SMALLEST_EXPONENT));
        self.op(Op::SetLessUnsigned(D, E));
        self.op(Op::JumpIfNotZero(D, small));
        // In range: sign | (exponent - REBIAS) << 23 | mantissa >> 29.
        self.op(Op::ShiftLeft(A, 12));
        self.op(Op::ShiftRight(A, 41));
        self.op(Op::Const(D, REBIAS));
        self.op(Op::Sub(B, D));
        self.op(Op::ShiftLeft(B, 23));
        self.op(Op::Or(A, B));
        self.op(Op::Or(A, C));
        set(self, 0);
        self.op(Op::Jump(done));
        self.op(Op::Label(overflow));
        self.op(Op::Const(A, 0x7f7f_ffff));
        self.op(Op::Or(A, C));
        set(self, flag::O | flag::SO);
        self.op(Op::Jump(done));
        // Zero stays zero; anything else below 2^-126 underflows.
        self.op(Op::Label(small));
        self.op(Op::ShiftLeft(A, 1));
        self.op(Op::JumpIfZero(A, zero));
        self.op(Op::Move(A, C));
        set(self, flag::U | flag::SU);
        self.op(Op::Jump(done));
        self.op(Op::Label(zero));
        self.op(Op::Move(A, C));
        set(self, 0);
        self.op(Op::Label(done));
    }

    /// `ADD.S`, `SUB.S`, `MUL.S` and their `ACC` forms (`op` the float
    /// operation, the result going to `to`), and with `accumulate`
    /// (`MADD`/`MSUB` and their `ACC` forms) `ACC op round(fs · ft)`, the
    /// product rounded first, as the interpreter does.
    fn float_arithmetic(
        &mut self,
        i: Instruction,
        op: fn(Temp, Temp) -> Op,
        accumulate: bool,
        to: usize,
    ) {
        self.float_operand(A, fpr(i.fs()));
        self.float_operand(B, fpr(i.ft()));
        if accumulate {
            self.op(Op::FloatMul(A, B));
            self.float_round(false);
            self.float_from_bits(A);
            self.op(Op::Move(B, A));
            self.float_operand(A, FPU_ACC);
        }
        self.op(op(A, B));
        self.float_round(true);
        self.op(Op::Store(to, A));
    }

    /// `DIV.S`. A zero divisor leaves through `exit` (it sets flags).
    fn float_divide(&mut self, i: Instruction, exit: Label) {
        self.require_exponent(fpr(i.ft()), exit);
        self.set_fcr31(flag::I | flag::D, None);
        self.float_operand(A, fpr(i.fs()));
        self.float_operand(B, fpr(i.ft()));
        self.op(Op::FloatDiv(A, B));
        self.float_round(false);
        self.op(Op::Store(fpr(i.fd()), A));
    }

    /// `SQRT.S`. Zeros and negative numbers leave through `exit`.
    fn float_square_root(&mut self, i: Instruction, exit: Label) {
        self.require_exponent(fpr(i.ft()), exit);
        self.op(Op::JumpIfAnySet(A, SIGN, exit));
        self.set_fcr31(flag::I | flag::D, None);
        self.float_operand(A, fpr(i.ft()));
        self.op(Op::FloatSqrt(A, A));
        self.float_round(false);
        self.op(Op::Store(fpr(i.fd()), A));
    }

    /// `A` = the PS2 float in `slot`; leaves through `exit` if its
    /// exponent is zero (it reads as zero).
    fn require_exponent(&mut self, slot: usize, exit: Label) {
        let nonzero = self.label();
        self.op(Op::Load(A, slot));
        self.op(Op::JumpIfAnySet(A, 0x7f80_0000, nonzero));
        self.op(Op::Jump(exit));
        self.op(Op::Label(nonzero));
    }

    fn cop1(&mut self, i: Instruction, exit: Label) -> bool {
        let (rt, fs, ft, fd) = (i.rt(), i.fs(), i.ft(), i.fd());
        self.require_cop1(exit);
        match i.rs() {
            // MFC1
            0x00 => {
                self.op(Op::Load(A, fpr(fs)));
                self.set32(rt, A);
            }
            // CFC1
            0x02 => {
                match fs {
                    31 => self.op(Op::Load(A, FCR31)),
                    0 => self.op(Op::Const(A, u64::from(FCR0_REVISION))),
                    _ => self.op(Op::Const(A, 0)),
                }
                self.set32(rt, A);
            }
            // MTC1
            0x04 => {
                self.get(A, rt);
                self.op(Op::ZeroExtend32(A));
                self.op(Op::Store(fpr(fs), A));
            }
            // CTC1
            0x06 => {
                if fs == 31 {
                    self.get(A, rt);
                    self.op(Op::Const(B, u64::from(FCR31_WRITABLE)));
                    self.op(Op::And(A, B));
                    self.op(Op::Load(C, FCR31));
                    self.op(Op::Const(B, u64::from(!FCR31_WRITABLE)));
                    self.op(Op::And(C, B));
                    self.op(Op::Or(A, C));
                    self.op(Op::Store(FCR31, A));
                }
            }
            0x10 => match i.funct() {
                // ADD.S, SUB.S, MUL.S
                0x00 => self.float_arithmetic(i, Op::FloatAdd, false, fpr(fd)),
                0x01 => self.float_arithmetic(i, Op::FloatSub, false, fpr(fd)),
                0x02 => self.float_arithmetic(i, Op::FloatMul, false, fpr(fd)),
                // DIV.S, SQRT.S
                0x03 => self.float_divide(i, exit),
                0x04 => self.float_square_root(i, exit),
                // ADDA.S, SUBA.S, MULA.S
                0x18 => self.float_arithmetic(i, Op::FloatAdd, false, FPU_ACC),
                0x19 => self.float_arithmetic(i, Op::FloatSub, false, FPU_ACC),
                0x1a => self.float_arithmetic(i, Op::FloatMul, false, FPU_ACC),
                // MADD.S, MSUB.S, MADDA.S, MSUBA.S
                0x1c => self.float_arithmetic(i, Op::FloatAdd, true, fpr(fd)),
                0x1d => self.float_arithmetic(i, Op::FloatSub, true, fpr(fd)),
                0x1e => self.float_arithmetic(i, Op::FloatAdd, true, FPU_ACC),
                0x1f => self.float_arithmetic(i, Op::FloatSub, true, FPU_ACC),
                // ABS.S, NEG.S: bitwise, clearing O and U.
                0x05 | 0x07 => {
                    self.set_fcr31(flag::O | flag::U, None);
                    self.op(Op::Load(A, fpr(fs)));
                    if i.funct() == 0x05 {
                        self.op(Op::Const(B, u64::from(!SIGN)));
                        self.op(Op::And(A, B));
                    } else {
                        self.op(Op::Const(B, u64::from(SIGN)));
                        self.op(Op::Xor(A, B));
                    }
                    self.op(Op::Store(fpr(fd), A));
                }
                // MOV.S
                0x06 => {
                    self.op(Op::Load(A, fpr(fs)));
                    self.op(Op::Store(fpr(fd), A));
                }
                // MAX.S, MIN.S: raw bits compared as sign-magnitude
                // integers, clearing O and U.
                0x28 | 0x29 => {
                    self.set_fcr31(flag::O | flag::U, None);
                    let keep = self.label();
                    self.op(Op::Load(A, fpr(fs)));
                    self.op(Op::SignExtend32(A));
                    self.op(Op::Load(B, fpr(ft)));
                    self.op(Op::SignExtend32(B));
                    // Both negative: the other way round.
                    self.op(Op::Move(C, A));
                    self.op(Op::And(C, B));
                    self.op(Op::ShiftRight(C, 63));
                    self.op(Op::Move(D, A));
                    self.op(Op::SetLess(D, B));
                    self.op(Op::Xor(D, C));
                    if i.funct() == 0x29 {
                        self.op(Op::Const(C, 1));
                        self.op(Op::Xor(D, C));
                    }
                    self.op(Op::JumpIfZero(D, keep));
                    self.op(Op::Move(A, B));
                    self.op(Op::Label(keep));
                    self.op(Op::ZeroExtend32(A));
                    self.op(Op::Store(fpr(fd), A));
                }
                // CVT.W.S
                0x24 => self.float_to_word(fs, fd),
                // C.F.S
                0x30 => self.set_fcr31(flag::C, None),
                // C.EQ.S, C.LT.S, C.LE.S
                0x32 | 0x34 | 0x36 => {
                    self.float_key(A, fs);
                    self.float_key(B, ft);
                    match i.funct() {
                        0x32 => {
                            self.op(Op::Xor(A, B));
                            self.op(Op::Const(B, 1));
                            self.op(Op::SetLessUnsigned(A, B));
                        }
                        0x34 => self.op(Op::SetLess(A, B)),
                        _ => {
                            self.op(Op::SetLess(B, A));
                            self.op(Op::Const(A, 1));
                            self.op(Op::Xor(A, B));
                        }
                    }
                    self.set_fcr31(flag::C, Some(A));
                }
                _ => return false,
            },
            // CVT.S.W
            0x14 if i.funct() == 0x20 => self.word_to_float(fs, fd),
            _ => return false,
        }
        true
    }

    /// `CVT.W.S`: FPR `fd` = FPR `fs` as a PS2 float truncated to an
    /// integer, saturating (`value as i32` in the interpreter, where zero
    /// exponents read as zero and all-ones ones as `±f32::MAX`). Flags are
    /// left alone.
    fn float_to_word(&mut self, fs: usize, fd: usize) {
        let (zero, saturate, right, sign, store) =
            (self.label(), self.label(), self.label(), self.label(), self.label());
        // A = bits, B = exponent.
        self.op(Op::Load(A, fpr(fs)));
        self.op(Op::Move(B, A));
        self.op(Op::ShiftRight(B, 23));
        self.op(Op::Const(C, 0xff));
        self.op(Op::And(B, C));
        // Below 1 (zero and denormals included): 0.
        self.op(Op::Move(C, B));
        self.op(Op::Const(D, 127));
        self.op(Op::SetLessUnsigned(C, D));
        self.op(Op::JumpIfNotZero(C, zero));
        // 2^31 or more: the limit of the sign.
        self.op(Op::Move(C, B));
        self.op(Op::Const(D, 127 + 31));
        self.op(Op::SetLessUnsigned(C, D));
        self.op(Op::JumpIfZero(C, saturate));
        // C = the mantissa with its leading one, shifted by exponent - 150.
        self.op(Op::Move(C, A));
        self.op(Op::Const(D, 0x7f_ffff));
        self.op(Op::And(C, D));
        self.op(Op::Const(D, 0x80_0000));
        self.op(Op::Or(C, D));
        self.op(Op::Move(D, B));
        self.op(Op::Const(E, 127 + 23));
        self.op(Op::SetLessUnsigned(D, E));
        self.op(Op::JumpIfNotZero(D, right));
        self.op(Op::Move(D, B));
        self.op(Op::Sub(D, E));
        self.op(Op::ShiftLeftBy(C, D));
        self.op(Op::Jump(sign));
        self.op(Op::Label(right));
        self.op(Op::Const(D, 127 + 23));
        self.op(Op::Sub(D, B));
        self.op(Op::ShiftRightBy(C, D));
        self.op(Op::Label(sign));
        self.op(Op::ShiftRight(A, 31));
        self.op(Op::JumpIfZero(A, store));
        self.op(Op::Const(D, 0));
        self.op(Op::Sub(D, C));
        self.op(Op::Move(C, D));
        self.op(Op::Jump(store));
        self.op(Op::Label(zero));
        self.op(Op::Const(C, 0));
        self.op(Op::Jump(store));
        // 0x7fff_ffff, or 0x8000_0000 when negative.
        self.op(Op::Label(saturate));
        self.op(Op::Move(C, A));
        self.op(Op::ShiftRight(C, 31));
        self.op(Op::Const(D, 0x7fff_ffff));
        self.op(Op::Add(C, D));
        self.op(Op::Label(store));
        self.op(Op::ZeroExtend32(C));
        self.op(Op::Store(fpr(fd), C));
    }

    /// `CVT.S.W`: FPR `fd` = the integer in FPR `fs` as a PS2 float,
    /// rounded toward zero. Flags are left alone.
    fn word_to_float(&mut self, fs: usize, fd: usize) {
        let positive = self.label();
        // B = the sign, A = the magnitude (at most 2^31).
        self.op(Op::Load(A, fpr(fs)));
        self.op(Op::SignExtend32(A));
        self.op(Op::Move(B, A));
        self.op(Op::ShiftRight(B, 63));
        self.op(Op::JumpIfZero(B, positive));
        self.op(Op::Const(C, 0));
        self.op(Op::Sub(C, A));
        self.op(Op::Move(A, C));
        self.op(Op::Label(positive));
        // Exactly as an `f64`: (2^52 + magnitude) - 2^52, then the sign.
        let two_52 = 2f64.powi(52).to_bits();
        self.op(Op::Const(C, two_52));
        self.op(Op::Or(A, C));
        self.op(Op::FloatSub(A, C));
        self.op(Op::ShiftLeft(B, 63));
        self.op(Op::Or(A, B));
        self.float_round(false);
        self.op(Op::Store(fpr(fd), A));
    }

    /// `A` = the instruction's virtual address `GPR[rs] + offset` (32-bit).
    fn address(&mut self, i: Instruction) {
        self.immediate(i, i.simm64(), Op::Add);
        self.op(Op::ZeroExtend32(A));
    }

    /// Leaves through `exit` if RAM address `A` lies in a code line compiled
    /// code was built from: the interpreter's store then reports the
    /// write. (Accesses are aligned and at most 16 bytes, so they stay in
    /// one line; the table index drops the address bits above RAM.) Uses
    /// `B` and `C`.
    fn require_data_line(&mut self, exit: Label) {
        let line_bits = CODE_LINE_SIZE.trailing_zeros() as u8;
        self.op(Op::Move(C, A));
        self.op(Op::ShiftRight(C, line_bits));
        self.op(Op::Move(B, C));
        self.op(Op::ShiftRight(C, 6));
        self.op(Op::LoadIndexed { temp: C, base: CODE_LINES, len: CODE_LINE_SLOTS, index: C });
        self.op(Op::ShiftRightBy(C, B));
        self.op(Op::JumpIfAnySet(C, 1, exit));
    }

    /// Emits `access` for the `bytes`-wide access at virtual address `A`
    /// where it lands, as [`Ee::translate`] maps it: in main RAM with
    /// [`Region::Main`], for a store after [`Builder::require_data_line`],
    /// or in the scratchpad (`0x7000_0000..0x8000_0000`, mirrored) with
    /// [`Region::Second`] (code never runs from there, so its stores need
    /// no check). Memory operations wrap `A` to the region. A misaligned
    /// access or any other address leaves through `exit`.
    ///
    /// The scratchpad's part lies out of line: its addresses have a bit
    /// above RAM set, so RAM accesses need a single test. `access` must
    /// only move data between temporaries and memory; `D` and `E` keep
    /// their values up to it, `B` and `C` do not.
    fn memory_access(
        &mut self,
        bytes: u32,
        store: bool,
        exit: Label,
        access: impl Fn(&mut Self, Region),
    ) {
        let (elsewhere, done) = (self.label(), self.label());
        let outside = PHYSICAL_MASK & !(self.ram as u32 - 1);
        self.op(Op::JumpIfAnySet(A, outside | (bytes - 1), elsewhere));
        if store {
            self.require_data_line(exit);
        }
        access(self, Region::Main);
        self.op(Op::Label(done));

        let main = std::mem::take(&mut self.ops);
        self.op(Op::Label(elsewhere));
        self.op(Op::Move(B, A));
        self.op(Op::ShiftRight(B, 28));
        self.op(Op::XorImmediate(B, (SCRATCHPAD_BASE >> 28) as i32));
        self.op(Op::JumpIfNotZero(B, exit));
        if bytes > 1 {
            self.op(Op::JumpIfAnySet(A, bytes - 1, exit));
        }
        access(self, Region::Second);
        self.op(Op::Jump(done));
        let cold = std::mem::replace(&mut self.ops, main);
        self.cold.extend(cold);
    }

    fn load(&mut self, i: Instruction, width: Width, signed: bool, exit: Label) {
        self.address(i);
        self.memory_access(width.bytes() as u32, false, exit, |l, region| {
            l.op(Op::LoadMemory { temp: B, address: A, width, signed, region });
        });
        self.set(i.rt(), B);
    }

    fn store(&mut self, i: Instruction, width: Width, exit: Label) {
        self.address(i);
        self.get(E, i.rt());
        self.memory_access(width.bytes() as u32, true, exit, |l, region| {
            l.op(Op::StoreMemory { address: A, value: E, width, region });
        });
    }

    /// `A` = the quadword address of `LQ`/`SQ` (low four bits ignored).
    fn quad_address(&mut self, i: Instruction) {
        self.address(i);
        self.op(Op::AndImmediate(A, !0xf));
    }

    fn load_quad(&mut self, i: Instruction, exit: Label) {
        self.quad_address(i);
        self.memory_access(1, false, exit, |l, region| {
            let width = Width::Double;
            l.op(Op::LoadMemory { temp: B, address: A, width, signed: false, region });
            l.op(Op::AddImmediate(A, 8));
            l.op(Op::LoadMemory { temp: C, address: A, width, signed: false, region });
        });
        if i.rt() != 0 {
            self.op(Op::Store(2 * i.rt(), B));
            self.op(Op::Store(2 * i.rt() + 1, C));
        }
    }

    fn store_quad(&mut self, i: Instruction, exit: Label) {
        self.quad_address(i);
        let rt = i.rt();
        self.get(D, rt);
        self.op(if rt == 0 { Op::Const(E, 0) } else { Op::Load(E, 2 * rt + 1) });
        self.memory_access(1, true, exit, |l, region| {
            let width = Width::Double;
            l.op(Op::StoreMemory { address: A, value: D, width, region });
            l.op(Op::AddImmediate(A, 8));
            l.op(Op::StoreMemory { address: A, value: E, width, region });
        });
    }

    /// Lowers branch `i` (instruction `k`, at `pc`) and its delay slot,
    /// ending the block. Returns `false` if the delay slot does not
    /// compile.
    fn branch(
        &mut self,
        branch: Branch,
        i: Instruction,
        pc: u32,
        k: usize,
        delay: Instruction,
    ) -> bool {
        use Condition::*;
        let slot = pc.wrapping_add(4);
        if matches!(branch.condition, FpuFalse | FpuTrue) {
            let exit = self.stub(Stub::Return { count: k, pc });
            self.require_cop1(exit);
        }
        // Decide first: the link or the delay slot may overwrite an operand.
        // `TAKEN` keeps the decision across the slot, whose instruction
        // does not use it: the branch is taken when it is zero, or when it
        // is not.
        let taken = match branch.condition {
            Always => Taken::Always,
            FpuFalse | FpuTrue => {
                self.op(Op::Load(TAKEN, FCR31));
                self.op(Op::AndImmediate(TAKEN, flag::C as i32));
                if branch.condition == FpuFalse { Taken::IfZero } else { Taken::IfNotZero }
            }
            Equal | NotEqual => {
                self.get(TAKEN, i.rs());
                if i.rt() != 0 {
                    self.get(B, i.rt());
                    self.op(Op::Xor(TAKEN, B));
                }
                if branch.condition == Equal { Taken::IfZero } else { Taken::IfNotZero }
            }
            LessOrEqualZero | GreaterThanZero => {
                self.op(Op::Const(TAKEN, 0));
                self.get(B, i.rs());
                self.op(Op::SetLess(TAKEN, B));
                if branch.condition == LessOrEqualZero { Taken::IfZero } else { Taken::IfNotZero }
            }
            LessThanZero | GreaterOrEqualZero => {
                self.get(TAKEN, i.rs());
                self.op(Op::ShiftRight(TAKEN, 63));
                let zero = branch.condition == GreaterOrEqualZero;
                if zero { Taken::IfZero } else { Taken::IfNotZero }
            }
        };
        let target = match branch.destination {
            Destination::Relative => Some(slot.wrapping_add(i.branch_offset())),
            Destination::Region => Some((slot & 0xf000_0000) | (i.target() << 2)),
            Destination::Register => None,
        };
        if target.is_none() {
            self.get(C, i.rs());
            self.op(Op::ZeroExtend32(C));
            self.op(Op::Store(BRANCH_TARGET, C));
        }
        if let Some(link) = branch.link {
            self.op(Op::Const(D, u64::from(pc.wrapping_add(8))));
            self.set(link, D);
        }
        if branch.likely {
            let skip = self.stub(Stub::Link { count: k + 1, pc: pc.wrapping_add(8) });
            self.jump_unless(taken, skip);
        }

        let slot_exit = self.stub(Stub::DelaySlot { count: k + 1, slot, taken, target });
        if !self.plain(delay, slot_exit) {
            return false;
        }

        // A likely branch that is not taken has left already.
        if !branch.likely {
            let not_taken = self.stub(Stub::Link { count: k + 2, pc: pc.wrapping_add(8) });
            self.jump_unless(taken, not_taken);
        }
        match target {
            Some(target) => self.op(Op::Link(target)),
            // A register target runs on in the block compiled there, if
            // the run loop has entered it before (see `Recompiler::find`).
            None => {
                self.op(Op::Load(A, BRANCH_TARGET));
                self.op(Op::Dispatch(A));
            }
        }
        true
    }

    /// Continues at `label` if a branch is not taken.
    fn jump_unless(&mut self, taken: Taken, label: Label) {
        match taken {
            Taken::Always => {}
            Taken::IfZero => self.op(Op::JumpIfNotZero(TAKEN, label)),
            Taken::IfNotZero => self.op(Op::JumpIfZero(TAKEN, label)),
        }
    }
}

/// The labels `ops` jump to.
fn jump_targets(ops: &[Op]) -> HashSet<Label> {
    ops.iter().filter_map(jump_target).collect()
}

fn jump_target(op: &Op) -> Option<Label> {
    match *op {
        Op::Jump(label)
        | Op::JumpIfZero(_, label)
        | Op::JumpIfNotZero(_, label)
        | Op::JumpIfAnySet(_, _, label)
        | Op::JumpIfNegative(_, label) => Some(label),
        _ => None,
    }
}

/// The architectural slot each caching temporary holds at some point.
type Cached = [Option<usize>; CACHING.len()];

/// Keeps registers in the [`CACHING`] temporaries, which lowering leaves
/// alone: loads of a slot whose value one holds become moves.
///
/// Every store still goes to its slot, so the state is complete wherever
/// the block leaves, and a caching temporary always equals the slot it
/// stands for. Where paths join, only what all of them agree on is kept;
/// if a jump back (from code out of line) disagrees with what was assumed
/// at its label, `ops` are returned as they were.
fn cache_registers(ops: Vec<Op>) -> Vec<Op> {
    // Whether the next access of the slot each op accesses is a load.
    let mut loaded_next = vec![false; ops.len()];
    let mut next = [false; ARCH_SLOTS];
    for (op, loaded_next) in ops.iter().zip(&mut loaded_next).rev() {
        match *op {
            Op::Load(_, slot) if slot < ARCH_SLOTS => {
                *loaded_next = std::mem::replace(&mut next[slot], true);
            }
            Op::Store(slot, _) if slot < ARCH_SLOTS => {
                *loaded_next = std::mem::replace(&mut next[slot], false);
            }
            Op::StoreVector(slot, _) if slot + 1 < ARCH_SLOTS => {
                (next[slot], next[slot + 1]) = (false, false);
            }
            _ => {}
        }
    }
    let join = |a: Cached, b: Cached| -> Cached {
        std::array::from_fn(|k| if a[k] == b[k] { a[k] } else { None })
    };
    let mut out = Vec::with_capacity(ops.len() + ops.len() / 4);
    // `None` where control flow does not arrive.
    let mut now: Option<Cached> = Some([None; CACHING.len()]);
    let mut at_label = HashMap::<Label, Cached>::new();
    let mut passed = HashSet::<Label>::new();
    let mut used = [0; CACHING.len()];
    for (n, &op) in ops.iter().enumerate() {
        if let Some(label) = jump_target(&op) {
            let state = now.unwrap_or_default();
            if passed.contains(&label) {
                let assumed = at_label[&label];
                if assumed.iter().zip(&state).any(|(a, s)| a.is_some() && a != s) {
                    return ops;
                }
            } else {
                at_label.entry(label).and_modify(|a| *a = join(*a, state)).or_insert(state);
            }
        }
        match op {
            Op::Label(label) => {
                let arriving = at_label.get(&label).copied();
                let state = match (now, arriving) {
                    (Some(a), Some(b)) => join(a, b),
                    (a, b) => a.or(b).unwrap_or_default(),
                };
                passed.insert(label);
                at_label.insert(label, state);
                now = Some(state);
                out.push(op);
            }
            Op::Load(_, slot) | Op::Store(slot, _) if slot < ARCH_SLOTS => {
                let state = now.get_or_insert_default();
                let held = state.iter().position(|&s| s == Some(slot));
                let temp = match (op, held) {
                    (Op::Load(temp, _), Some(k)) => {
                        used[k] = n;
                        out.push(Op::Move(temp, CACHING[k]));
                        continue;
                    }
                    (Op::Load(temp, _) | Op::Store(_, temp), _) => temp,
                    _ => unreachable!("matched above"),
                };
                out.push(op);
                if loaded_next[n] {
                    let free = held.or_else(|| state.iter().position(Option::is_none));
                    // The one unused for longest makes room.
                    let k = free.unwrap_or_else(|| {
                        (0..CACHING.len()).min_by_key(|&k| used[k]).expect("some temporaries")
                    });
                    (state[k], used[k]) = (Some(slot), n);
                    out.push(Op::Move(CACHING[k], temp));
                } else if let Some(k) = held {
                    state[k] = None;
                }
            }
            // Vectors work on the slots themselves (which every store
            // reaches): one written makes the two it spans stale.
            Op::StoreVector(slot, _) => {
                for held in now.get_or_insert_default() {
                    if held.is_some_and(|held| held == slot || held == slot + 1) {
                        *held = None;
                    }
                }
                out.push(op);
            }
            _ => {
                out.push(op);
                if matches!(op, Op::Jump(_) | Op::Return(_) | Op::Link(_) | Op::Dispatch(_)) {
                    now = None;
                }
            }
        }
    }
    out
}
