//! Static analysis over PS2 memory images, for debuggers
//! (`docs/codedesigner-analysis.md`, stage 3).
//!
//! - [`usage`] classifies one R5900 instruction word: which GPRs it reads
//!   and writes, and how it changes control flow.
//! - [`CodeIndex`] indexes a region of memory (EE main RAM, IOP RAM) in
//!   one pass: every call, jump, branch, address built in a register
//!   (`lui` + `addiu`/`ori`), load, store and data pointer to an address;
//!   switch, pointer and float tables; and function boundaries.
//!
//! Everything here works on plain byte slices (a snapshot of memory), so
//! it runs on any thread while the game keeps running, and is tested on
//! fixed images. It knows nothing about the emulator or any protocol.

pub mod address;
mod index;
pub mod usage;

pub use index::{CodeIndex, Cpu, Function, Ref, RefKind, Table, TableKind};
