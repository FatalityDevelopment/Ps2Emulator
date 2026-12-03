//! Static analysis over PS2 memory images, for debuggers
//! (`docs/codedesigner-analysis.md`, stages 3 to 6).
//!
//! - [`usage`] classifies one R5900 instruction word: which GPRs it reads
//!   and writes, and how it changes control flow.
//! - [`CodeIndex`] indexes a region of memory (EE main RAM, IOP RAM) in
//!   one pass: every call, jump, branch, address built in a register
//!   (`lui` + `addiu`/`ori`), load, store and data pointer to an address;
//!   switch, pointer and float tables; and function boundaries.
//! - [`hints`] runs a stretch of EE code on the interpreter and says what
//!   each instruction does with the values it sees (stage 4).
//! - [`scan`] narrows down where a value lives (first and next scans, as a
//!   cheat search does), [`pointers`] finds pointer chains to it, and
//!   [`scan::diff`] compares two copies of memory (stage 5).
//! - [`stack`] walks a thread's stack from its registers (stage 6).
//! - [`hardware`] maps the EE's device registers and their bitfields.
//!
//! The index works on plain byte slices (a snapshot of memory), so it
//! runs on any thread while the game keeps running; hints read memory
//! through a small trait. Both are tested on fixed images, and neither
//! knows anything about the emulator's devices or any protocol.

pub mod address;
pub mod hardware;
pub mod hints;
mod index;
pub mod pointers;
pub mod scan;
pub mod stack;
pub mod usage;

pub use index::{CodeIndex, Cpu, Function, Ref, RefKind, Table, TableKind};
