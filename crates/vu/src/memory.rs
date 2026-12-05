//! VU micro and data memories, and [`VuWrites`]: what a VIF writes to
//! them through.

/// Where a VIF's writes to its VU's memories go: the memories themselves,
/// or (VIF1 with VU1 on a thread of its own) a queue of writes applied
/// there in order. A VIF only writes VU memory; the fields an unpack
/// leaves alone (write mask 3) are left out of the write instead of read
/// and written back.
pub trait VuWrites {
    /// Data memory size in quadwords (a power of two).
    fn data_qwords(&self) -> usize;

    /// Micro memory size in bytes (a power of two).
    fn micro_bytes(&self) -> usize;

    /// Writes the fields of data quadword `index` (wrapping) whose bits
    /// are set in `fields` (bit k: field k, x first) from `words`.
    fn write_fields(&mut self, index: usize, words: [u32; 4], fields: u8);

    /// Writes one word of micro memory at byte address `addr` (wrapping).
    fn write_micro_word(&mut self, addr: usize, word: u32);

    /// Data quadword `index`, wrapped.
    #[inline]
    fn wrap_qword(&self, index: usize) -> usize {
        index & (self.data_qwords() - 1)
    }
}

impl VuWrites for VuMemory {
    fn data_qwords(&self) -> usize {
        VuMemory::data_qwords(self)
    }

    fn micro_bytes(&self) -> usize {
        self.micro.len()
    }

    #[inline]
    fn write_fields(&mut self, index: usize, words: [u32; 4], fields: u8) {
        if fields == 0xf {
            self.write_qword(index, words);
        } else {
            let mut qword = self.read_qword(index);
            for (k, word) in qword.iter_mut().enumerate() {
                if fields & (1 << k) != 0 {
                    *word = words[k];
                }
            }
            self.write_qword(index, qword);
        }
    }

    fn write_micro_word(&mut self, addr: usize, word: u32) {
        VuMemory::write_micro_word(self, addr, word);
    }
}

/// One vector unit's memories: VU0 has 4 KiB of each, VU1 16 KiB.
#[derive(Clone)]
pub struct VuMemory {
    /// Micro (program) memory: 64-bit instruction pairs. Private so every
    /// write moves `micro_generation`.
    micro: Box<[u8]>,
    /// Counts the times micro memory was opened for writing, so decoded
    /// programs know when to check their words again.
    micro_generation: u64,
    /// Data memory: 128-bit quadwords.
    pub data: Box<[u8]>,
}

impl std::fmt::Debug for VuMemory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VuMemory")
            .field("micro", &self.micro.len())
            .field("data", &self.data.len())
            .finish()
    }
}

/// Both memories; a load moves the micro generation, as a write would.
impl ps2_state::State for VuMemory {
    fn save(&self, w: &mut ps2_state::Writer) {
        w.length(self.micro.len());
        w.bytes(&self.micro);
        w.length(self.data.len());
        w.bytes(&self.data);
    }

    fn load(&mut self, r: &mut ps2_state::Reader<'_>) -> Result<(), ps2_state::Error> {
        for memory in [&mut self.micro, &mut self.data] {
            let len = r.length()?;
            if len != memory.len() {
                return Err(ps2_state::Error::invalid(format!(
                    "a VU memory of {len} bytes, {} here",
                    memory.len()
                )));
            }
            memory.copy_from_slice(r.bytes(len)?);
        }
        self.micro_generation += 1;
        Ok(())
    }
}

impl VuMemory {
    /// VU0: 4 KiB micro memory, 4 KiB data memory.
    pub fn vu0() -> Self {
        Self::with_size(4 * 1024)
    }

    /// VU1: 16 KiB micro memory, 16 KiB data memory.
    pub fn vu1() -> Self {
        Self::with_size(16 * 1024)
    }

    fn with_size(size: usize) -> Self {
        Self {
            micro: vec![0; size].into_boxed_slice(),
            micro_generation: 0,
            data: vec![0; size].into_boxed_slice(),
        }
    }

    /// Micro memory, for reading.
    pub fn micro(&self) -> &[u8] {
        &self.micro
    }

    /// Micro memory, for writing (moves [`Self::micro_generation`]).
    pub fn micro_mut(&mut self) -> &mut [u8] {
        self.micro_generation += 1;
        &mut self.micro
    }

    /// Changes whenever micro memory may have been written: decoded
    /// instructions from an older generation must be checked against
    /// memory before they are used again.
    pub fn micro_generation(&self) -> u64 {
        self.micro_generation
    }

    /// Instruction pair `pair` (wrapping) as `(lower, upper)` words.
    pub fn micro_pair(&self, pair: usize) -> (u32, u32) {
        let base = (pair * 8) & (self.micro.len() - 1);
        let word =
            |at: usize| u32::from_le_bytes(self.micro[at..at + 4].try_into().expect("4 bytes"));
        (word(base), word(base + 4))
    }

    /// Data memory size in quadwords.
    pub fn data_qwords(&self) -> usize {
        self.data.len() / 16
    }

    /// Data quadword `index`, wrapped: the size is a power of two, so a
    /// mask does (VIF unpacking computes one per vector).
    #[inline]
    pub fn wrap_qword(&self, index: usize) -> usize {
        debug_assert!(self.data_qwords().is_power_of_two());
        index & (self.data_qwords() - 1)
    }

    /// Reads data quadword `index` (wrapping) as four words.
    #[inline]
    pub fn read_qword(&self, index: usize) -> [u32; 4] {
        let base = self.wrap_qword(index) * 16;
        let bytes: &[u8; 16] = self.data[base..base + 16].try_into().expect("16 bytes");
        std::array::from_fn(|k| u32::from_le_bytes(bytes[4 * k..4 * k + 4].try_into().expect("4")))
    }

    /// Writes data quadword `index` (wrapping) from four words.
    #[inline]
    pub fn write_qword(&mut self, index: usize, words: [u32; 4]) {
        let base = self.wrap_qword(index) * 16;
        let bytes: &mut [u8; 16] = (&mut self.data[base..base + 16]).try_into().expect("16 bytes");
        for (k, word) in words.iter().enumerate() {
            bytes[4 * k..4 * k + 4].copy_from_slice(&word.to_le_bytes());
        }
    }

    /// Writes one word of micro memory at byte address `addr` (wrapping).
    pub fn write_micro_word(&mut self, addr: usize, word: u32) {
        let addr = addr & (self.micro.len() - 1) & !3;
        self.micro_mut()[addr..addr + 4].copy_from_slice(&word.to_le_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_and_wrapping() {
        let mut vu1 = VuMemory::vu1();
        assert_eq!((vu1.micro.len(), vu1.data_qwords()), (16 * 1024, 1024));
        vu1.write_qword(1024 + 3, [1, 2, 3, 4]);
        assert_eq!(vu1.read_qword(3), [1, 2, 3, 4]);
        let generation = vu1.micro_generation();
        vu1.write_micro_word(16 * 1024 + 8, 0xdead_beef);
        assert_eq!(&vu1.micro()[8..12], &0xdead_beefu32.to_le_bytes());
        assert_eq!(vu1.micro_pair(1 + 16 * 1024 / 8), (0xdead_beef, 0));
        assert_ne!(vu1.micro_generation(), generation, "writes move the generation");
        assert_eq!(VuMemory::vu0().data_qwords(), 256);
    }
}
