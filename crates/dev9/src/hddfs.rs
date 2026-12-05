//! What is on a PS2 hard disk image (`HDD.raw`), read only: the APA
//! partition table, each partition's attribute area (an installed game's
//! icon and boot files) and the PFS file system inside it. Read through
//! `Read + Seek`, as images are many gigabytes. Ported from Code Designer
//! Studio's hard disk browser.
//!
//! APA: 512-byte sectors. Every partition starts with a 1 KiB header
//! (checksum, "APA\0", next and previous header sectors, its id, start,
//! length, type, flags, sub-partition count, creation time, main partition,
//! and at 0x200 its sub-partitions' start and length); sector 0 is the
//! first, and `next` links them in a ring. Sub-partitions extend a main one
//! and are not listed on their own.
//!
//! The attribute area at 0x1000 into a partition starts "PS2ICON3D", then
//! (offset, size) pairs, relative to the area, for system.cnf, icon.sys
//! (the text "PS2X" form), list.ico, del.ico, boot.kelf and boot.kirx.
//!
//! PFS: the superblock is at sector 8192 of the partition (magic "PFS\0",
//! zone size in bytes, the root directory's inode). Blocks are (number,
//! sub-partition, count) in zones; an inode is 1 KiB: data\[0\] is the
//! inode itself, data\[1..114\] its first blocks, and further segment
//! inodes (`next`) hold 123 more each. Directory entries are (inode, sub,
//! name length, entry length & 0xFFF, name), 4-byte aligned.

use std::{
    collections::HashSet,
    fmt,
    io::{self, Read, Seek, SeekFrom, Write},
};

/// Bytes in a sector.
pub const SECTOR: u64 = 512;
const APA_MAGIC: u32 = 0x0041_5041;
const PFS_MAGIC: u32 = 0x5046_5300;
const PFS_SUPER_SECTOR: u64 = 8192;
const ATTRIBUTE_AREA: u64 = 0x1000;
const ATTRIBUTE_MAX: u32 = 4 << 20;
const INODE: usize = 1024;
const DIRECT_BLOCKS: usize = 114;
const SEGMENT_BLOCKS: usize = 123;
const MAX_PARTITIONS: usize = 4096;
const HEADER_NAMES: [&str; 6] =
    ["system.cnf", "icon.sys", "list.ico", "del.ico", "boot.kelf", "boot.kirx"];

/// Why a disk or a file on it cannot be read.
#[derive(Debug)]
pub struct HddError(pub String);

impl fmt::Display for HddError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for HddError {}

impl From<io::Error> for HddError {
    fn from(e: io::Error) -> Self {
        Self(e.to_string())
    }
}

type Result<T> = std::result::Result<T, HddError>;

fn error<T>(message: impl Into<String>) -> Result<T> {
    Err(HddError(message.into()))
}

/// A main partition.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Partition {
    /// Its name (`__common`, `PP.SOCOM2`...).
    pub id: String,
    /// Header sector, and the first sector of the partition.
    pub start: u64,
    /// Sectors, sub-partitions included.
    pub length: u64,
    /// APA type (0x100 for PFS).
    pub kind: u16,
    /// APA flags.
    pub flags: u16,
    /// When it was made, in Unix seconds (0 if unset).
    pub created: i64,
    /// Its sub-partitions' (start, length) in sectors.
    pub subs: Vec<(u64, u64)>,
}

/// A file of a partition's attribute area.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeaderFile {
    /// `system.cnf`, `icon.sys`...
    pub name: String,
    /// Bytes from the start of the area.
    pub offset: u32,
    /// Bytes.
    pub size: u32,
}

/// A file or folder in a PFS folder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PfsEntry {
    /// Its name.
    pub name: String,
    /// A folder.
    pub directory: bool,
    /// Bytes (0 for folders).
    pub size: u64,
    /// Unix seconds (0 if unset).
    pub created: i64,
    /// Unix seconds (0 if unset).
    pub modified: i64,
}

fn u16_at(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([b[o], b[o + 1]])
}

fn u32_at(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(b[o..o + 4].try_into().expect("4 bytes"))
}

fn u64_at(b: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(b[o..o + 8].try_into().expect("8 bytes"))
}

