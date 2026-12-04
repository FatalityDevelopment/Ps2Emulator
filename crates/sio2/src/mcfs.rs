//! The memory card's file system, as the PS2's MCMAN lays it out: what a
//! folder card (a folder of save folders, as PCSX2 keeps them) is built
//! into when it is inserted, and read back out of when it is saved.
//!
//! Pages are 512 bytes, each followed by 16 spare bytes holding its ECC;
//! two pages make a cluster. Page 0 is the superblock; its indirect FAT
//! list names the clusters that list the FAT's clusters. A FAT entry has
//! bit 31 set when the cluster is in use, the rest naming the next one
//! (0xFFFFFFFF ends a chain). Directories are arrays of 512-byte entries;
//! the root's first two are "." and "..", and every save is a folder in it.

use std::fmt;

use crate::memcard::{SECTOR_DATA as PAGE, SECTOR_SIZE as RAW_PAGE, SECTORS_8MB};

const SPARE: usize = RAW_PAGE - PAGE;
const CLUSTER: usize = PAGE * 2;
const ENTRY: usize = 512;
const PER_CLUSTER: usize = CLUSTER / 4;
const ALLOCATED: u32 = 0x8000_0000;
const NEXT_MASK: u32 = 0x7fff_ffff;
const FREE: u32 = 0x7fff_ffff;
const END: u32 = 0xffff_ffff;
const MAGIC: &[u8; 28] = b"Sony PS2 Memory Card Format ";
const FIRST_IFC: usize = 8;

/// Directory entry mode bits.
pub mod mode {
    /// Readable.
    pub const READ: u16 = 0x0001;
    /// Writable.
    pub const WRITE: u16 = 0x0002;
    /// Executable.
    pub const EXECUTE: u16 = 0x0004;
    /// A file.
    pub const FILE: u16 = 0x0010;
    /// A folder.
    pub const DIR: u16 = 0x0020;
    /// Set on every entry MCMAN writes.
    pub const BIT_0400: u16 = 0x0400;
    /// Hidden (the ".." entry).
    pub const HIDDEN: u16 = 0x2000;
    /// In use; a deleted entry has it clear.
    pub const EXISTS: u16 = 0x8000;
}

/// A save folder's mode.
pub const DIR_MODE: u16 =
    mode::DIR | mode::EXISTS | mode::READ | mode::WRITE | mode::EXECUTE | mode::BIT_0400;
/// A save file's mode.
pub const FILE_MODE: u16 =
    mode::FILE | mode::EXISTS | mode::READ | mode::WRITE | mode::EXECUTE | mode::BIT_0400;
const PARENT_MODE: u16 =
    mode::DIR | mode::EXISTS | mode::WRITE | mode::EXECUTE | mode::BIT_0400 | mode::HIDDEN;

/// A time on the card: seconds, minutes, hours, day, month and year, as
/// the PS2's clock keeps them (Japan time).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Tod {
    /// Seconds, 0-59.
    pub second: u8,
    /// Minutes, 0-59.
    pub minute: u8,
    /// Hours, 0-23.
    pub hour: u8,
    /// Day of the month, from 1.
    pub day: u8,
    /// Month, 1-12.
    pub month: u8,
    /// The year, as 2026.
    pub year: u16,
}

