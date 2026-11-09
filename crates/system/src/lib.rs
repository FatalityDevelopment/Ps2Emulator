//! The PS2 machine: memory map, BIOS, devices and the component wiring
//! that drives the [`ps2_ee::Ee`] core.

pub mod bios;
pub mod bus;
pub mod elf;
pub mod intc;
pub mod mch;
pub mod memory;
mod system;

pub use bios::{BIOS_SIZE, Bios, BiosError};
pub use bus::SystemBus;
pub use elf::{Elf, ElfError};
pub use system::System;