fn ascii(b: &[u8], at: usize, len: usize) -> String {
    b[at..(at + len).min(b.len())].iter().take_while(|&&c| c != 0).map(|&c| char::from(c)).collect()
}

/// Days from 1970-01-01 to a civil date (Howard Hinnant's algorithm).
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// The PS2's 8-byte time (seconds, minutes, hours, day, month, year), kept
/// in Japan time (UTC+9), in Unix seconds; 0 when it is not a date.
pub fn read_time(b: &[u8], o: usize) -> i64 {
    let (sec, min, hour, day, month) = (b[o + 1], b[o + 2], b[o + 3], b[o + 4], b[o + 5]);
    let year = u16_at(b, o + 6);
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || year < 1 {
        return 0;
    }
    let days = days_from_civil(i64::from(year), i64::from(month), i64::from(day));
    days * 86_400 + i64::from(hour) * 3600 + i64::from(min) * 60 + i64::from(sec) - 9 * 3600
}

/// A partition header, with its `next` and `main` links.
fn parse_partition(h: &[u8], sector: u64) -> (Partition, u64, u32) {
    let subs = (u32_at(h, 0x4c) as usize).min(64);
    let start = match u32_at(h, 0x40) {
        0 => sector,
        s => u64::from(s),
    };
    let partition = Partition {
        id: ascii(h, 0x10, 32),
        start,
        length: u64::from(u32_at(h, 0x44)),
        kind: u16_at(h, 0x48),
        flags: u16_at(h, 0x4a),
        created: read_time(h, 0x50),
        subs: (0..subs)
            .map(|i| (u64::from(u32_at(h, 0x200 + i * 8)), u64::from(u32_at(h, 0x204 + i * 8))))
            .collect(),
    };
    (partition, u64::from(u32_at(h, 0x08)), u32_at(h, 0x58))
}

#[derive(Clone, Copy, Debug, Default)]
struct Block {
    number: u32,
    sub: u16,
    count: u16,
}

fn block(b: &[u8], o: usize) -> Block {
    Block { number: u32_at(b, o), sub: u16_at(b, o + 4), count: u16_at(b, o + 6) }
}

struct Inode {
    next: Block,
    data: Vec<Block>,
    mode: u16,
    created: i64,
    modified: i64,
    size: u64,
    blocks: u32,
}

impl Inode {
    fn parse(b: &[u8]) -> Self {
        Self {
            next: block(b, 0x10),
            data: (0..DIRECT_BLOCKS).map(|i| block(b, 0x28 + i * 8)).collect(),
            mode: u16_at(b, 0x3b8),
            created: read_time(b, 0x3c8),
            modified: read_time(b, 0x3d0),
            size: u64_at(b, 0x3d8),
            blocks: u32_at(b, 0x3e4),
        }
    }

    fn is_dir(&self) -> bool {
        self.mode & 0xf000 == 0x1000
    }
}

/// A hard disk image's partitions, read from `disk`.
#[derive(Debug)]
pub struct Hdd<R> {
    disk: R,
    size: u64,
    /// The main partitions in use, in disk order.
    pub partitions: Vec<Partition>,
}

impl<R: Read + Seek> Hdd<R> {
    /// Reads the partition table.
    pub fn open(mut disk: R) -> Result<Self> {
        let size = disk.seek(SeekFrom::End(0))?;
        let mut hdd = Self { disk, size, partitions: Vec::new() };
        let first = hdd.read_at(0, 1024)?;
        if first.len() < 1024 || u32_at(&first, 4) != APA_MAGIC {
            return error("this is not a PS2 hard disk image (no APA partition table)");
        }
        let mut seen = HashSet::from([0]);
        let mut sector = parse_partition(&first, 0).1;
        while sector != 0 && seen.insert(sector) && seen.len() <= MAX_PARTITIONS {
            if sector * SECTOR + 1024 > size {
                break;
            }
            let h = hdd.read_at(sector * SECTOR, 1024)?;
            if u32_at(&h, 4) != APA_MAGIC {
                break;
            }
            let (p, next, main) = parse_partition(&h, sector);
            // Sub-partitions (flags bit 0) belong to a main one; an empty id
            // is free space.
            if p.flags & 1 == 0 && main == 0 && !p.id.is_empty() && p.kind != 0 {
                hdd.partitions.push(p);
            }
            sector = next;
        }
        Ok(hdd)
    }

