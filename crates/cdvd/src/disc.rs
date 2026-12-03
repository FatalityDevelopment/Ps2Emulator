//! Disc images.
//!
//! Discs are read a 2048-byte sector at a time through [`SectorSource`], so
//! multi-gigabyte DVD images are never loaded into memory. The disc type is
//! detected from the image size and its ISO 9660 `SYSTEM.CNF`; dual-layer
//! DVD images (both layers back to back, PTP) from the second layer's
//! volume descriptor.

use std::{
    fs::File,
    io::{self, Read, Seek, SeekFrom},
    path::Path,
};

/// User data bytes per sector (Mode 1 / DVD).
pub const SECTOR_SIZE: usize = 2048;
/// Sectors on the largest CD (80 minutes); anything bigger is a DVD.
const MAX_CD_SECTORS: u32 = 360_000;

/// Where sectors come from.
pub trait SectorSource: Send {
    /// Number of 2048-byte sectors.
    fn sector_count(&self) -> u32;
    /// Reads sector `lsn` into `out`.
    fn read_sector(&mut self, lsn: u32, out: &mut [u8; SECTOR_SIZE]) -> io::Result<()>;
}

/// An ISO image file (2048-byte sectors).
pub struct IsoFile {
    file: File,
    sectors: u32,
}

impl IsoFile {
    /// Opens `path`.
    pub fn open(path: &Path) -> io::Result<Self> {
        let file = File::open(path)?;
        let sectors = (file.metadata()?.len() / SECTOR_SIZE as u64) as u32;
        Ok(Self { file, sectors })
    }
}

impl SectorSource for IsoFile {
    fn sector_count(&self) -> u32 {
        self.sectors
    }

    fn read_sector(&mut self, lsn: u32, out: &mut [u8; SECTOR_SIZE]) -> io::Result<()> {
        self.file.seek(SeekFrom::Start(u64::from(lsn) * SECTOR_SIZE as u64))?;
        self.file.read_exact(out)
    }
}

/// An in-memory image (tests, small homebrew).
pub struct MemoryImage(pub Vec<u8>);

impl SectorSource for MemoryImage {
    fn sector_count(&self) -> u32 {
        (self.0.len() / SECTOR_SIZE) as u32
    }

    fn read_sector(&mut self, lsn: u32, out: &mut [u8; SECTOR_SIZE]) -> io::Result<()> {
        let start = lsn as usize * SECTOR_SIZE;
        let sector = self.0.get(start..start + SECTOR_SIZE).ok_or(io::ErrorKind::UnexpectedEof)?;
        out.copy_from_slice(sector);
        Ok(())
    }
}

/// Disc types as reported by the CDVD `TYPE` register.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum DiscType {
    /// PlayStation CD (boots through `BOOT`).
    Ps1Cd = 0x10,
    /// PlayStation 2 CD.
    Ps2Cd = 0x12,
    /// PlayStation 2 DVD.
    Ps2Dvd = 0x14,
    /// Not a PlayStation disc (no `SYSTEM.CNF`).
    Unknown = 0xff,
}

impl DiscType {
    /// Whether the disc is a DVD (2064-byte DVD reads, DVD TOC).
    pub fn is_dvd(self) -> bool {
        self == Self::Ps2Dvd
    }
}

/// A disc in the drive.
pub struct Disc {
    source: Box<dyn SectorSource>,
    kind: DiscType,
    boot_path: Option<String>,
    layer1_start: Option<u32>,
}

impl std::fmt::Debug for Disc {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Disc")
            .field("kind", &self.kind)
            .field("sectors", &self.sector_count())
            .field("boot_path", &self.boot_path)
            .field("layer1_start", &self.layer1_start)
            .finish()
    }
}

impl Disc {
    /// Opens an ISO image file.
    pub fn open_iso(path: &Path) -> io::Result<Self> {
        Ok(Self::new(Box::new(IsoFile::open(path)?)))
    }