impl Tod {
    /// The time now, as the PS2's clock shows it (Japan time, UTC+9).
    pub fn now() -> Self {
        let seconds = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64);
        Self::from_unix(seconds + 9 * 3600)
    }

    /// Whether the fields make a date (empty ones, all zero, do not).
    pub fn is_date(self) -> bool {
        (1..=12).contains(&self.month) && (1..=31).contains(&self.day) && self.year > 0
    }

    /// Reads the 8 bytes a time takes on the card.
    pub fn read(b: &[u8]) -> Self {
        Self {
            second: b[1],
            minute: b[2],
            hour: b[3],
            day: b[4],
            month: b[5],
            year: u16::from_le_bytes([b[6], b[7]]),
        }
    }

    /// Writes the 8 bytes a time takes on the card.
    pub fn write(self, b: &mut [u8]) {
        b[..6].copy_from_slice(&[0, self.second, self.minute, self.hour, self.day, self.month]);
        b[6..8].copy_from_slice(&self.year.to_le_bytes());
    }

    /// The fields read as a UTC time, in Unix seconds (as PCSX2's folder
    /// cards keep times in `_pcsx2_index`).
    pub fn to_unix(self) -> i64 {
        let days = days_from_civil(
            i64::from(self.year),
            i64::from(self.month.clamp(1, 12)),
            i64::from(self.day.clamp(1, 31)),
        );
        days * 86_400
            + i64::from(self.hour) * 3600
            + i64::from(self.minute) * 60
            + i64::from(self.second)
    }

    /// The fields of a UTC time given in Unix seconds.
    pub fn from_unix(seconds: i64) -> Self {
        let days = seconds.div_euclid(86_400);
        let rest = seconds.rem_euclid(86_400);
        let (year, month, day) = civil_from_days(days);
        Self {
            second: (rest % 60) as u8,
            minute: (rest / 60 % 60) as u8,
            hour: (rest / 3600) as u8,
            day: day as u8,
            month: month as u8,
            year: year.clamp(0, i64::from(u16::MAX)) as u16,
        }
    }
}

/// Days since 1970-01-01 of a proleptic Gregorian date (Howard Hinnant's
/// algorithm).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

/// A directory entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    /// [`mode`] bits.
    pub mode: u16,
    /// Bytes for a file, entries for a folder.
    pub length: u32,
    /// When it was created.
    pub created: Tod,
    /// Relative to the first allocatable cluster.
    pub cluster: u32,
    /// In a folder's `.` entry, the folder's index in its parent (with
    /// [`Entry::cluster`] the parent's cluster); 0 elsewhere.
    pub parent_entry: u32,
    /// When it was last written.
    pub modified: Tod,
    /// Attributes (unused by games).
    pub attr: u32,
    /// Up to 31 ASCII characters.
    pub name: String,
}

impl Entry {
    /// Reads a 512-byte entry (as on the card, and in PCSX2's
    /// `_pcsx2_meta` files).
    pub fn parse(b: &[u8]) -> Self {
        let name = &b[64..ENTRY.min(b.len())];
        let end = name.iter().position(|&c| c == 0).unwrap_or(name.len()).min(32);
        let u32_at = |o: usize| u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]]);
        Self {
            mode: u16::from_le_bytes([b[0], b[1]]),
            length: u32_at(4),
            created: Tod::read(&b[8..16]),
            cluster: u32_at(16),
            parent_entry: u32_at(20),
            modified: Tod::read(&b[24..32]),
            attr: u32_at(32),
            name: name[..end].iter().map(|&c| char::from(c)).collect(),
        }
    }

    /// The entry as 512 bytes.
    pub fn pack(&self) -> [u8; ENTRY] {
        let mut b = [0u8; ENTRY];
        b[0..2].copy_from_slice(&self.mode.to_le_bytes());
        b[4..8].copy_from_slice(&self.length.to_le_bytes());
        self.created.write(&mut b[8..16]);
        b[16..20].copy_from_slice(&self.cluster.to_le_bytes());
        b[20..24].copy_from_slice(&self.parent_entry.to_le_bytes());
        self.modified.write(&mut b[24..32]);
        b[32..36].copy_from_slice(&self.attr.to_le_bytes());
        for (slot, c) in b[64..95].iter_mut().zip(self.name.bytes()) {
            *slot = c;
        }
        b
    }

    fn exists(&self) -> bool {
        self.mode & mode::EXISTS != 0
    }

    /// A folder in use.
    pub fn is_dir(&self) -> bool {
        self.exists() && self.mode & mode::DIR != 0
    }

    /// A file in use.
    pub fn is_file(&self) -> bool {
        self.exists() && self.mode & mode::FILE != 0
    }
}

/// A save: its folder's entry and its files.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Save {
    /// The folder's entry (its name and times).
    pub entry: Entry,
    /// Each file's entry and data, in folder order.
    pub files: Vec<(Entry, Vec<u8>)>,
}