    /// Up to `length` bytes at `offset` (fewer only past the end).
    fn read_at(&mut self, offset: u64, length: usize) -> Result<Vec<u8>> {
        let length = length.min(self.size.saturating_sub(offset) as usize);
        let mut out = vec![0; length];
        self.disk.seek(SeekFrom::Start(offset))?;
        self.disk.read_exact(&mut out)?;
        Ok(out)
    }

    /// The partition named `id` (any case).
    pub fn partition(&self, id: &str) -> Result<Partition> {
        match self.partitions.iter().find(|p| p.id.eq_ignore_ascii_case(id)) {
            Some(p) => Ok(p.clone()),
            None => error(format!("{id} is not on this disk")),
        }
    }

    /// The partition's attribute-area files; none when it has no area.
    pub fn header_files(&mut self, p: &Partition) -> Result<Vec<HeaderFile>> {
        let area = self.read_at(p.start * SECTOR + ATTRIBUTE_AREA, SECTOR as usize)?;
        if area.len() < SECTOR as usize || &area[..9] != b"PS2ICON3D" {
            return Ok(Vec::new());
        }
        Ok((0..62)
            .filter_map(|i| {
                let (offset, size) = (u32_at(&area, 0x10 + i * 8), u32_at(&area, 0x14 + i * 8));
                (size != 0 && offset != 0 && offset.saturating_add(size) <= ATTRIBUTE_MAX).then(
                    || HeaderFile {
                        name: HEADER_NAMES.get(i).map_or(format!("header_{i}"), |n| (*n).into()),
                        offset,
                        size,
                    },
                )
            })
            .collect())
    }

    /// An attribute-area file's bytes.
    pub fn read_header_file(&mut self, p: &Partition, file: &HeaderFile) -> Result<Vec<u8>> {
        let at = p.start * SECTOR + ATTRIBUTE_AREA + u64::from(file.offset);
        self.read_at(at, file.size as usize)
    }

    /// The partition's file system, or `None` when it has none.
    pub fn pfs(&mut self, p: &Partition) -> Result<Option<Pfs<'_, R>>> {
        let sb = self.read_at((p.start + PFS_SUPER_SECTOR) * SECTOR, SECTOR as usize)?;
        if sb.len() < 40 || u32_at(&sb, 0) != PFS_MAGIC {
            return Ok(None);
        }
        let zone = match u32_at(&sb, 16) {
            0 => 8192,
            z => u64::from(z),
        };
        let root = block(&sb, 32);
        if root.number == 0 && root.sub == 0 {
            return Ok(None);
        }
        Ok(Some(Pfs { hdd: self, part: p.clone(), zone, root }))
    }
}

/// A partition's PFS file system.
pub struct Pfs<'a, R> {
    hdd: &'a mut Hdd<R>,
    part: Partition,
    zone: u64,
    root: Block,
}

