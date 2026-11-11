//! Blocks: small register-machine programs compiled to native code.

use std::fmt;

use crate::x64::{Alu, AsmError, AsmLabel, Assembler, Condition, Reg, Shift};

/// Number of temporaries a block can use.
pub const TEMPS: usize = 8;

/// The host registers of the temporaries: all caller-saved in the System V
/// convention the block is called with, so none needs saving.
const TEMP_REGISTERS: [Reg; TEMPS] =
    [Reg::Rax, Reg::Rcx, Reg::Rdx, Reg::Rsi, Reg::R8, Reg::R9, Reg::R10, Reg::R11];
/// The register holding the state pointer (the first argument).
const STATE: Reg = Reg::Rdi;

/// A 64-bit temporary, `Temp(0)` to `Temp(TEMPS - 1)`. Temporaries start
/// with unspecified values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Temp(pub u8);

/// A jump target inside a block, numbered by the block's author.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Label(pub u16);

/// One operation of a block. Arithmetic is 64-bit and wraps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Op {
    /// `temp = value`.
    Const(Temp, u64),
    /// `temp = state[slot]`.
    Load(Temp, usize),
    /// `state[slot] = temp`.
    Store(usize, Temp),
    /// `destination = source`.
    Move(Temp, Temp),
    /// `destination += source`.
    Add(Temp, Temp),
    /// `destination -= source`.
    Sub(Temp, Temp),
    /// `destination &= source`.
    And(Temp, Temp),
    /// `destination |= source`.
    Or(Temp, Temp),
    /// `destination ^= source`.
    Xor(Temp, Temp),
    /// `temp <<= count` (`count` < 64).
    ShiftLeft(Temp, u8),
    /// `temp >>= count`, filling with zeros.
    ShiftRight(Temp, u8),
    /// `temp >>= count`, filling with the sign bit.
    ShiftRightArithmetic(Temp, u8),
    /// Marks the position jumps to this label go to.
    Label(Label),
    /// Continues at the label.
    Jump(Label),
    /// Continues at the label if `temp` is zero.
    JumpIfZero(Temp, Label),
    /// Continues at the label if `temp` is not zero.
    JumpIfNotZero(Temp, Label),
    /// Leaves the block with `temp` as its result.
    Return(Temp),
}

/// Why a block could not be compiled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// An operation names a state slot the block was not given.
    SlotOutOfRange {
        /// The slot named.
        slot: usize,
        /// The number of slots the block was compiled for.
        slots: usize,
    },
    /// An operation names a temporary that does not exist.
    NoSuchTemp(u8),
    /// A shift count of 64 or more.
    ShiftTooLong(u8),
    /// A jump to a label the block does not contain.
    UnboundLabel,
    /// A label marked twice.
    DuplicateLabel,
    /// The system refused to provide executable memory.
    Memory(std::io::ErrorKind),
    /// There is no backend for this processor.
    UnsupportedHost,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SlotOutOfRange { slot, slots } => {
                write!(f, "state slot {slot} is outside the block's {slots} slots")
            }
            Self::NoSuchTemp(temp) => write!(f, "temporary {temp} does not exist ({TEMPS} do)"),
            Self::ShiftTooLong(count) => write!(f, "shift by {count} bits"),
            Self::UnboundLabel => f.write_str("jump to a label the block does not contain"),
            Self::DuplicateLabel => f.write_str("label marked twice"),
            Self::Memory(kind) => write!(f, "no executable memory: {kind}"),
            Self::UnsupportedHost => f.write_str("no native code backend for this processor"),
        }
    }
}

impl std::error::Error for Error {}

/// Native code for a sequence of [`Op`]s, working on a state of `u64`
/// slots.
#[derive(Debug)]
pub struct Block {
    #[cfg(target_arch = "x86_64")]
    code: crate::memory::Code,
    slots: usize,
}

impl Block {
    /// Compiles `ops` for a state of `slots` slots. Execution starts at
    /// the first operation; running off the end returns 0.
    pub fn compile(ops: &[Op], slots: usize) -> Result<Self, Error> {
        let bytes = emit(ops, slots)?;
        #[cfg(target_arch = "x86_64")]
        {
            // `emit` has checked every slot against `slots`, which is what
            // `run` relies on.
            let code =
                crate::memory::Code::new(&bytes).map_err(|error| Error::Memory(error.kind()))?;
            Ok(Self { code, slots })
        }
        #[cfg(not(target_arch = "x86_64"))]
        {
            let _ = bytes;
            Err(Error::UnsupportedHost)
        }
    }

    /// The number of state slots the block may use.
    pub fn slots(&self) -> usize {
        self.slots
    }

    /// Runs the block on `state` and returns its result.
    ///
    /// # Panics
    ///
    /// If `state` has fewer slots than the block was compiled for.
    pub fn run(&self, state: &mut [u64]) -> u64 {
        assert!(
            state.len() >= self.slots,
            "a block for {} slots was given {}",
            self.slots,
            state.len()
        );
        #[cfg(target_arch = "x86_64")]
        {
            self.code.run_verified(state)
        }
        #[cfg(not(target_arch = "x86_64"))]
        {
            unreachable!("blocks only exist where there is a backend")
        }
    }
}