/// Why a card image could not be read or written.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CardError(pub String);

impl fmt::Display for CardError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for CardError {}

fn error<T>(message: impl Into<String>) -> Result<T, CardError> {
    Err(CardError(message.into()))
}

/// Per byte: its column parity bits (7) and, in bit 7, its parity; equal
/// to the table PCSX2 and the PS2 use.
const ECC_TABLE: [u8; 256] = {
    let masks = [0x55u8, 0x33, 0x0f, 0x00, 0xaa, 0xcc, 0xf0];
    let mut table = [0u8; 256];
    let mut b = 0;
    while b < 256 {
        let mut v = ((b as u8).count_ones() as u8 & 1) << 7;
        let mut i = 0;
        while i < masks.len() {
            v |= (((b as u8) & masks[i]).count_ones() as u8 & 1) << i;
            i += 1;
        }
        table[b] = v;
        b += 1;
    }
    table
};

/// The 3-byte Hamming code of 128 data bytes.
fn ecc128(data: &[u8]) -> [u8; 3] {
    let (mut e0, mut e1, mut e2) = (0u8, 0u8, 0u8);
    for (i, &byte) in data.iter().take(0x80).enumerate() {
        let c = ECC_TABLE[usize::from(byte)];
        e0 ^= c;
        if c & 0x80 != 0 {
            e1 ^= !(i as u8);
            e2 ^= i as u8;
        }
    }
    [!e0 & 0x77, !e1 & 0x7f, !e2 & 0x7f]
}

/// A page's spare bytes: its four ECCs, then zeros.
fn spare(page: &[u8]) -> [u8; SPARE] {
    let mut out = [0u8; SPARE];
    for i in 0..4 {
        out[i * 3..i * 3 + 3].copy_from_slice(&ecc128(&page[i * 0x80..]));
    }
    out
}

fn u32_at(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}

/// A freshly formatted 8 MiB card with ECC, as the PS2 formats one; `now`
/// dates its root.
pub fn format(now: Tod) -> Vec<u8> {
    let clusters = SECTORS_8MB / 2;
    let fat_clusters = clusters.div_ceil(PER_CLUSTER).min(PER_CLUSTER);
    let alloc_offset = FIRST_IFC + 1 + fat_clusters;
    let erase_blocks = SECTORS_8MB / 16;
    let (good_block1, good_block2) = (erase_blocks - 1, erase_blocks - 2);
    let alloc_end = good_block2 * 8 - alloc_offset;
    let mut image = vec![0xff; SECTORS_8MB * RAW_PAGE];

    let mut sb = [0u8; PAGE];
    sb[..28].copy_from_slice(MAGIC);
    sb[28..35].copy_from_slice(b"1.2.0.0");
    let put16 = |b: &mut [u8], o: usize, v: u16| b[o..o + 2].copy_from_slice(&v.to_le_bytes());
    let put32 = |b: &mut [u8], o: usize, v: u32| b[o..o + 4].copy_from_slice(&v.to_le_bytes());
    put16(&mut sb, 40, PAGE as u16);
    put16(&mut sb, 42, 2);
    put16(&mut sb, 44, 16);
    put16(&mut sb, 46, 0xff00);
    put32(&mut sb, 48, clusters as u32);
    put32(&mut sb, 52, alloc_offset as u32);
    put32(&mut sb, 56, alloc_end as u32);
    put32(&mut sb, 60, 0);
    put32(&mut sb, 64, good_block1 as u32);
    put32(&mut sb, 68, good_block2 as u32);
    for i in 0..32 {
        put32(&mut sb, 80 + i * 4, if i == 0 { FIRST_IFC as u32 } else { END });
        put32(&mut sb, 208 + i * 4, END);
    }
    sb[336] = 0x02; // a PS2 card
    sb[337] = 0x2b; // flags
    write_page(&mut image, 0, &sb);

    let mut ifc = [0xffu8; CLUSTER];
    for i in 0..fat_clusters {
        put32(&mut ifc, i * 4, (FIRST_IFC + 1 + i) as u32);
    }
    write_cluster(&mut image, FIRST_IFC, &ifc);
    for c in 0..fat_clusters {
        let mut data = [0u8; CLUSTER];
        for j in 0..PER_CLUSTER {
            put32(&mut data, j * 4, if c == 0 && j == 0 { END } else { FREE });
        }
        write_cluster(&mut image, FIRST_IFC + 1 + c, &data);
    }
    let dot = |name: &str, mode: u16, length: u32| Entry {
        mode,
        length,
        created: now,
        cluster: 0,
        parent_entry: 0,
        modified: now,
        attr: 0,
        name: name.into(),
    };
    let mut root = [0u8; CLUSTER];
    root[..ENTRY].copy_from_slice(&dot(".", DIR_MODE, 2).pack());
    root[ENTRY..].copy_from_slice(&dot("..", PARENT_MODE, 0).pack());
    write_cluster(&mut image, alloc_offset, &root);
    image
}