impl<R: Read + Seek> Pfs<'_, R> {
    fn offset(&self, b: Block) -> Result<u64> {
        let base = match b.sub {
            0 => self.part.start,
            sub => match self.part.subs.get(usize::from(sub) - 1) {
                Some(&(start, _)) => start,
                None => {
                    return error(format!(
                        "a block is in sub-partition {sub}, which {} does not have",
                        self.part.id
                    ));
                }
            },
        };
        Ok(base * SECTOR + u64::from(b.number) * self.zone)
    }

    fn inode(&mut self, b: Block) -> Result<Inode> {
        let at = self.offset(b)?;
        let raw = self.hdd.read_at(at, INODE)?;
        if raw.len() < INODE {
            return error("an inode is past the end of the image");
        }
        Ok(Inode::parse(&raw))
    }

    /// An inode's data blocks in order, following its segment inodes.
    fn blocks(&mut self, inode: &Inode) -> Result<Vec<Block>> {
        let mut out = Vec::new();
        let mut segment_next = inode.next;
        let mut data = inode.data.clone();
        let mut seen = HashSet::new();
        for i in 1..inode.blocks as usize {
            let local = if i < DIRECT_BLOCKS { i } else { (i - DIRECT_BLOCKS) % SEGMENT_BLOCKS };
            if i >= DIRECT_BLOCKS && local == 0 {
                if segment_next.number == 0 || !seen.insert((segment_next.sub, segment_next.number))
                {
                    break;
                }
                let segment = self.inode(segment_next)?;
                segment_next = segment.next;
                data = segment.data;
                continue; // the segment's data[0] is itself
            }
            if let Some(&b) = data.get(local).filter(|b| b.count != 0) {
                out.push(b);
            }
        }
        Ok(out)
    }

    /// Writes up to `limit` bytes of an inode's data to `out`.
    fn copy_data(&mut self, inode: &Inode, limit: u64, out: &mut impl Write) -> Result<u64> {
        let want = inode.size.min(limit);
        let mut done = 0;
        for b in self.blocks(inode)? {
            if done >= want {
                break;
            }
            let at = self.offset(b)?;
            let length = (u64::from(b.count) * self.zone).min(want - done);
            let bytes = self.hdd.read_at(at, length as usize)?;
            out.write_all(&bytes)?;
            done += bytes.len() as u64;
            if (bytes.len() as u64) < length {
                break;
            }
        }
        Ok(done)
    }

    fn dir_entries(&mut self, dir: &Inode) -> Result<Vec<(String, Block)>> {
        let mut raw = Vec::new();
        self.copy_data(dir, u64::MAX, &mut raw)?;
        let mut out = Vec::new();
        let mut o = 0;
        while o + 8 <= raw.len() {
            let len = usize::from(u16_at(&raw, o + 6) & 0xfff);
            if len == 0 || len & 3 != 0 || o + len > raw.len() {
                break;
            }
            let name = ascii(&raw, o + 8, usize::from(raw[o + 5]));
            if !name.is_empty() && name != "." && name != ".." {
                let at = Block { number: u32_at(&raw, o), sub: u16::from(raw[o + 4]), count: 1 };
                out.push((name, at));
            }
            o += len;
        }
        Ok(out)
    }

    fn resolve(&mut self, path: &[&str]) -> Result<Inode> {
        let mut node = self.inode(self.root)?;
        for (i, part) in path.iter().enumerate() {
            if !node.is_dir() {
                return error(format!("{} is a file, not a folder", path[..i].join("/")));
            }
            let entries = self.dir_entries(&node)?;
            let Some((_, at)) = entries.iter().find(|(n, _)| n.eq_ignore_ascii_case(part)) else {
                return error(format!("{} is not in {}", path.join("/"), self.part.id));
            };
            node = self.inode(*at)?;
        }
        Ok(node)
    }

    /// A folder's entries, folders first, then by name.
    pub fn list(&mut self, path: &[&str]) -> Result<Vec<PfsEntry>> {
        let dir = self.resolve(path)?;
        if !dir.is_dir() {
            return error(format!("{} is a file", path.join("/")));
        }
        let mut out = Vec::new();
        for (name, at) in self.dir_entries(&dir)? {
            out.push(match self.inode(at) {
                Ok(n) => PfsEntry {
                    name,
                    directory: n.is_dir(),
                    size: if n.is_dir() { 0 } else { n.size },
                    created: n.created,
                    modified: n.modified,
                },
                Err(_) => PfsEntry { name, directory: false, size: 0, created: 0, modified: 0 },
            });
        }
        out.sort_by(|a, b| b.directory.cmp(&a.directory).then_with(|| a.name.cmp(&b.name)));
        Ok(out)
    }

    /// A file's size, or an error if it is a folder or missing.
    pub fn file_size(&mut self, path: &[&str]) -> Result<u64> {
        let node = self.resolve(path)?;
        if node.is_dir() {
            return error(format!("{} is a folder", path.join("/")));
        }
        Ok(node.size)
    }

    /// Copies a file to `out`; returns its size.
    pub fn copy(&mut self, path: &[&str], out: &mut impl Write) -> Result<u64> {
        let node = self.resolve(path)?;
        if node.is_dir() {
            return error(format!("{} is a folder", path.join("/")));
        }
        self.copy_data(&node, u64::MAX, out)
    }
}

