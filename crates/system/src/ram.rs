//! EE main RAM, reporting writes to the lines compiled code came from.

use ps2_ee::{CODE_LINE_SIZE, CODE_PAGE_SIZE};

use crate::{bus::RAM_SIZE, memory::Memory};

/// Code pages in main RAM.
pub(crate) const RAM_PAGES: usize = RAM_SIZE / CODE_PAGE_SIZE;
/// Code lines in main RAM.
const RAM_LINES: usize = RAM_SIZE / CODE_LINE_SIZE;

/// The 32 MiB of EE main RAM.
///
/// Lines the recompiler built code from are *watched*
/// ([`ps2_ee::Bus::watch_code_line`]): the first write to one afterwards
/// reports the line (once) and stops watching it, so the recompiler can
/// check its code before running any of it again. The one unwatched way in
/// is [`Ram::untracked`], for compiled code, which never writes those
/// lines.
#[derive(Clone)]
pub struct Ram {
    memory: Memory<RAM_SIZE>,
    /// Lines whose next write is reported, one bit each.
    watched: Box<[u64; RAM_LINES / 64]>,
    /// Watched lines written since they were last taken.
    written: Vec<usize>,
}

impl Default for Ram {
    fn default() -> Self {
        Self::new()
    }
}

/// The contents. Which lines compiled code came from belongs to the
/// recompiler, which starts over after a load: nothing is watched.
impl ps2_state::State for Ram {
    fn save(&self, w: &mut ps2_state::Writer) {
        self.memory.save(w);
    }

    fn load(&mut self, r: &mut ps2_state::Reader<'_>) -> Result<(), ps2_state::Error> {
        self.memory.load(r)?;
        self.watched.fill(0);
        self.written.clear();
        Ok(())
    }
}

impl Ram {
    /// Zero-filled RAM.
    pub fn new() -> Self {
        Self { memory: Memory::new(), watched: Box::new([0; RAM_LINES / 64]), written: Vec::new() }
    }

    /// Raw contents.
    pub fn as_slice(&self) -> &[u8; RAM_SIZE] {
        self.memory.as_slice()
    }

    /// Mutable raw contents (reports every watched line as written).
    pub fn as_mut_slice(&mut self) -> &mut [u8; RAM_SIZE] {
        for line in 0..RAM_LINES {
            self.wrote(line);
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
        // An aligned access of at most 16 bytes stays inside one line.
        self.wrote((offset as usize & (RAM_SIZE - 1)) / CODE_LINE_SIZE);
    }

    /// Notes a write to code line `line`.
    #[inline]
    fn wrote(&mut self, line: usize) {
        let (word, bit) = (&mut self.watched[line / 64], 1 << (line % 64));
        if *word & bit != 0 {
            *word &= !bit;
            self.written.push(line);
        }
    }

    /// Reports the next write to code line `line`.
    pub(crate) fn watch(&mut self, line: usize) {
        self.watched[line / 64] |= 1 << (line % 64);
    }

    /// A watched line written since it was watched, if any; it is no
    /// longer watched.
    #[inline]
    pub(crate) fn take_written(&mut self) -> Option<usize> {
        self.written.pop()
    }

    /// The contents, for compiled EE code; its writes are not reported.
    #[inline]
    pub(crate) fn untracked(&mut self) -> &mut [u8] {
        self.memory.as_mut_slice()
    }
}

impl std::fmt::Debug for Ram {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Ram").field("written", &self.written).finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_to_watched_lines_are_reported_once() {
        let line = CODE_LINE_SIZE as u32;
        let mut ram = Ram::new();
        ram.write(line, [1u8; 4]);
        assert_eq!(ram.take_written(), None, "line 1 is not watched");
        ram.watch(1);
        ram.watch(2);
        ram.write(2 * line - 4 + RAM_SIZE as u32, [2u8; 4]);
        ram.write(line, [3u8; 4]);
        assert_eq!((ram.take_written(), ram.take_written()), (Some(1), None), "once");
        ram.untracked()[2 * line as usize] = 3;
        assert_eq!(ram.take_written(), None, "compiled code's own writes");
        ram.watch(RAM_LINES - 1);
        ram.as_mut_slice()[0] = 4;
        let mut written = [ram.take_written(), ram.take_written(), ram.take_written()];
        written.sort();
        assert_eq!(written, [None, Some(2), Some(RAM_LINES - 1)]);
        assert_eq!(ram.read::<1>(2 * line), [3]);
    }
}