fn write_page(image: &mut [u8], page: usize, data: &[u8]) {
    let at = page * RAW_PAGE;
    image[at..at + PAGE].copy_from_slice(&data[..PAGE]);
    let ecc = spare(&image[at..at + PAGE]);
    image[at + PAGE..at + RAW_PAGE].copy_from_slice(&ecc);
}

fn write_cluster(image: &mut [u8], cluster: usize, data: &[u8]) {
    write_page(image, cluster * 2, &data[..PAGE]);
    write_page(image, cluster * 2 + 1, &data[PAGE..CLUSTER]);
}

/// A formatted card image (8 MiB with ECC, 528-byte pages), read and
/// changed in place.
pub struct Card<'a> {
    image: &'a mut [u8],
    alloc_offset: usize,
    alloc_end: usize,
    root: u32,
    fat_clusters: Vec<usize>,
    fat: Vec<u32>,
}

impl<'a> Card<'a> {
    /// Reads a formatted card's superblock and FAT.
    pub fn open(image: &'a mut [u8]) -> Result<Self, CardError> {
        if image.len() < RAW_PAGE || &image[..28] != MAGIC {
            return error("the card is not formatted");
        }
        let sb = &image[..PAGE];
        if u16::from_le_bytes([sb[40], sb[41]]) as usize != PAGE
            || u16::from_le_bytes([sb[42], sb[43]]) != 2
        {
            return error("the card's pages are not 512 bytes, two to a cluster");
        }
        let clusters = u32_at(sb, 48) as usize;
        if image.len() < clusters * 2 * RAW_PAGE {
            return error("the card is shorter than its superblock says, or has no ECC");
        }
        let alloc_offset = u32_at(sb, 52) as usize;
        let alloc_end = match u32_at(sb, 56) as usize {
            0 => clusters,
            n => n.min(clusters),
        };
        let root = u32_at(sb, 60);
        let ifc: Vec<usize> = (0..32)
            .map(|i| u32_at(sb, 80 + i * 4))
            .filter(|&c| c != 0 && c != END)
            .map(|c| c as usize)
            .collect();
        let mut card = Self {
            image,
            alloc_offset,
            alloc_end,
            root,
            fat_clusters: Vec::new(),
            fat: Vec::new(),
        };
        for c in ifc {
            if c >= clusters {
                return error("the card's FAT list points past its end");
            }
            let list = card.read_cluster(c);
            for j in 0..PER_CLUSTER {
                let f = u32_at(&list, j * 4);
                if f != 0 && f != END && (f as usize) < clusters {
                    card.fat_clusters.push(f as usize);
                }
            }
        }
        let mut fat = Vec::with_capacity(alloc_end);
        for &c in &card.fat_clusters {
            let data = card.read_cluster(c);
            fat.extend((0..PER_CLUSTER).map(|k| u32_at(&data, k * 4)));
            if fat.len() >= alloc_end {
                break;
            }
        }
        fat.resize(alloc_end, FREE);
        card.fat = fat;
        Ok(card)
    }