/// The title of an installed game's text icon.sys ("PS2X", then
/// `key = value` lines): `title0` and `title1`, joined.
pub fn ps2x_title(icon_sys: &[u8]) -> Option<String> {
    let text: String = icon_sys.iter().map(|&b| char::from(b)).collect();
    if !text.starts_with("PS2X") {
        return None;
    }
    let value = |key: &str| {
        text.lines().find_map(|line| {
            let (k, v) = line.split_once('=')?;
            k.trim().eq_ignore_ascii_case(key).then(|| v.trim().to_owned())
        })
    };
    let title: Vec<String> = [value("title0"), value("title1")]
        .into_iter()
        .flatten()
        .filter(|t| !t.is_empty())
        .collect();
    Some(title.join(" "))
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    const ZONE: usize = 8192;
    const PART: usize = 1024;

    fn put(disk: &mut [u8], at: usize, bytes: &[u8]) {
        disk[at..at + bytes.len()].copy_from_slice(bytes);
    }

    fn time(b: &mut [u8], at: usize) {
        b[at + 1..at + 6].copy_from_slice(&[30, 15, 21, 12, 8]);
        b[at + 6..at + 8].copy_from_slice(&2017u16.to_le_bytes());
    }

    fn apa(id: &str, sector: u32, length: u32, next: u32, flags: u16) -> Vec<u8> {
        let mut b = vec![0; 1024];
        b[4..8].copy_from_slice(&APA_MAGIC.to_le_bytes());
        b[8..12].copy_from_slice(&next.to_le_bytes());
        put(&mut b, 0x10, id.as_bytes());
        b[0x40..0x44].copy_from_slice(&sector.to_le_bytes());
        b[0x44..0x48].copy_from_slice(&length.to_le_bytes());
        b[0x48..0x4a].copy_from_slice(&(if id.is_empty() { 0u16 } else { 0x100 }).to_le_bytes());
        b[0x4a..0x4c].copy_from_slice(&flags.to_le_bytes());
        time(&mut b, 0x50);
        b
    }

    fn inode(mode: u16, size: u32, data: &[(u32, u16)]) -> Vec<u8> {
        let mut b = vec![0; 1024];
        for (i, &(number, count)) in data.iter().enumerate() {
            b[0x30 + i * 8..0x34 + i * 8].copy_from_slice(&number.to_le_bytes());
            b[0x36 + i * 8..0x38 + i * 8].copy_from_slice(&count.to_le_bytes());
        }
        b[0x3b8..0x3ba].copy_from_slice(&mode.to_le_bytes());
        time(&mut b, 0x3d0);
        b[0x3d8..0x3dc].copy_from_slice(&size.to_le_bytes());
        b[0x3e4..0x3e8].copy_from_slice(&(data.len() as u32 + 1).to_le_bytes());
        b
    }

    fn dirent(at: u32, name: &str, room: usize) -> Vec<u8> {
        let len = if room == 0 { (8 + name.len()).div_ceil(4) * 4 } else { room };
        let mut b = vec![0; len];
        b[..4].copy_from_slice(&at.to_le_bytes());
        b[5] = name.len() as u8;
        b[6..8].copy_from_slice(&(len as u16).to_le_bytes());
        put(&mut b, 8, name.as_bytes());
        b
    }

    /// A disk with PP.TEST (an attribute area, and a PFS with a file and a
    /// folder) and its sub-partition.
    fn test_disk() -> Cursor<Vec<u8>> {
        let s = SECTOR as usize;
        let mut disk = vec![0; (PART + 20_000) * s];
        put(&mut disk, 0, &apa("__mbr", 0, 1024, PART as u32, 0));
        put(&mut disk, PART * s, &apa("PP.TEST", PART as u32, 16_384, PART as u32 + 16_384, 0));
        let sub = PART + 16_384;
        put(&mut disk, sub * s, &apa("PP.TEST", sub as u32, 1024, 0, 1));
        let area = PART * s + 0x1000;
        let mut header = vec![0; 512];
        put(&mut header, 0, b"PS2ICON3D");
        for (i, (offset, size)) in [(0x200u32, 5u32), (0x400, 60)].into_iter().enumerate() {
            header[0x10 + i * 8..0x14 + i * 8].copy_from_slice(&offset.to_le_bytes());
            header[0x14 + i * 8..0x18 + i * 8].copy_from_slice(&size.to_le_bytes());
        }
        put(&mut disk, area, &header);
        put(&mut disk, area + 0x200, b"BOOT2");
        put(
            &mut disk,
            area + 0x400,
            b"PS2X\r\ntitle0 = Test\r\ntitle1=Game\r\nbgcol0 = 1, 2, 3\r\n",
        );
        let zone = |n: usize| PART * s + n * ZONE;
        let mut sb = vec![0; 512];
        sb[..4].copy_from_slice(&PFS_MAGIC.to_le_bytes());
        sb[16..20].copy_from_slice(&(ZONE as u32).to_le_bytes());
        sb[32..36].copy_from_slice(&2u32.to_le_bytes());
        sb[38..40].copy_from_slice(&1u16.to_le_bytes());
        put(&mut disk, (PART + 8192) * s, &sb);
        let dir: Vec<u8> = [
            dirent(2, ".", 0),
            dirent(2, "..", 0),
            dirent(4, "hello.bin", 0),
            dirent(6, "SAVES", 32),
        ]
        .concat();
        put(&mut disk, zone(2), &inode(0x11ff, dir.len() as u32, &[(3, 1)]));
        put(&mut disk, zone(3), &dir);
        put(&mut disk, zone(4), &inode(0x21ff, 10_000, &[(7, 2)]));
        let data: Vec<u8> = (0..10_000).map(|i| i as u8).collect();
        put(&mut disk, zone(7), &data);
        put(&mut disk, zone(6), &inode(0x11ff, 0, &[]));
        Cursor::new(disk)
    }

    #[test]
    fn lists_the_main_partitions_not_sub_partitions() {
        let hdd = Hdd::open(test_disk()).unwrap();
        assert_eq!(hdd.partitions.iter().map(|p| p.id.as_str()).collect::<Vec<_>>(), ["PP.TEST"]);
        // 2017-08-12 21:15:30 in Japan.
        assert_eq!(hdd.partitions[0].created, 1_502_540_130);
    }

    #[test]
    fn reads_the_attribute_area() {
        let mut hdd = Hdd::open(test_disk()).unwrap();
        let p = hdd.partition("pp.test").unwrap();
        let files = hdd.header_files(&p).unwrap();
        let names: Vec<&str> = files.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names, ["system.cnf", "icon.sys"]);
        assert_eq!(hdd.read_header_file(&p, &files[0]).unwrap(), b"BOOT2");
        let sys = hdd.read_header_file(&p, &files[1]).unwrap();
        assert_eq!(ps2x_title(&sys).as_deref(), Some("Test Game"));
    }

    #[test]
    fn lists_and_reads_pfs_folders_and_files() {
        let mut hdd = Hdd::open(test_disk()).unwrap();
        let p = hdd.partitions[0].clone();
        let mut fs = hdd.pfs(&p).unwrap().unwrap();
        let root = fs.list(&[]).unwrap();
        let shown: Vec<(&str, bool, u64)> =
            root.iter().map(|e| (e.name.as_str(), e.directory, e.size)).collect();
        assert_eq!(shown, [("SAVES", true, 0), ("hello.bin", false, 10_000)]);
        let mut data = Vec::new();
        assert_eq!(fs.copy(&["HELLO.BIN"], &mut data).unwrap(), 10_000);
        assert_eq!(data[9999], (9999 & 0xff) as u8);
        assert!(fs.list(&["SAVES"]).unwrap().is_empty());
        assert!(fs.copy(&["nope"], &mut Vec::new()).unwrap_err().0.contains("is not in"));
        assert!(fs.copy(&["SAVES"], &mut Vec::new()).unwrap_err().0.contains("folder"));
    }

    #[test]
    fn refuses_what_is_not_an_apa_disk() {
        let err = Hdd::open(Cursor::new(vec![0; 4096])).unwrap_err();
        assert!(err.0.contains("APA"), "{err}");
        assert_eq!(ps2x_title(&[1, 2, 3]), None);
    }
}
