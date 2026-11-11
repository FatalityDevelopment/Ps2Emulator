//! ps2-jit — the native code backend.
//!
//! This is the one crate of the workspace allowed to use `unsafe`, and
//! inside it only `memory.rs` does: it maps executable memory and jumps
//! into it. Everything the other crates see is safe to call, and stays
//! sound because of what a [`Block`] can express:
//!
//! - A block is compiled from [`Op`]s, a small register-machine program.
//!   Its only window on the world is a state slice of `u64` slots; every
//!   slot an operation names is checked against the slot count the block
//!   was compiled for, and [`Block::run`] refuses a shorter slice.
//! - The code it becomes uses caller-saved registers only, no stack and
//!   no calls, so it cannot disturb its caller.
//! - Jumps go to labels inside the block, all bound exactly once.
//!
//! So a wrong program computes wrong values in its own state, as a wrong
//! interpreter would; it cannot touch other memory. The front ends (the
//! VU and EE block compilers) lower their decoded blocks to these
//! operations and keep their interpreters as the oracle for differential
//! tests.
//!
//! The backend emits x86-64 ([`Block::compile`] reports
//! [`Error::UnsupportedHost`] elsewhere, where the interpreters remain in
//! use). Operations for the things blocks still need — calls back into
//! the emulator for memory and devices, floating point and vectors —
//! are added here, each with the argument for why it keeps the above true.

mod block;
#[cfg(target_arch = "x86_64")]
mod memory;
mod x64;

pub use block::{Block, Error, Label, Op, TEMPS, Temp};
