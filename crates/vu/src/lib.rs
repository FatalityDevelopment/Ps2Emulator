//! Vector units (VU0, VU1) and their interfaces (VIF0, VIF1).
//!
//! - [`VuMemory`]: each unit's micro (program) memory and data memory.
//! - [`Vif`]: the VIF command processor that DMA or FIFO stores feed: it
//!   unpacks vertex data into VU data memory, uploads microprograms and
//!   (VIF1) forwards `DIRECT` data to the GIF as PATH2.
//!
//! - [`Vu`]: the micro-mode interpreter that runs microprograms (see
//!   [`micro`](crate::Vu) for pair semantics and what is not modelled).

mod float;
mod memory;
mod micro;
mod vif;

pub use memory::{VuMemory, VuWrites};
pub use micro::{MICRO_BUDGET, Vu, Vu1Request, VuOutput, control};
pub use vif::{Vif, VifOutput, reg as vif_reg};
