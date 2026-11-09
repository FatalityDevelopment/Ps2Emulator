//! Minimal ELF32 (little-endian MIPS) loader for PS2 executables.

use std::fmt;

/// Errors parsing or loading an ELF.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ElfError {
    /// Missing `\x7fELF` magic.
    NotElf,
    /// Valid ELF, but not a 32-bit little-endian MIPS executable.
    Unsupported(&'static str),
    /// A header or segment extends past the end of the file.
    Truncated,
    /// A segment does not fit in main RAM.
    SegmentOutOfRange {
        /// Segment virtual address.
        vaddr: u32,
        /// Segment size in memory.
        size: u32,
    },
}

impl fmt::Display for ElfError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotElf => write!(f, "not an ELF file"),
            Self::Unsupported(what) => write!(f, "unsupported ELF: {what}"),
            Self::Truncated => write!(f, "ELF file is truncated"),
            Self::SegmentOutOfRange { vaddr, size } => {
                write!(f, "segment {vaddr:#010x} (+{size:#x}) is outside main RAM")
            }
        }
    }
}

impl std::error::Error for ElfError {}

/// A loadable segment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Segment<'a> {
    /// Virtual load address.
    pub vaddr: u32,
    /// File contents (`p_filesz` bytes).
    pub data: &'a [u8],
    /// Size in memory; bytes past `data` are zero-filled.
    pub mem_size: u32,
}

/// A parsed executable.
#[derive(Debug, Clone)]
pub struct Elf<'a> {
    /// Entry point.
    pub entry: u32,
    /// `PT_LOAD` segments.
    pub segments: Vec<Segment<'a>>,
}

const EM_MIPS: u16 = 8;
const PT_LOAD: u32 = 1;

impl<'a> Elf<'a> {
    /// Parses `file`.
    pub fn parse(file: &'a [u8]) -> Result<Self, ElfError> {
        if file.get(..4) != Some(b"\x7fELF") {
            return Err(ElfError::NotElf);
        }
        let reader = Reader(file);
        if reader.u8(4)? != 1 {
            return Err(ElfError::Unsupported("not 32-bit"));
        }
        if reader.u8(5)? != 1 {
            return Err(ElfError::Unsupported("not little-endian"));
        }
        if reader.u16(18)? != EM_MIPS {
            return Err(ElfError::Unsupported("not MIPS"));
        }

        let entry = reader.u32(24)?;
        let (ph_offset, ph_size, ph_count) =
            (reader.u32(28)? as usize, reader.u16(42)? as usize, reader.u16(44)? as usize);

        let mut segments = Vec::new();
        for n in 0..ph_count {
            let header = ph_offset + n * ph_size;
            if reader.u32(header)? != PT_LOAD {
                continue;
            }
            let offset = reader.u32(header + 4)? as usize;
            let vaddr = reader.u32(header + 8)?;
            let file_size = reader.u32(header + 16)? as usize;
            let mem_size = reader.u32(header + 20)?;
            let data = file.get(offset..offset + file_size).ok_or(ElfError::Truncated)?;
            segments.push(Segment { vaddr, data, mem_size });
        }
        Ok(Self { entry, segments })
    }
}

struct Reader<'a>(&'a [u8]);

impl Reader<'_> {
    fn bytes<const N: usize>(&self, offset: usize) -> Result<[u8; N], ElfError> {
        let slice = self.0.get(offset..offset + N).ok_or(ElfError::Truncated)?;
        Ok(slice.try_into().expect("slice has N bytes"))
    }

    fn u8(&self, offset: usize) -> Result<u8, ElfError> {
        Ok(self.bytes::<1>(offset)?[0])
    }

    fn u16(&self, offset: usize) -> Result<u16, ElfError> {
        self.bytes(offset).map(u16::from_le_bytes)
    }

    fn u32(&self, offset: usize) -> Result<u32, ElfError> {
        self.bytes(offset).map(u32::from_le_bytes)
    }
}
