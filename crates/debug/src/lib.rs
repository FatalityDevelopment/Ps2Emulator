//! Debugger engine for the emulator: what a remote debugger (Code
//! Designer, an MCP server, scripts) controls, independent of any wire
//! protocol (see `docs/codedesigner-analysis.md`).
//!
//! - [`Debugger`] runs the system on a client's behalf: pause, resume,
//!   step into/over/out, run to, frame advance, breakpoints with
//!   conditions, hit counts and log actions, and watchpoints on loads
//!   and stores, for the EE and the IOP. With nothing armed it runs at full speed
//!   ([`ps2_system::System::run`]); only armed points make it interpret.
//! - [`space`] reads and writes memory by [`AddressSpace`], explicitly,
//!   without side effects on reads.
//! - [`registers`] captures and edits the EE, VU0 and IOP register files.
//! - [`symbols`] names addresses: ELF symbol tables and labels clients
//!   push, for disassembly and lookups.
//! - [`Event`]s tell clients what happened, in order, through an
//!   [`EventQueue`].
//!
//! Nothing here is used unless a frontend creates a [`Debugger`]: the
//! emulator's normal run path does not depend on this crate.

mod breakpoint;
mod debugger;
mod event;
mod expr;
mod iop_owner;
pub mod os;
pub mod patch;
pub mod registers;
mod rule;
pub mod space;
pub mod symbols;
pub mod syscalls;
pub mod trace;
mod watch;

pub use breakpoint::{
    Action, Breakpoint, BreakpointSpec, Compare, Condition, Operand, PointId, Processor,
};
pub use debugger::{DebugError, Debugger};
pub use event::{Event, EventQueue, Numbered, StopReason};
pub use registers::{EeRegisters, IopRegisters, NoSuchRegister, Register};
pub use rule::Rule;
pub use space::{AddressSpace, MemoryError};
pub use symbols::{Symbol, SymbolKind, SymbolMap};
pub use trace::{AccessRange, Counts, Coverage, Record, Trace, TraceId, TraceSpec, TracedModule};
pub use watch::{AccessKind, WatchHit, WatchSpec, Watchpoint};

/// Identifies a client of the debugger, so its breakpoints and watchpoints
/// can be told apart and removed when it leaves.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ClientId(pub u32);
