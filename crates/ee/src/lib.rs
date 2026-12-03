//! Emotion Engine (EE) core.
//!
//! The EE is the PS2's main CPU: a MIPS R5900 with 128-bit general purpose
//! registers, the MMI (multimedia) SIMD extension, a single-precision FPU
//! (COP1), a system control coprocessor (COP0) and 16 KiB of scratchpad RAM.
//!
//! The interpreter is the reference, written for clarity and correctness
//! first. A [`Recompiler`] runs straight-line stretches of code as native
//! code where it can and leaves the rest to the interpreter; it is tested
//! to produce exactly the interpreter's results.
//!
//! The CPU talks to the rest of the system exclusively through the [`Bus`]
//! trait, which receives *physical* addresses.

pub mod asm;
mod bus;
mod cop0;
mod cpu;
pub mod disasm;
mod error;
mod exception;
mod fpu;
mod instruction;
mod interpreter;
mod lanes;
mod memory;
mod recompiler;

pub use asm::{AsmError, assemble};
pub use bus::Bus;
pub use cop0::{Cop0, TLB_ENTRIES, TlbEntry, reg as cop0_reg};
pub use cpu::{Ee, SCRATCHPAD_SIZE};
pub use disasm::disassemble;
pub use error::EeError;
pub use exception::Exception;
pub use fpu::{Fpu, FpuMut};
pub use instruction::Instruction;
pub use recompiler::{CODE_LINE_SIZE, CODE_PAGE_SIZE, Recompiler};
