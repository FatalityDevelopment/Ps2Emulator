//! The PS2 machine: memory map, BIOS, devices and the component wiring
//! that drives the [`ps2_ee::Ee`] core.

pub mod bios;
pub mod bus;
mod counter;
pub mod dmac;
pub mod elf;
pub mod intc;
pub mod iop_bus;
pub mod iop_dma;
pub mod iop_intc;
pub mod iop_timers;
pub mod mch;
pub mod memory;
pub mod scheduler;
pub mod sif;
pub mod sif_dma;
mod system;
pub mod timers;
pub mod unhandled;

pub use bios::{BIOS_SIZE, Bios, BiosError};
pub use bus::SystemBus;
pub use elf::{Elf, ElfError};
pub use system::{EE_CYCLES_PER_IOP_CYCLE, System};
