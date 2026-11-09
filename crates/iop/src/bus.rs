//! Interface between the IOP core and the IOP bus.

/// Physical memory/MMIO interface seen by the IOP.
///
/// Addresses are physical and naturally aligned; the core masks segments
/// and raises address errors itself.
pub trait Bus {
    /// Reads a byte.
    fn read8(&mut self, addr: u32) -> u8;
    /// Reads a halfword.
    fn read16(&mut self, addr: u32) -> u16;
    /// Reads a word.
    fn read32(&mut self, addr: u32) -> u32;
    /// Writes a byte.
    fn write8(&mut self, addr: u32, value: u8);
    /// Writes a halfword.
    fn write16(&mut self, addr: u32, value: u16);
    /// Writes a word.
    fn write32(&mut self, addr: u32, value: u32);
}
