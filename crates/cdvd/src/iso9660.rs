//! Minimal ISO 9660 reader: enough to find files in the root directory
//! (e.g. `SYSTEM.CNF`).

use crate::disc::{SECTOR_SIZE, SectorSource};

/// Primary volume descriptor location.
const PVD_SECTOR: u32 = 16;
/// Offset of the root directory record inside the PVD.
const ROOT_RECORD: usize = 156;
/// Largest file this reader will load (SYSTEM.CNF is tiny).
const MAX_FILE_SIZE: u32 = 64 * 1024;

/// Offset of the little-endian volume space size (sectors) in a PVD.
const VOLUME_SIZE: usize = 80;

/// Start of layer 1 on a dual-layer (PTP) DVD image, as PCSX2 finds it:
/// the image is longer than layer 0's volume, and layer 1 begins right
/// after it with its own primary volume descriptor.
pub(crate) fn layer1_start(source: &mut dyn SectorSource) -> Option<u32> {
    let mut sector = [0u8; SECTOR_SIZE];
    source.read_sector(PVD_SECTOR, &mut sector).ok()?;
    if !is_pvd(&sector) {
        return None;
    }
    let size = u32::from_le_bytes(sector[VOLUME_SIZE..VOLUME_SIZE + 4].try_into().ok()?);
    if size <= PVD_SECTOR || size >= source.sector_count() {
        return None;
    }
    source.read_sector(size, &mut sector).ok()?;
    is_pvd(&sector).then_some(size)
}

fn is_pvd(sector: &[u8; SECTOR_SIZE]) -> bool {
    sector[0] == 1 && &sector[1..6] == b"CD001"
}

/// Reads `name` (case-insensitive, version suffix ignored) from the root
/// directory, or `None` if the image is not ISO 9660 or lacks the file.
pub(crate) fn read_file(source: &mut dyn SectorSource, name: &str) -> Option<Vec<u8>> {
    read_file_up_to(source, name, MAX_FILE_SIZE)
}

/// [`read_file`] for files up to `max` bytes (an executable, not a
/// `SYSTEM.CNF`).
pub(crate) fn read_file_up_to(
    source: &mut dyn SectorSource,
    name: &str,
    max: u32,
) -> Option<Vec<u8>> {
    let mut sector = [0u8; SECTOR_SIZE];
    source.read_sector(PVD_SECTOR, &mut sector).ok()?;
    if !is_pvd(&sector) {
        return None;
    }
    let (root_lba, root_size) = extent(&sector[ROOT_RECORD..])?;
    let (lba, size) = find_in_directory(source, root_lba, root_size, name)?;
    if size > max {
        return None;
    }
    let mut data = Vec::with_capacity(size as usize);
    for k in 0..(size as usize).div_ceil(SECTOR_SIZE) as u32 {
        source.read_sector(lba + k, &mut sector).ok()?;
        data.extend_from_slice(&sector);
    }
    data.truncate(size as usize);
    Some(data)
}

/// (LBA, size) of a directory record.
fn extent(record: &[u8]) -> Option<(u32, u32)> {
    let lba = u32::from_le_bytes(record.get(2..6)?.try_into().ok()?);
    let size = u32::from_le_bytes(record.get(10..14)?.try_into().ok()?);
    Some((lba, size))
}

fn find_in_directory(
    source: &mut dyn SectorSource,
    lba: u32,
    size: u32,
    name: &str,
) -> Option<(u32, u32)> {
    let mut sector = [0u8; SECTOR_SIZE];
    for k in 0..(size as usize).div_ceil(SECTOR_SIZE) as u32 {
        source.read_sector(lba + k, &mut sector).ok()?;
        let mut offset = 0;
        while offset < SECTOR_SIZE {
            let length = usize::from(sector[offset]);
            if length == 0 {
                break; // Records never span sectors; the rest is padding.
            }
            let record = &sector[offset..(offset + length).min(SECTOR_SIZE)];
            let name_length = usize::from(*record.get(32)?);
            let record_name = record.get(33..33 + name_length)?;
            let record_name = std::str::from_utf8(record_name).ok()?;
            let bare = record_name.split(';').next().unwrap_or(record_name);
            if bare.eq_ignore_ascii_case(name) {
                return extent(record);
            }
            offset += length;
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disc::{MemoryImage, tests::iso_with};

    #[test]
    fn finds_root_files() {
        let mut image = MemoryImage(iso_with(&[("A.TXT", b"alpha"), ("SYSTEM.CNF", b"x")], 64));
        assert_eq!(read_file(&mut image, "a.txt").as_deref(), Some(&b"alpha"[..]));
        assert_eq!(read_file(&mut image, "SYSTEM.CNF").as_deref(), Some(&b"x"[..]));
        assert_eq!(read_file(&mut image, "MISSING"), None);
        assert_eq!(read_file(&mut MemoryImage(vec![0; 64 * SECTOR_SIZE]), "A.TXT"), None);
    }
}
