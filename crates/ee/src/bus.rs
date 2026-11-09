//! Interface between the EE core and the system bus.

use ps2_vu::{Vu, Vu1Request, VuMemory};

/// Physical memory/MMIO interface seen by the EE.
///
/// All addresses are *physical*: virtual-to-physical translation and the
/// scratchpad are handled inside the core. Accesses are always naturally
/// aligned; the core raises address-error exceptions before reaching the bus.
pub trait Bus {
    /// Reads a byte.
    fn read8(&mut self, addr: u32) -> u8;
    /// Reads a halfword.
    fn read16(&mut self, addr: u32) -> u16;
    /// Reads a word.
    fn read32(&mut self, addr: u32) -> u32;
    /// Reads a doubleword.
    fn read64(&mut self, addr: u32) -> u64;
    /// Reads a quadword.
    fn read128(&mut self, addr: u32) -> u128;

    /// Writes a byte.
    fn write8(&mut self, addr: u32, value: u8);
    /// Writes a halfword.
    fn write16(&mut self, addr: u32, value: u16);
    /// Writes a word.
    fn write32(&mut self, addr: u32, value: u32);
    /// Writes a doubleword.
    fn write64(&mut self, addr: u32, value: u64);
    /// Writes a quadword.
    fn write128(&mut self, addr: u32, value: u128);

    /// VU0 and its memory, for COP2 (macro mode). Without one, COP2
    /// instructions stop the core as unimplemented.
    fn vu0(&mut self) -> Option<(&mut Vu, &mut VuMemory)> {
        None
    }

    /// A COP2 control write asked VU1 to start or reset.
    fn vu1_request(&mut self, _request: Vu1Request) {}
}