    /// Wraps a sector source, detecting the disc type from its contents.
    pub fn new(mut source: Box<dyn SectorSource>) -> Self {
        let config = crate::iso9660::read_file(source.as_mut(), "SYSTEM.CNF")
            .and_then(|bytes| String::from_utf8(bytes).ok());
        let boot2 = config.as_deref().and_then(|text| config_value(text, "BOOT2"));
        let boot = config.as_deref().and_then(|text| config_value(text, "BOOT"));
        let kind = match (&boot2, &boot) {
            (Some(_), _) if source.sector_count() > MAX_CD_SECTORS => DiscType::Ps2Dvd,
            (Some(_), _) => DiscType::Ps2Cd,
            (None, Some(_)) => DiscType::Ps1Cd,
            (None, None) => DiscType::Unknown,
        };
        let layer1_start =
            if kind.is_dvd() { crate::iso9660::layer1_start(source.as_mut()) } else { None };
        Self { source, kind, boot_path: boot2.or(boot), layer1_start }
    }

    /// Detected disc type.
    pub fn kind(&self) -> DiscType {
        self.kind
    }

    /// The executable named by `SYSTEM.CNF` (`BOOT2`, or `BOOT` for PS1).
    pub fn boot_path(&self) -> Option<&str> {
        self.boot_path.as_deref()
    }

    /// The disc's serial ("SCUS-97275"), from the executable's name
    /// (`SCUS_972.75`), when it is named that way.
    pub fn serial(&self) -> Option<String> {
        self.boot_path.as_deref().and_then(serial_of)
    }

    /// A file in the disc's root directory (case-insensitive, `;1` ignored),
    /// or `None` when it is not there or the disc is not ISO 9660.
    /// Files up to 32 MiB (main RAM) are read.
    pub fn read_root_file(&mut self, name: &str) -> Option<Vec<u8>> {
        crate::iso9660::read_file_up_to(self.source.as_mut(), name, 32 << 20)
    }

    /// First sector of layer 1 on a dual-layer DVD (`None`: single layer).
    pub fn layer1_start(&self) -> Option<u32> {
        self.layer1_start
    }

    /// Number of 2048-byte sectors.
    pub fn sector_count(&self) -> u32 {
        self.source.sector_count()
    }

    /// Reads sector `lsn`.
    pub fn read_sector(&mut self, lsn: u32, out: &mut [u8; SECTOR_SIZE]) -> io::Result<()> {
        self.source.read_sector(lsn, out)
    }
}

/// The serial an executable's path names: `cdrom0:\\SCUS_972.75;1` is
/// SCUS-97275 (four letters, then the digits without the dot).
fn serial_of(path: &str) -> Option<String> {
    let name = path.rsplit(['\\', '/', ':']).next()?;
    let name = name.split(';').next()?;
    let (prefix, number) = name.split_once(['_', '-'])?;
    let digits: String = number.chars().filter(|&c| c != '.').collect();
    let valid = prefix.len() == 4
        && prefix.chars().all(|c| c.is_ascii_alphabetic())
        && !digits.is_empty()
        && digits.chars().all(|c| c.is_ascii_digit());
    valid.then(|| format!("{}-{digits}", prefix.to_ascii_uppercase()))
}

