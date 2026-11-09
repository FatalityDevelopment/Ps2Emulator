//! I/O processor (IOP) core.
//!
//! The IOP is a MIPS R3000A (MIPS I) running at 36.864 MHz, one eighth of
//! the EE clock. It runs the IOP kernel and drivers for SPU2, CDVD, pads,
//! memory cards and USB, and talks to the EE through the SIF.
//!
//! Notable differences from the EE:
//! - 32-bit registers, no 64-bit/128-bit operations, no branch-likely;
//! - **load delay slots**: a loaded value is not visible to the very next
//!   instruction;
//! - a 3-level kernel/interrupt-enable stack in `Status`, popped by `RFE`;
//! - cache isolation (`Status.IsC`) turns stores into no-ops.

mod bus;
mod cop0;
mod cpu;
mod exception;
mod interpreter;

pub use bus::Bus;
pub use cop0::{Cop0, reg as cop0_reg};
pub use cpu::Iop;
pub use exception::Exception;
