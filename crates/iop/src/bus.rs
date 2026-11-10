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

    /// Called when the core executes a `J` into an IRX import stub: a `J`
    /// whose delay slot is `addiu $zero, $zero, index`, which is how
    /// loadcore links a module's imports. `stub` is the physical address of
    /// the `J` and `gpr` the registers the callee will see (`a0..a3` hold
    /// the arguments).
    ///
    /// This is a host-side observation point (console capture, tracing):
    /// implementations must not change guest state. The default does
    /// nothing.
    #[inline]
    fn import_call(&mut self, stub: u32, index: u16, gpr: &[u32; 32]) {
        let _ = (stub, index, gpr);
    }
}