    fn read_cluster(&self, cluster: usize) -> [u8; CLUSTER] {
        let mut out = [0u8; CLUSTER];
        for i in 0..2 {
            let at = (cluster * 2 + i) * RAW_PAGE;
            out[i * PAGE..(i + 1) * PAGE].copy_from_slice(&self.image[at..at + PAGE]);
        }
        out
    }

    /// Free bytes.
    pub fn free(&self) -> usize {
        self.fat.iter().filter(|&&v| v & ALLOCATED == 0).count() * CLUSTER
    }

    /// A chain's clusters from its first; stops at a loop or a bad link.
    fn chain(&self, start: u32) -> Vec<u32> {
        let mut out = Vec::new();
        let mut c = start;
        while (c as usize) < self.alloc_end && !out.contains(&c) {
            out.push(c);
            let v = self.fat[c as usize];
            if v == END || v & ALLOCATED == 0 {
                break;
            }
            c = v & NEXT_MASK;
        }
        out
    }

    /// The first `count` entries of the directory at `start`, as MCMAN
    /// reads them: a folder's count is in its entry in its parent, the
    /// root's in its `.` entry. The slots after those were never written
    /// (erased flash reads as `0xff`, which would parse as an existing
    /// folder).
    fn read_dir(&self, start: u32, count: usize) -> Vec<Entry> {
        self.chain(start)
            .into_iter()
            .flat_map(|c| {
                let data = self.read_cluster(self.alloc_offset + c as usize);
                (0..CLUSTER / ENTRY).map(move |i| Entry::parse(&data[i * ENTRY..(i + 1) * ENTRY]))
            })
            .take(count)
            .collect()
    }

    /// The root directory's entries.
    fn read_root(&self) -> Vec<Entry> {
        let dot = Entry::parse(&self.read_cluster(self.alloc_offset + self.root as usize)[..ENTRY]);
        self.read_dir(self.root, dot.length as usize)
    }

    fn read_data(&self, e: &Entry) -> Vec<u8> {
        if e.length == 0 {
            return Vec::new();
        }
        let mut out: Vec<u8> = self
            .chain(e.cluster)
            .into_iter()
            .flat_map(|c| self.read_cluster(self.alloc_offset + c as usize))
            .collect();
        out.truncate(e.length as usize);
        out
    }

    /// Every save on the card, with its files' data.
    pub fn saves(&self) -> Vec<Save> {
        self.read_root()
            .into_iter()
            .filter(|e| e.is_dir() && e.name != "." && e.name != "..")
            .map(|entry| {
                let files = self
                    .read_dir(entry.cluster, entry.length as usize)
                    .into_iter()
                    .filter(Entry::is_file)
                    .map(|f| {
                        let data = self.read_data(&f);
                        (f, data)
                    })
                    .collect();
                Save { entry, files }
            })
            .collect()
    }

    fn allocate(&mut self, count: usize) -> Result<Vec<u32>, CardError> {
        let out: Vec<u32> = (0..self.alloc_end as u32)
            .filter(|&c| self.fat[c as usize] & ALLOCATED == 0)
            .take(count)
            .collect();
        if out.len() < count {
            return error("the memory card is full");
        }
        for (i, &c) in out.iter().enumerate() {
            self.fat[c as usize] = out.get(i + 1).map_or(END, |&n| ALLOCATED | n);
        }
        Ok(out)
    }

    fn write_dir(&mut self, start: u32, entries: &[Entry]) -> Result<(), CardError> {
        let per = CLUSTER / ENTRY;
        let mut chain = self.chain(start);
        while chain.len() < entries.len().div_ceil(per).max(1) {
            let next = self.allocate(1)?[0];
            self.fat[*chain.last().expect("a directory has a cluster") as usize] = ALLOCATED | next;
            chain.push(next);
        }
        for (ci, &c) in chain.iter().enumerate() {
            let mut data = [0u8; CLUSTER];
            for i in 0..per {
                if let Some(e) = entries.get(ci * per + i) {
                    data[i * ENTRY..(i + 1) * ENTRY].copy_from_slice(&e.pack());
                }
            }
            write_cluster(self.image, self.alloc_offset + c as usize, &data);
        }
        Ok(())
    }

