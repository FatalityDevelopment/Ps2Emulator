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

    /// Main RAM, which compiled code reads and writes directly: physical
    /// addresses `0..len`, `len` a power of two of at most 32 MiB. `None`
    /// (the default) keeps the EE on the interpreter.
    ///
    /// Writes through this slice are not reported to
    /// [`Bus::take_written_code_line`]; compiled code never makes them to
    /// a line it was built from.
    fn ram(&mut self) -> Option<&mut [u8]> {
        None
    }

    /// The code page (of [`crate::CODE_PAGE_SIZE`] bytes) holding physical
    /// `addr`, if code there may be compiled: only memory without read side
    /// effects (RAM, ROM) may say so. RAM pages must be numbered
    /// `addr / CODE_PAGE_SIZE`; other pages any number above them, and
    /// they must never change.
    fn code_page(&self, _addr: u32) -> Option<usize> {
        None
    }

    /// Reports the next write to RAM code line `line` (the
    /// [`crate::CODE_LINE_SIZE`] bytes from `line * CODE_LINE_SIZE`)
    /// through [`Bus::take_written_code_line`]: every write other than
    /// through [`Bus::ram`] (stores, DMA, the host) counts. Lines outside
    /// RAM are never written and need no watching.
    fn watch_code_line(&mut self, _line: usize) {}

    /// A watched code line written since it was watched, if any; it is no
    /// longer watched. Each such write is reported exactly once.
    fn take_written_code_line(&mut self) -> Option<usize> {
        None
    }
}
