//! Top-level machine: owns every component and drives execution.

use ps2_ee::{Ee, EeError, cop0_reg};

use crate::{
    bios::Bios,
    bus::{RAM_SIZE, SystemBus},
    elf::{Elf, ElfError},
};

/// Kernel mode, COP0/1/2 usable, normal exception vectors, interrupts off.
const STATUS_BARE_METAL: u32 = 0x7000_0000;
/// Stack pointer register.
const SP: usize = 29;

/// A PlayStation 2.
#[derive(Debug)]
pub struct System {
    /// Emotion Engine.
    pub ee: Ee,
    /// EE physical bus and the devices on it.
    pub bus: SystemBus,
}

impl System {
    /// Powers on a console with `bios`; execution starts at the reset vector.
    pub fn new(bios: Bios) -> Self {
        Self { ee: Ee::new(), bus: SystemBus::new(bios) }
    }

    /// Executes one EE instruction.
    #[inline]
    pub fn step(&mut self) -> Result<(), EeError> {
        self.ee.set_int0(self.bus.intc.pending());
        self.ee.step(&mut self.bus)
    }

    /// Executes up to `count` EE instructions, stopping at the first error.
    pub fn run(&mut self, count: u64) -> Result<(), EeError> {
        for _ in 0..count {
            self.step()?;
        }
        Ok(())
    }

    /// Loads an executable into main RAM and jumps to its entry point.
    ///
    /// This is a *bare-metal* start: the BIOS kernel is not set up, so
    /// programs relying on syscalls need a booted BIOS first. The stack
    /// pointer is set to the top of RAM.
    pub fn load_elf(&mut self, file: &[u8]) -> Result<u32, ElfError> {
        let elf = Elf::parse(file)?;
        for segment in &elf.segments {
            let start = (segment.vaddr & 0x1fff_ffff) as usize;
            let end = start + segment.mem_size.max(segment.data.len() as u32) as usize;
            let ram = self.bus.ram.as_mut_slice();
            if end > RAM_SIZE {
                return Err(ElfError::SegmentOutOfRange {
                    vaddr: segment.vaddr,
                    size: segment.mem_size,
                });
            }
            ram[start..start + segment.data.len()].copy_from_slice(segment.data);
            ram[start + segment.data.len()..end].fill(0);
        }
        self.ee.cop0_mut().write(cop0_reg::STATUS, STATUS_BARE_METAL);
        self.ee.set_gpr(SP, (RAM_SIZE - 16) as u128);
        self.ee.set_pc(elf.entry);
        Ok(elf.entry)
    }
}