/// Checks `ops` and translates them to x86-64 code: a System V function of
/// the state pointer that reads and writes only slots below `slots`, uses
/// only [`TEMP_REGISTERS`] and no stack, jumps only inside itself and
/// always returns unless the program loops forever. `Block::run` is sound
/// because of exactly these properties, so each arm below must keep them.
fn emit(ops: &[Op], slots: usize) -> Result<Vec<u8>, Error> {
    let register = |temp: Temp| {
        TEMP_REGISTERS.get(usize::from(temp.0)).copied().ok_or(Error::NoSuchTemp(temp.0))
    };
    // Byte offset of a slot, which must fit the 32-bit displacement.
    let offset = |slot: usize| {
        let in_range = slot < slots;
        let offset = slot.checked_mul(8).and_then(|bytes| i32::try_from(bytes).ok());
        offset.filter(|_| in_range).ok_or(Error::SlotOutOfRange { slot, slots })
    };
    let count = |count: u8| if count < 64 { Ok(count) } else { Err(Error::ShiftTooLong(count)) };

    let mut assembler = Assembler::default();
    let mut labels = std::collections::HashMap::<Label, AsmLabel>::new();
    let mut target = |assembler: &mut Assembler, label: Label| {
        *labels.entry(label).or_insert_with(|| assembler.label())
    };
    for &op in ops {
        match op {
            Op::Const(temp, value) => assembler.mov_immediate(register(temp)?, value),
            Op::Load(temp, slot) => assembler.load(register(temp)?, STATE, offset(slot)?),
            Op::Store(slot, temp) => assembler.store(STATE, offset(slot)?, register(temp)?),
            Op::Move(destination, source) => {
                assembler.mov(register(destination)?, register(source)?);
            }
            Op::Add(destination, source) => {
                assembler.alu(Alu::Add, register(destination)?, register(source)?);
            }
            Op::Sub(destination, source) => {
                assembler.alu(Alu::Sub, register(destination)?, register(source)?);
            }
            Op::And(destination, source) => {
                assembler.alu(Alu::And, register(destination)?, register(source)?);
            }
            Op::Or(destination, source) => {
                assembler.alu(Alu::Or, register(destination)?, register(source)?);
            }
            Op::Xor(destination, source) => {
                assembler.alu(Alu::Xor, register(destination)?, register(source)?);
            }
            Op::ShiftLeft(temp, bits) => {
                assembler.shift(Shift::Left, register(temp)?, count(bits)?);
            }
            Op::ShiftRight(temp, bits) => {
                assembler.shift(Shift::Right, register(temp)?, count(bits)?);
            }
            Op::ShiftRightArithmetic(temp, bits) => {
                assembler.shift(Shift::RightArithmetic, register(temp)?, count(bits)?);
            }
            Op::Label(label) => {
                let label = target(&mut assembler, label);
                assembler.bind(label);
            }
            Op::Jump(label) => {
                let label = target(&mut assembler, label);
                assembler.jump(label);
            }
            Op::JumpIfZero(temp, label) | Op::JumpIfNotZero(temp, label) => {
                let register = register(temp)?;
                let label = target(&mut assembler, label);
                let condition = if matches!(op, Op::JumpIfZero(..)) {
                    Condition::Zero
                } else {
                    Condition::NotZero
                };
                assembler.alu(Alu::Test, register, register);
                assembler.jump_if(condition, label);
            }
            Op::Return(temp) => {
                let register = register(temp)?;
                if register != Reg::Rax {
                    assembler.mov(Reg::Rax, register);
                }
                assembler.ret();
            }
        }
    }
    // Running off the end returns 0 rather than executing what follows.
    assembler.mov_immediate(Reg::Rax, 0);
    assembler.ret();
    assembler.finish().map_err(|error| match error {
        AsmError::UnboundLabel => Error::UnboundLabel,
        AsmError::DuplicateLabel => Error::DuplicateLabel,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: Temp = Temp(0);
    const B: Temp = Temp(1);
    const C: Temp = Temp(2);

    #[test]
    fn rejects_programs_that_could_leave_their_state() {
        let compile = |ops: &[Op], slots| Block::compile(ops, slots).map(|_| ());
        assert_eq!(compile(&[Op::Load(A, 4)], 4), Err(Error::SlotOutOfRange { slot: 4, slots: 4 }));
        assert_eq!(
            compile(&[Op::Store(usize::MAX / 4, A)], usize::MAX),
            Err(Error::SlotOutOfRange { slot: usize::MAX / 4, slots: usize::MAX }),
            "the offset does not fit the instruction"
        );
        assert_eq!(compile(&[Op::Const(Temp(8), 0)], 1), Err(Error::NoSuchTemp(8)));
        assert_eq!(compile(&[Op::ShiftLeft(A, 64)], 1), Err(Error::ShiftTooLong(64)));
        assert_eq!(compile(&[Op::Jump(Label(1))], 1), Err(Error::UnboundLabel));
        let twice = [Op::Label(Label(1)), Op::Label(Label(1))];
        assert_eq!(compile(&twice, 1), Err(Error::DuplicateLabel));
    }

    #[cfg(target_arch = "x86_64")]
    mod native {
        use super::*;

        #[test]
        fn computes_on_the_state_and_returns_a_value() {
            let ops =
                [Op::Load(A, 0), Op::Load(B, 1), Op::Add(A, B), Op::Store(2, A), Op::Return(B)];
            let block = Block::compile(&ops, 3).unwrap();
            let mut state = [40, 2, 0, 99];
            assert_eq!(block.run(&mut state), 2);
            assert_eq!(state, [40, 2, 42, 99], "slot 3 is outside the block and untouched");
            assert_eq!(block.slots(), 3);
        }

        #[test]
        fn every_operation_matches_rust_arithmetic() {
            let (x, y) = (0xfedc_ba98_7654_3210u64, 0x0123_4567_89ab_cdefu64);
            type Binary = fn(Temp, Temp) -> Op;
            let binary: [(Binary, u64); 5] = [
                (Op::Add, x.wrapping_add(y)),
                (Op::Sub, x.wrapping_sub(y)),
                (Op::And, x & y),
                (Op::Or, x | y),
                (Op::Xor, x ^ y),
            ];
            for (op, expected) in binary {
                let ops = [Op::Const(A, x), Op::Const(B, y), op(A, B), Op::Return(A)];
                assert_eq!(Block::compile(&ops, 0).unwrap().run(&mut []), expected);
            }
            type ByConstant = fn(Temp, u8) -> Op;
            let shifts: [(ByConstant, u8, u64); 4] = [
                (Op::ShiftLeft, 12, x << 12),
                (Op::ShiftRight, 12, x >> 12),
                (Op::ShiftRightArithmetic, 12, ((x as i64) >> 12) as u64),
                (Op::ShiftRightArithmetic, 63, u64::MAX),
            ];
            for (op, bits, expected) in shifts {
                let ops = [Op::Const(C, x), op(C, bits), Op::Return(C)];
                assert_eq!(Block::compile(&ops, 0).unwrap().run(&mut []), expected);
            }
        }

        #[test]
        fn every_temporary_is_a_distinct_register() {
            // Fill all of them, then store them: none may clobber another
            // (or the state pointer).
            let temps = (0..TEMPS as u8).map(Temp);
            let mut ops: Vec<Op> =
                temps.clone().map(|t| Op::Const(t, 0x1_0000_0001 * (u64::from(t.0) + 1))).collect();
            ops.extend(temps.clone().map(|t| Op::Store(usize::from(t.0), t)));
            ops.extend(temps.clone().map(|t| Op::Move(t, Temp(7 - t.0))));
            ops.extend(temps.map(|t| Op::Store(TEMPS + usize::from(t.0), t)));
            let mut state = [0; 2 * TEMPS];
            Block::compile(&ops, 2 * TEMPS).unwrap().run(&mut state);
            let value = |n: u64| 0x1_0000_0001 * (n + 1);
            let expected: Vec<u64> =
                (0..8).map(value).chain([7, 6, 5, 4, 4, 5, 6, 7].map(value)).collect();
            assert_eq!(state.to_vec(), expected);
        }

        #[test]
        fn loops_and_conditions() {
            // state[1] = sum of 1..=state[0]; returns 7 if the sum is zero.
            let (top, done, zero) = (Label(0), Label(1), Label(2));
            let ops = [
                Op::Load(A, 0),
                Op::Const(B, 0),
                Op::Const(C, 1),
                Op::Label(top),
                Op::JumpIfZero(A, done),
                Op::Add(B, A),
                Op::Sub(A, C),
                Op::Jump(top),
                Op::Label(done),
                Op::Store(1, B),
                Op::JumpIfNotZero(B, zero),
                Op::Const(A, 7),
                Op::Return(A),
                Op::Label(zero),
            ];
            let block = Block::compile(&ops, 2).unwrap();
            let mut state = [100_000, 0];
            assert_eq!(block.run(&mut state), 0, "running off the end returns 0");
            assert_eq!(state[1], 100_000 * 100_001 / 2);
            let mut state = [0, 5];
            assert_eq!((block.run(&mut state), state[1]), (7, 0));
        }

        #[test]
        fn blocks_are_independent_and_can_move_between_threads() {
            let blocks: Vec<Block> = (0..200u64)
                .map(|n| Block::compile(&[Op::Const(A, n), Op::Return(A)], 0).unwrap())
                .collect();
            let results = std::thread::spawn(move || {
                blocks.iter().map(|block| block.run(&mut [])).collect::<Vec<_>>()
            });
            assert_eq!(results.join().unwrap(), (0..200).collect::<Vec<_>>());
        }

        #[test]
        #[should_panic(expected = "a block for 2 slots was given 1")]
        fn a_short_state_is_refused() {
            Block::compile(&[Op::Load(A, 1)], 2).unwrap().run(&mut [0]);
        }
    }
}
