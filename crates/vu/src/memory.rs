//! VU micro and data memories.

/// One vector unit's memories: VU0 has 4 KiB of each, VU1 16 KiB.
#[derive(Clone)]
pub struct VuMemory {
    /// Micro (program) memory: 64-bit instruction pairs.
    pub micro: Box<[u8]>,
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
        Self { micro: vec![0; size].into_boxed_slice(), data: vec![0; size].into_boxed_slice() }
    }

    /// Data memory size in quadwords.
    pub fn data_qwords(&self) -> usize {
        self.data.len() / 16
    }

    /// Reads data quadword `index` (wrapping) as four words.
    pub fn read_qword(&self, index: usize) -> [u32; 4] {
        let base = (index % self.data_qwords()) * 16;
        std::array::from_fn(|k| {
            let bytes = &self.data[base + 4 * k..base + 4 * k + 4];
            u32::from_le_bytes(bytes.try_into().expect("4 bytes"))
        })
    }

    /// Writes data quadword `index` (wrapping) from four words.
    pub fn write_qword(&mut self, index: usize, words: [u32; 4]) {
        let base = (index % self.data_qwords()) * 16;
        for (k, word) in words.iter().enumerate() {
            self.data[base + 4 * k..base + 4 * k + 4].copy_from_slice(&word.to_le_bytes());
        }
    }

    /// Writes one word of micro memory at byte address `addr` (wrapping).
    pub fn write_micro_word(&mut self, addr: usize, word: u32) {
        let addr = addr & (self.micro.len() - 1) & !3;
        self.micro[addr..addr + 4].copy_from_slice(&word.to_le_bytes());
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
        vu1.write_micro_word(16 * 1024 + 8, 0xdead_beef);
        assert_eq!(&vu1.micro[8..12], &0xdead_beefu32.to_le_bytes());
        assert_eq!(VuMemory::vu0().data_qwords(), 256);
    }
}
