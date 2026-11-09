//! BIOS ROM image and its ROMDIR file table.

use std::fmt;

/// Size of the PS2 boot ROM (ROM0).
pub const BIOS_SIZE: usize = 4 * 1024 * 1024;

/// Errors loading a BIOS image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BiosError {
    /// The image is not exactly [`BIOS_SIZE`] bytes.
    InvalidSize(usize),
}

impl fmt::Display for BiosError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidSize(size) => {
                write!(f, "BIOS image is {size} bytes, expected {BIOS_SIZE}")
            }
        }
    }
}

impl std::error::Error for BiosError {}

/// A validated 4 MiB BIOS image.
#[derive(Clone)]
pub struct Bios {
    image: Vec<u8>,
}

/// One entry of the ROMDIR table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RomFile<'a> {
    /// File name (up to 10 characters).
    pub name: &'a str,
    /// Offset of the file data in the image.
    pub offset: usize,
    /// File size in bytes.
    pub size: usize,
}

impl Bios {
    /// Validates and wraps a BIOS dump.
    pub fn new(image: Vec<u8>) -> Result<Self, BiosError> {
        if image.len() != BIOS_SIZE {
            return Err(BiosError::InvalidSize(image.len()));
        }
        Ok(Self { image })
    }

    /// Raw image bytes.
    pub fn image(&self) -> &[u8] {
        &self.image
    }

    /// Consumes the BIOS, returning the raw image.
    pub fn into_image(self) -> Vec<u8> {
        self.image
    }

    /// Iterates over the ROMDIR file table, if one is present.
    ///
    /// ROMDIR starts with a `RESET` entry; each 16-byte entry holds a
    /// NUL-padded 10-byte name, a 2-byte extinfo size and a 4-byte file size.
    /// File data is laid out sequentially, each file aligned to 16 bytes.
    pub fn files(&self) -> impl Iterator<Item = RomFile<'_>> {
        const ENTRY: usize = 16;
        let table = find(&self.image, b"RESET\0\0\0\0\0").unwrap_or(self.image.len());
        let mut offset = 0;
        self.image[table..].chunks_exact(ENTRY).take_while(|entry| entry[0] != 0).map(
            move |entry| {
                let name_len = entry[..10].iter().position(|&b| b == 0).unwrap_or(10);
                let name = std::str::from_utf8(&entry[..name_len]).unwrap_or("?");
                let size = u32::from_le_bytes(entry[12..16].try_into().unwrap()) as usize;
                let file = RomFile { name, offset, size };
                offset += size.next_multiple_of(ENTRY);
                file
            },
        )
    }

    /// The `ROMVER` string, e.g. `0160EC20010704` (version, region, date).
    pub fn version(&self) -> Option<&str> {
        let file = self.files().find(|file| file.name == "ROMVER")?;
        let data = self.image.get(file.offset..file.offset + file.size)?;
        std::str::from_utf8(data).ok().map(|s| s.trim_end_matches(['\0', '\n']))
    }
}

impl fmt::Debug for Bios {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Bios").field("version", &self.version()).finish_non_exhaustive()
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|window| window == needle)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str, size: u32) -> [u8; 16] {
        let mut entry = [0u8; 16];
        entry[..name.len()].copy_from_slice(name.as_bytes());
        entry[12..].copy_from_slice(&size.to_le_bytes());
        entry
    }

    #[test]
    fn rejects_wrong_size() {
        assert_eq!(Bios::new(vec![0; 16]).unwrap_err(), BiosError::InvalidSize(16));
    }

    #[test]
    fn parses_romdir_and_version() {
        let mut image = vec![0u8; BIOS_SIZE];
        // RESET (0x100 bytes, contains the ROMDIR itself), ROMDIR, ROMVER.
        let romdir = 0x100;
        let entries = [entry("RESET", 0x100), entry("ROMDIR", 0x40), entry("ROMVER", 0x10)];
        for (n, e) in entries.iter().enumerate() {
            image[romdir + 16 * n..][..16].copy_from_slice(e);
        }
        image[0x140..0x150].copy_from_slice(b"0160EC20010704\n\0");
        let bios = Bios::new(image).unwrap();
        let names: Vec<_> = bios.files().map(|f| (f.name, f.offset)).collect();
        assert_eq!(names, [("RESET", 0), ("ROMDIR", 0x100), ("ROMVER", 0x140)]);
        assert_eq!(bios.version(), Some("0160EC20010704"));
    }
}