    fn write_fat(&mut self) {
        for (i, &c) in self.fat_clusters.clone().iter().enumerate() {
            let mut data = self.read_cluster(c);
            for k in 0..PER_CLUSTER {
                if let Some(&v) = self.fat.get(i * PER_CLUSTER + k) {
                    data[k * 4..k * 4 + 4].copy_from_slice(&v.to_le_bytes());
                }
            }
            write_cluster(self.image, c, &data);
        }
    }

    /// Clusters a save takes: its folder's entries and its files' data.
    pub fn clusters_for(save: &Save) -> usize {
        (save.files.len() + 2).div_ceil(CLUSTER / ENTRY)
            + save.files.iter().map(|(_, d)| d.len().div_ceil(CLUSTER)).sum::<usize>()
    }

    /// Writes a save that is not on the card yet.
    pub fn add_save(&mut self, save: &Save) -> Result<(), CardError> {
        let mut root = self.read_root();
        if root.iter().any(|e| e.is_dir() && e.name.eq_ignore_ascii_case(&save.entry.name)) {
            return error(format!("{} is already on the card", save.entry.name));
        }
        // Where the save's entry goes: a deleted entry's slot, or the end.
        let slot = root
            .iter()
            .position(|e| !e.exists() && e.name != "." && e.name != "..")
            .unwrap_or(root.len());
        // A new root entry may need a cluster too.
        let need = Self::clusters_for(save) + usize::from(root.len() % (CLUSTER / ENTRY) == 0);
        if need * CLUSTER > self.free() {
            return error(format!("{} does not fit on the card", save.entry.name));
        }
        let dir = self.allocate(1)?[0];
        // A folder's ".." is a plain folder entry (only the root's is hidden).
        let parent = Entry {
            mode: DIR_MODE,
            length: 0,
            created: save.entry.created,
            cluster: 0,
            parent_entry: 0,
            modified: save.entry.modified,
            attr: 0,
            name: "..".into(),
        };
        // As MCMAN writes it, "." points at the folder's own entry: the
        // parent's cluster and the entry's index there. MCMAN follows it
        // to find the folder's entry count.
        let mut entries = vec![
            Entry {
                mode: DIR_MODE,
                cluster: self.root,
                parent_entry: slot as u32,
                name: ".".into(),
                ..parent.clone()
            },
            parent,
        ];
        for (f, data) in &save.files {
            let chain = self.allocate(data.len().div_ceil(CLUSTER))?;
            for (i, &c) in chain.iter().enumerate() {
                let mut cluster = [0u8; CLUSTER];
                let part = &data[i * CLUSTER..data.len().min((i + 1) * CLUSTER)];
                cluster[..part.len()].copy_from_slice(part);
                write_cluster(self.image, self.alloc_offset + c as usize, &cluster);
            }
            entries.push(Entry {
                mode: FILE_MODE,
                length: data.len() as u32,
                cluster: chain.first().copied().unwrap_or(0),
                parent_entry: 0,
                attr: 0,
                ..f.clone()
            });
        }
        self.write_dir(dir, &entries)?;
        let entry = Entry {
            mode: DIR_MODE,
            length: entries.len() as u32,
            cluster: dir,
            parent_entry: 0,
            attr: 0,
            ..save.entry.clone()
        };
        if slot < root.len() {
            root[slot] = entry;
        } else {
            root.push(entry);
        }
        let length = root.len() as u32;
        if let Some(dot) = root.iter_mut().find(|e| e.name == ".") {
            dot.length = length;
        }
        self.write_dir(self.root, &root)?;
        self.write_fat();
        Ok(())
    }

