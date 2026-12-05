//! The PS2 machine: memory map, BIOS, devices and the component wiring
//! that drives the [`ps2_ee::Ee`] core.

pub mod bios;
pub mod bus;
mod cdvd_dma;
mod counter;
mod dev9_dma;
pub mod dmac;
pub mod dve;
mod ee_dma;
pub mod elf;
mod fast_boot;
pub mod gif;
mod gif_dma;
pub mod graphics;
pub mod intc;
pub mod iop_access;
pub mod iop_bus;
pub mod iop_console;
pub mod iop_debug;
pub mod iop_dma;
pub mod iop_intc;
pub mod iop_timers;
mod ipu_dma;
pub mod mch;
pub mod memory;
mod mfifo;
pub mod observe;
pub mod ram;
pub mod scheduler;
pub mod sif;
pub mod sif_dma;
pub mod sio;
mod sio2_dma;
mod spr_dma;
mod spu2_dma;
pub mod ssbus;
pub mod state;
mod system;
pub mod timers;
pub mod unhandled;
mod vif_dma;

pub use bios::{BIOS_SIZE, Bios, BiosError};
pub use ps2_cdvd::DateTime;

/// Fixed MechaCon clock start for deterministic tests (2026-01-01 00:00:00).
pub const DEFAULT_RTC: DateTime =
    DateTime { year: 26, month: 1, day: 1, hour: 0, minute: 0, second: 0 };
pub use bus::SystemBus;
pub use elf::{Elf, ElfError};
pub use observe::AccessObserver;
pub use system::{EE_CYCLES_PER_IOP_CYCLE, System};
