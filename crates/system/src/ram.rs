//! EE main RAM, with writes counted per code page for the recompiler.

use ps2_ee::CODE_PAGE_SIZE;

use crate::{bus::RAM_SIZE, memory::Memory};

/// Code pages in main RAM.
pub(crate) const RAM_PAGES: usize = RAM_SIZE / CODE_PAGE_SIZE;

/// The 32 MiB of EE main RAM.
///
/// Every write is counted against its code page, so code compiled from a
/// page can tell when it changed (see [`ps2_ee::Bus::code_page`]). The one
/// uncounted way in is [`Ram::uncounted`], for compiled code.
#[derive(Clone)]
pub struct Ram {
    memory: Memory<RAM_SIZE>,
    /// Writes per code page (wrapping).
    writes: Box<[u32; RAM_PAGES]>,
}

impl Default for Ram {
    fn default() -> Self {
        Self::new()
    }
}

impl Ram {
    /// Zero-filled RAM.
    pub fn new() -> Self {
        Self { memory: Memory::new(), writes: Box::new([0; RAM_PAGES]) }
    }

    /// Raw contents.
    pub fn as_slice(&self) -> &[u8; RAM_SIZE] {
        self.memory.as_slice()
    }

    /// Mutable raw contents (counts a write to every page).
    pub fn as_mut_slice(&mut self) -> &mut [u8; RAM_SIZE] {
        for writes in self.writes.iter_mut() {
            *writes = writes.wrapping_add(1);
        }
        self.memory.as_mut_slice()
    }

    /// Reads `N` bytes at `offset` (masked). `offset` must be `N`-aligned.
    #[inline]
    pub fn read<const N: usize>(&self, offset: u32) -> [u8; N] {
        self.memory.read(offset)
    }

    /// Writes `N` bytes at `offset` (masked). `offset` must be `N`-aligned.
    #[inline]
    pub fn write<const N: usize>(&mut self, offset: u32, bytes: [u8; N]) {
        self.memory.write(offset, bytes);
        let page = &mut self.writes[(offset as usize & (RAM_SIZE - 1)) / CODE_PAGE_SIZE];
        *page = page.wrapping_add(1);
    }

    /// Writes to code page `page` so far (wrapping).
    #[inline]
    pub(crate) fn writes(&self, page: usize) -> u32 {
        self.writes[page]
    }

    /// The contents, for compiled EE code; its writes are not counted.
    #[inline]
    pub(crate) fn uncounted(&mut self) -> &mut [u8] {
        self.memory.as_mut_slice()
    }
}

impl std::fmt::Debug for Ram {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Ram").finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_are_counted_per_page() {
        let mut ram = Ram::new();
        ram.write(0x1000, [1u8; 4]);
        ram.write(0x1ffc + RAM_SIZE as u32, [2u8; 4]);
        assert_eq!((ram.writes(0), ram.writes(1), ram.writes(2)), (0, 2, 0));
        ram.uncounted()[0x2000] = 3;
        assert_eq!(ram.writes(2), 0, "compiled code's own writes");
        ram.as_mut_slice()[0] = 4;
        assert_eq!((ram.writes(0), ram.writes(RAM_PAGES - 1)), (1, 1));
        assert_eq!(ram.read::<1>(0x2000), [3]);
    }
}