    /// Deletes a save (any case): its folder's and files' clusters are
    /// freed and its entry in the root is marked deleted, as MCMAN does.
    pub fn delete_save(&mut self, name: &str) -> Result<(), CardError> {
        let mut root = self.read_root();
        let Some(at) = root.iter().position(|e| {
            e.is_dir() && e.name != "." && e.name != ".." && e.name.eq_ignore_ascii_case(name)
        }) else {
            return error(format!("there is no save {name} on the card"));
        };
        let folder = root[at].clone();
        let mut clusters = Vec::new();
        for file in
            self.read_dir(folder.cluster, folder.length as usize).iter().filter(|e| e.is_file())
        {
            if file.length > 0 {
                clusters.extend(self.chain(file.cluster));
            }
        }
        clusters.extend(self.chain(folder.cluster));
        for c in clusters {
            self.fat[c as usize] = FREE;
        }
        root[at].mode &= !mode::EXISTS;
        self.write_dir(self.root, &root)?;
        self.write_fat();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: Tod = Tod { second: 5, minute: 4, hour: 3, day: 2, month: 1, year: 2026 };

    fn save(name: &str, files: &[(&str, usize)]) -> Save {
        let entry = |name: &str, mode| Entry {
            mode,
            length: 0,
            created: NOW,
            cluster: 0,
            parent_entry: 0,
            modified: NOW,
            attr: 0,
            name: name.into(),
        };
        Save {
            entry: entry(name, DIR_MODE),
            files: files
                .iter()
                .map(|&(f, len)| (entry(f, FILE_MODE), (0..len).map(|i| i as u8).collect()))
                .collect(),
        }
    }

    #[test]
    fn the_ecc_matches_the_ps2s() {
        // PCSX2's table, and an erased page's and a zeroed page's codes.
        let start = [
            0x00, 0x87, 0x96, 0x11, 0xa5, 0x22, 0x33, 0xb4, 0xb4, 0x33, 0x22, 0xa5, 0x11, 0x96,
            0x87, 0x00,
        ];
        assert_eq!(ECC_TABLE[..16], start);
        assert_eq!(ECC_TABLE[16..20], [0xc3, 0x44, 0x55, 0xd2]);
        assert_eq!(ECC_TABLE[240..], start);
        assert_eq!(ecc128(&[0u8; 128]), [0x77, 0x7f, 0x7f]);
        assert_eq!(ecc128(&[0xffu8; 128]), [0x77, 0x7f, 0x7f]);
    }

    #[test]
    fn deleted_saves_give_their_space_back() {
        let mut image = format(NOW);
        let mut card = Card::open(&mut image).unwrap();
        let empty = card.free();
        card.add_save(&save("BASLUS-00001A", &[("icon.sys", 964), ("data", 5000)])).unwrap();
        card.add_save(&save("BASLUS-00002B", &[("data", 100)])).unwrap();
        let both = card.free();
        card.delete_save("baslus-00001a").unwrap();
        assert!(card.delete_save("BASLUS-00001A").is_err(), "gone");
        let names: Vec<String> = card.saves().into_iter().map(|s| s.entry.name).collect();
        assert_eq!(names, ["BASLUS-00002B"]);
        assert_eq!(
            card.free(),
            both + Card::clusters_for(&save("x", &[("icon.sys", 964), ("data", 5000)])) * CLUSTER
        );
        // The freed space and the deleted entry's slot are used again.
        card.add_save(&save("BASLUS-00003C", &[("data", 2000)])).unwrap();
        card.delete_save("BASLUS-00002B").unwrap();
        card.delete_save("BASLUS-00003C").unwrap();
        // All but the cluster the root grew by: directories do not shrink.
        assert_eq!(card.free(), empty - CLUSTER);
        // And it all reads back the same once reopened.
        drop(card);
        assert!(Card::open(&mut image).unwrap().saves().is_empty());
    }

    #[test]
    fn a_formatted_card_is_empty_with_its_whole_space_free() {
        let mut image = format(NOW);
        assert_eq!(image.len(), SECTORS_8MB * RAW_PAGE);
        let card = Card::open(&mut image).unwrap();
        assert!(card.saves().is_empty());
        // Every allocatable cluster but the root's.
        assert_eq!(card.free(), (8135 - 1) * CLUSTER);
    }

    #[test]
    fn saves_are_written_and_read_back() {
        let mut image = format(NOW);
        let mut card = Card::open(&mut image).unwrap();
        let a = save("BASLUS-12345GAME", &[("icon.sys", 964), ("data", 5000), ("empty", 0)]);
        let b = save("BESLES-1", &[("x", 1)]);
        card.add_save(&a).unwrap();
        card.add_save(&b).unwrap();
        assert!(card.add_save(&b).is_err());
        let free = card.free();

        let card = Card::open(&mut image).unwrap();
        let saves = card.saves();
        assert_eq!(saves.len(), 2);
        assert_eq!(saves[0].entry.name, "BASLUS-12345GAME");
        assert_eq!(saves[0].entry.created, NOW);
        let files: Vec<_> =
            saves[0].files.iter().map(|(e, d)| (e.name.as_str(), d.clone())).collect();
        assert_eq!(
            files,
            a.files.iter().map(|(e, d)| (e.name.as_str(), d.clone())).collect::<Vec<_>>()
        );
        assert_eq!(card.free(), free);
        // Every page written carries its ECC.
        for page in image.chunks(RAW_PAGE).take(64) {
            if page[..PAGE].iter().any(|&b| b != 0xff) {
                assert_eq!(&page[PAGE..PAGE + 12], &spare(&page[..PAGE])[..12]);
            }
        }
    }

    #[test]
    fn erased_slots_past_a_directorys_count_are_not_entries() {
        let mut image = format(NOW);
        let mut card = Card::open(&mut image).unwrap();
        card.add_save(&save("BASLUS-12345GAME", &[("a", 1)])).unwrap();
        // The root holds ".", ".." and the save: its second cluster's last
        // slot is unused. Erase it, as MCMAN leaves a new cluster.
        let last = *card.chain(card.root).last().unwrap();
        let at = card.alloc_offset + last as usize;
        let mut data = card.read_cluster(at);
        data[ENTRY..].fill(0xff);
        write_cluster(card.image, at, &data);
        let names: Vec<_> = card.saves().into_iter().map(|s| s.entry.name).collect();
        assert_eq!(names, ["BASLUS-12345GAME"]);
    }

    #[test]
    fn a_folders_dot_entry_points_at_its_entry_in_the_root() {
        let mut image = format(NOW);
        let mut card = Card::open(&mut image).unwrap();
        card.add_save(&save("A", &[("a", 1)])).unwrap();
        card.add_save(&save("B", &[("b", 1), ("c", 2)])).unwrap();
        let root = card.read_root();
        assert_eq!(root.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(), [".", "..", "A", "B"]);
        let b = &root[3];
        assert_eq!(b.length, 4, "the folder's entry counts its entries");
        let dir = card.read_dir(b.cluster, 2);
        assert_eq!(
            (dir[0].name.as_str(), dir[0].cluster, dir[0].parent_entry),
            (".", card.root, 3)
        );
        assert_eq!((dir[0].length, dir[1].name.as_str(), dir[1].cluster), (0, "..", 0));
        // As MCMAN writes them (a card it formatted and saved to).
        assert_eq!((dir[0].mode, dir[1].mode), (0x8427, 0x8427));
    }

    #[test]
    fn a_save_that_does_not_fit_is_refused() {
        let mut image = format(NOW);
        let mut card = Card::open(&mut image).unwrap();
        let big = save("BIG", &[("a", 8 * 1024 * 1024)]);
        assert!(card.add_save(&big).unwrap_err().0.contains("does not fit"));
        assert!(card.saves().is_empty());
    }

    #[test]
    fn times_convert_to_and_from_unix_seconds() {
        let t = Tod { second: 30, minute: 15, hour: 21, day: 12, month: 8, year: 2017 };
        assert_eq!(t.to_unix(), 1_502_572_530);
        assert_eq!(Tod::from_unix(1_502_572_530), t);
        assert_eq!(
            Tod::from_unix(0),
            Tod { second: 0, minute: 0, hour: 0, day: 1, month: 1, year: 1970 }
        );
    }

    #[test]
    fn entries_round_trip() {
        let e = Entry {
            mode: FILE_MODE,
            length: 1234,
            created: NOW,
            cluster: 7,
            parent_entry: 0,
            modified: NOW,
            attr: 0,
            name: "SaveGame0".into(),
        };
        assert_eq!(Entry::parse(&e.pack()), e);
    }
}