/// Finds `KEY = value` in a `SYSTEM.CNF`.
fn config_value(text: &str, key: &str) -> Option<String> {
    text.lines().find_map(|line| {
        let (name, value) = line.split_once('=')?;
        (name.trim().eq_ignore_ascii_case(key)).then(|| value.trim().to_string())
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Builds a minimal ISO 9660 image whose root holds `files`.
    pub(crate) fn iso_with(files: &[(&str, &[u8])], total_sectors: u32) -> Vec<u8> {
        let mut image = vec![0u8; total_sectors as usize * SECTOR_SIZE];
        let root_lba = 18u32;
        // Primary volume descriptor at sector 16.
        let pvd = 16 * SECTOR_SIZE;
        image[pvd] = 1;
        image[pvd + 1..pvd + 6].copy_from_slice(b"CD001");
        let root_record = directory_record(root_lba, SECTOR_SIZE as u32, "\0", true);
        image[pvd + 156..pvd + 156 + root_record.len()].copy_from_slice(&root_record);
        // Root directory at sector 18, file data from sector 20.
        let mut offset = root_lba as usize * SECTOR_SIZE;
        let mut data_lba = 20u32;
        for (name, data) in files {
            let record = directory_record(data_lba, data.len() as u32, &format!("{name};1"), false);
            image[offset..offset + record.len()].copy_from_slice(&record);
            offset += record.len();
            let start = data_lba as usize * SECTOR_SIZE;
            image[start..start + data.len()].copy_from_slice(data);
            data_lba += data.len().div_ceil(SECTOR_SIZE) as u32;
        }
        image
    }

    fn directory_record(lba: u32, size: u32, name: &str, directory: bool) -> Vec<u8> {
        let length = 33 + name.len() + (name.len() + 1) % 2;
        let mut record = vec![0u8; length];
        record[0] = length as u8;
        record[2..6].copy_from_slice(&lba.to_le_bytes());
        record[10..14].copy_from_slice(&size.to_le_bytes());
        record[25] = if directory { 2 } else { 0 };
        record[32] = name.len() as u8;
        record[33..33 + name.len()].copy_from_slice(name.as_bytes());
        record
    }

    #[test]
    fn detects_ps2_cd_dvd_and_ps1() {
        let cnf = b"BOOT2 = cdrom0:\\SLUS_123.45;1\r\nVER = 1.00\r\n";
        let cd = Disc::new(Box::new(MemoryImage(iso_with(&[("SYSTEM.CNF", cnf)], 64))));
        assert_eq!(cd.kind(), DiscType::Ps2Cd);
        assert_eq!(cd.boot_path(), Some("cdrom0:\\SLUS_123.45;1"));
        assert_eq!(cd.serial().as_deref(), Some("SLUS-12345"));

        let ps1 = Disc::new(Box::new(MemoryImage(iso_with(
            &[("SYSTEM.CNF", b"BOOT = cdrom:\\SCUS_944.55;1\r\n")],
            64,
        ))));
        assert_eq!(ps1.kind(), DiscType::Ps1Cd);

        let blank = Disc::new(Box::new(MemoryImage(vec![0; 64 * SECTOR_SIZE])));
        assert_eq!(blank.kind(), DiscType::Unknown);
        assert_eq!(blank.serial(), None);
    }

    #[test]
    fn serials_come_from_the_executable_name() {
        assert_eq!(serial_of("cdrom0:\\SCUS_972.75;1").as_deref(), Some("SCUS-97275"));
        assert_eq!(serial_of("cdrom:\\SLES_503.30;1").as_deref(), Some("SLES-50330"));
        assert_eq!(serial_of("cdrom0:\\GAME.ELF;1"), None);
        assert_eq!(serial_of("cdrom0:\\DATA\\MAIN_01.ELF;1"), None, "MAIN is a name, not a prefix");
    }

    /// A source that reports a DVD-sized disc but serves a small image.
    struct Sparse(Vec<u8>);

    impl SectorSource for Sparse {
        fn sector_count(&self) -> u32 {
            2_000_000
        }

        fn read_sector(&mut self, lsn: u32, out: &mut [u8; SECTOR_SIZE]) -> io::Result<()> {
            MemoryImage(self.0.clone()).read_sector(lsn, out).or_else(|_| {
                out.fill(0);
                Ok(())
            })
        }
    }

    #[test]
    fn large_ps2_images_are_dvds() {
        let image = iso_with(&[("SYSTEM.CNF", b"BOOT2 = cdrom0:\\GAME.ELF;1\n")], 64);
        let disc = Disc::new(Box::new(Sparse(image)));
        assert_eq!(disc.kind(), DiscType::Ps2Dvd);
        assert_eq!(disc.layer1_start(), None, "no volume size: single layer");
    }

    #[test]
    fn second_volume_descriptor_marks_the_layer_break() {
        let mut image = iso_with(&[("SYSTEM.CNF", b"BOOT2 = cdrom0:\\GAME.ELF;1\n")], 48);
        // Layer 0's volume ends at sector 40, where layer 1's PVD sits.
        image[16 * SECTOR_SIZE + 80..16 * SECTOR_SIZE + 84].copy_from_slice(&40u32.to_le_bytes());
        image[40 * SECTOR_SIZE..40 * SECTOR_SIZE + 6].copy_from_slice(b"\x01CD001");
        let disc = Disc::new(Box::new(Sparse(image.clone())));
        assert_eq!(disc.layer1_start(), Some(40));

        image[40 * SECTOR_SIZE] = 0;
        assert_eq!(Disc::new(Box::new(Sparse(image))).layer1_start(), None);
    }
}
