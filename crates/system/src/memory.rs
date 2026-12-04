//! Byte-addressable RAM/ROM storage.

/// A fixed-size, little-endian memory block of `SIZE` bytes.
///
/// `SIZE` is a compile-time power of two: addresses are masked with a
/// constant, which mirrors the block and lets the compiler drop bounds
/// checks on the hot access path.
#[derive(Clone)]
pub struct Memory<const SIZE: usize> {
    data: Box<[u8; SIZE]>,
}

impl<const SIZE: usize> Default for Memory<SIZE> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const SIZE: usize> ps2_state::State for Memory<SIZE> {
    fn save(&self, w: &mut ps2_state::Writer) {
        w.bytes(self.data.as_slice());
    }

    fn load(&mut self, r: &mut ps2_state::Reader<'_>) -> Result<(), ps2_state::Error> {
        self.data.copy_from_slice(r.bytes(SIZE)?);
        Ok(())
    }
}

impl<const SIZE: usize> Memory<SIZE> {
    const MASK: usize = {
        assert!(SIZE.is_power_of_two(), "memory size must be a power of two");
        SIZE - 1
    };

    /// Creates a zero-filled block.
    pub fn new() -> Self {
        let data = vec![0u8; SIZE].into_boxed_slice().try_into().expect("length is SIZE");
        Self { data }
    }

    /// Creates a block from `bytes`, which must be exactly `SIZE` long.
    pub fn from_bytes(bytes: Vec<u8>) -> Option<Self> {
        bytes.into_boxed_slice().try_into().ok().map(|data| Self { data })
    }

    /// Raw contents.
    pub fn as_slice(&self) -> &[u8; SIZE] {
        &self.data
    }

    /// Mutable raw contents.
    pub fn as_mut_slice(&mut self) -> &mut [u8; SIZE] {
        &mut self.data
    }

    /// Reads `N` bytes at `offset` (masked). `offset` must be `N`-aligned.
    #[inline]
    pub fn read<const N: usize>(&self, offset: u32) -> [u8; N] {
        let start = offset as usize & Self::MASK & !(N - 1);
        self.data[start..start + N].try_into().expect("aligned access stays in bounds")
    }

    /// Writes `N` bytes at `offset` (masked). `offset` must be `N`-aligned.
    #[inline]
    pub fn write<const N: usize>(&mut self, offset: u32, bytes: [u8; N]) {
        let start = offset as usize & Self::MASK & !(N - 1);
        self.data[start..start + N].copy_from_slice(&bytes);
    }
}

impl<const SIZE: usize> std::fmt::Debug for Memory<SIZE> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Memory").field("size", &SIZE).finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_back_little_endian_and_mirrors() {
        let mut memory = Memory::<16>::new();
        memory.write(4, 0x1122_3344u32.to_le_bytes());
        assert_eq!(memory.read::<1>(4), [0x44]);
        assert_eq!(u32::from_le_bytes(memory.read(20)), 0x1122_3344);
    }

    #[test]
    fn from_bytes_requires_exact_size() {
        assert!(Memory::<16>::from_bytes(vec![0; 8]).is_none());
        assert!(Memory::<16>::from_bytes(vec![0; 16]).is_some());
    }
}
