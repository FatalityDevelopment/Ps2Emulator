//! ps2-jit — the native code backend.
//!
//! This is the one crate of the workspace allowed to use `unsafe`, and
//! inside it only `memory.rs` does: it maps executable memory and jumps
//! into it. Everything the other crates see is safe to call, and stays
//! sound because of what a [`Block`] can express:
//!
//! - A block is compiled from [`Op`]s, a small register-machine program.
//!   Its only windows on the world are a state slice of `u64` slots and
//!   two memory slices of bytes (its [`Layout`]). Every slot an operation
//!   names is checked against the slot count the block was compiled for,
//!   every memory address is masked to its memory's size, and
//!   [`Arena::run`] refuses a shorter state or memories of other sizes.
//! - The code it becomes writes caller-saved registers only, uses no
//!   stack and makes no calls, so it cannot disturb its caller. (It is
//!   entered through a trampoline that keeps the second memory's pointer
//!   in a callee-saved register and restores that register after.)
//! - Jumps go to labels inside the block, all bound exactly once, or
//!   through the block's slots of its arena's link table, which only ever
//!   hold the block's own return stubs or entries of blocks compiled for
//!   the same layout ([`Arena::link`]).
//!
//! So a wrong program computes wrong values in its own state, as a wrong
//! interpreter would; it cannot touch other memory. The front ends (the
//! VU and EE block compilers) lower their decoded blocks to these
//! operations and keep their interpreters as the oracle for differential
//! tests.
//!
//! Blocks live in an [`Arena`]: one region of executable memory that is
//! writable only while a block is copied in. [`Block`] is a single block
//! in an arena of its own.
//!
//! The backend emits x86-64 ([`Arena::new`] reports
//! [`Error::UnsupportedHost`] elsewhere, where the interpreters remain in
//! use). Besides 64-bit temporaries, blocks have [`Vector`]s of four
//! 32-bit lanes in the SSE registers (all caller-saved in the System V
//! convention blocks are called with), with lane-wise integer and `f32`
//! operations ([`Lanes`]). Operations blocks still need are added here,
//! each with the argument for why it keeps the above true.

mod block;
#[cfg(target_arch = "x86_64")]
mod memory;
mod x64;

pub use block::{
    Arena, Block, BlockId, DISPATCH_ENTRIES, Error, Label, LaneShiftKind, Lanes, Layout, LinkId,
    Op, Region, TEMPS, Temp, VECTORS, Vector, Width,
};
