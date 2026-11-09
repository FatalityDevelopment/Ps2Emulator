//! Vector units (VU0, VU1) and their interfaces (VIF0, VIF1).
//!
//! - [`VuMemory`]: each unit's micro (program) memory and data memory.
//! - [`Vif`]: the VIF command processor that DMA or FIFO stores feed: it
//!   unpacks vertex data into VU data memory, uploads microprograms and
//!   (VIF1) forwards `DIRECT` data to the GIF as PATH2.
//!
//! The VU micro-mode interpreter is not implemented yet: microprogram
//! starts are reported as [`VifOutput::Microprogram`] and otherwise
//! complete at once.

mod memory;
mod vif;

pub use memory::VuMemory;
pub use vif::{Vif, VifOutput, reg as vif_reg};
