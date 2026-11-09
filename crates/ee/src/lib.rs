//! Emotion Engine (EE) core.
//!
//! The EE is the PS2's main CPU: a MIPS R5900 with 128-bit general purpose
//! registers, the MMI (multimedia) SIMD extension, a single-precision FPU
//! (COP1), a system control coprocessor (COP0) and 16 KiB of scratchpad RAM.
//!
//! This crate currently provides a reference interpreter. It is intentionally
//! written for clarity and correctness first; faster execution strategies
//! (cached interpreter, recompiler) can be layered on later and validated
//! against it.
//!
//! The CPU talks to the rest of the system exclusively through the [`Bus`]
//! trait, which receives *physical* addresses.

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

pub use bus::Bus;
pub use cop0::{Cop0, TLB_ENTRIES, TlbEntry, reg as cop0_reg};
pub use cpu::{Ee, SCRATCHPAD_SIZE};
pub use disasm::disassemble;
pub use error::EeError;
pub use exception::Exception;
pub use fpu::Fpu;
pub use instruction::Instruction;
