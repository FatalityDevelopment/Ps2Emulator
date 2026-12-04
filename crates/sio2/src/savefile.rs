//! PS2 save files, as the tools that copy saves off a memory card write
//! them: `.psu` (EMS / uLaunchELF; read and written), `.max` (Action
//! Replay Max: LZARI-compressed), `.cbs` (CodeBreaker: RC4, then zlib),
//! `.sps` / `.xps` (SharkPort / X-Port) and `.psv` (the PS3's exports of
//! PS2 saves). Each is told by its first bytes, whatever the file is
//! called, and read into a [`Save`] a card can take.
//!
//! The layouts follow mymc+ (`save/format_*.py`, GPL-3.0).

use crate::mcfs::{CardError, DIR_MODE, Entry, FILE_MODE, Save, Tod, mode};

const ENTRY: usize = 512;

fn error<T>(message: impl Into<String>) -> Result<T, CardError> {
    Err(CardError(message.into()))
}

fn u16_at(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([b[o], b[o + 1]])
}

fn u32_at(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}

/// A zero-terminated ASCII name of at most `length` bytes.
fn name_at(b: &[u8], o: usize, length: usize) -> String {
    b[o..o + length].iter().take_while(|&&c| c != 0).map(|&c| char::from(c)).collect()
}

/// A time, or now when the field is empty (some tools leave it so).
fn time_at(b: &[u8], o: usize) -> Tod {
    let t = Tod::read(&b[o..o + 8]);
    if t.is_date() { t } else { Tod::now() }
}

fn entry(name: &str, mode: u16, length: u32, created: Tod, modified: Tod) -> Entry {
    Entry {
        mode,
        length,
        created,
        cluster: 0,
        parent_entry: 0,
        modified,
        attr: 0,
        name: name.into(),
    }
}

fn file(name: String, data: Vec<u8>, created: Tod, modified: Tod) -> (Entry, Vec<u8>) {
    (entry(&name, FILE_MODE, data.len() as u32, created, modified), data)
}

/// Bytes read in order, failing past the end.
struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
    what: &'static str,
}

impl<'a> Reader<'a> {
    fn new(bytes: &'a [u8], what: &'static str) -> Self {
        Self { bytes, at: 0, what }
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], CardError> {
        match self.bytes.get(self.at..self.at.saturating_add(n)) {
            Some(part) => {
                self.at += n;
                Ok(part)
            }
            None => error(format!("this {} file ends early", self.what)),
        }
    }

    fn u32(&mut self) -> Result<u32, CardError> {
        Ok(u32_at(self.take(4)?, 0))
    }
}

/// The save file formats, by the first bytes that tell them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    /// EMS / uLaunchELF.
    Psu,
    /// Action Replay Max.
    Max,
    /// CodeBreaker.
    Cbs,
    /// SharkPort / X-Port.
    SharkPort,
    /// A PS3 export.
    Psv,
}

/// The format of a save file, from its first bytes.
pub fn format_of(bytes: &[u8]) -> Option<Format> {
    if bytes.starts_with(b"Ps2PowerSave") {
        Some(Format::Max)
    } else if bytes.starts_with(b"CFU\0") {
        Some(Format::Cbs)
    } else if bytes.starts_with(b"\x0d\0\0\0SharkPortSave") {
        Some(Format::SharkPort)
    } else if bytes.starts_with(b"\0VSP") {
        Some(Format::Psv)
    } else if bytes.len() >= ENTRY * 3 && u16_at(bytes, 0) & mode::DIR != 0 && bytes[0x40] != 0 {
        // A .psu starts with its folder's directory entry.
        Some(Format::Psu)
    } else {
        None
    }
}

/// Reads a save file of any of the formats.
pub fn read(bytes: &[u8]) -> Result<Save, CardError> {
    match format_of(bytes) {
        Some(Format::Psu) => read_psu(bytes),
        Some(Format::Max) => read_max(bytes),
        Some(Format::Cbs) => read_cbs(bytes),
        Some(Format::SharkPort) => read_sharkport(bytes),
        Some(Format::Psv) => read_psv(bytes),
        None => error("this is not a PS2 save file (.psu, .max, .cbs, .sps, .xps or .psv)"),
    }
}

// ── .psu ────────────────────────────────────────────────────────────────

/// Reads a `.psu`: the folder's entry, `.` and `..`, then each file's
/// entry and its data padded to 1 KiB.
pub fn read_psu(psu: &[u8]) -> Result<Save, CardError> {
    if psu.len() < ENTRY * 3 {
        return error("this .psu file is too short");
    }
    let head = Entry::parse(&psu[..ENTRY]);
    if !head.is_dir() || head.name.is_empty() || head.length < 2 {
        return error("this is not a .psu save (its first entry is not a folder)");
    }
    let mut at = ENTRY * 3;
    let mut files = Vec::new();
    for i in 0..head.length - 2 {
        let Some(raw) = psu.get(at..at + ENTRY) else { return error("the .psu file ends early") };
        let f = Entry::parse(raw);
        at += ENTRY;
        if !f.is_file() {
            return error(format!("entry {} of the .psu is not a file", i + 1));
        }
        let Some(data) = psu.get(at..at + f.length as usize) else {
            return error(format!("{} in the .psu is cut short", f.name));
        };
        at += (f.length as usize).div_ceil(1024) * 1024;
        files.push(file(f.name.clone(), data.to_vec(), f.created, f.modified));
    }
    let folder = entry(&head.name, DIR_MODE, 0, head.created, head.modified);
    Ok(Save { entry: folder, files })
}

/// Writes a save as a `.psu`.
pub fn write_psu(save: &Save) -> Vec<u8> {
    let (created, modified) = (save.entry.created, save.entry.modified);
    let parent =
        mode::DIR | mode::EXISTS | mode::WRITE | mode::EXECUTE | mode::BIT_0400 | mode::HIDDEN;
    let mut out = Vec::new();
    let count = save.files.len() as u32 + 2;
    out.extend(entry(&save.entry.name, DIR_MODE, count, created, modified).pack());
    out.extend(entry(".", DIR_MODE, 0, created, modified).pack());
    out.extend(entry("..", parent, 0, created, modified).pack());
    for (f, data) in &save.files {
        out.extend(entry(&f.name, FILE_MODE, data.len() as u32, f.created, f.modified).pack());
        out.extend(data);
        out.resize(out.len() + data.len().next_multiple_of(1024) - data.len(), 0);
    }
    out
}

// ── Action Replay Max (.max) ────────────────────────────────────────────

fn read_max(bytes: &[u8]) -> Result<Save, CardError> {
    let mut r = Reader::new(bytes, ".max");
    let head = r.take(0x5c)?;
    let folder = name_at(head, 16, 32);
    let (compressed, count, length) = (u32_at(head, 80), u32_at(head, 84), u32_at(head, 88));
    // Some saves give the uncompressed size where the compressed one belongs.
    let body = if compressed == length {
        &bytes[0x5c..]
    } else {
        r.take((compressed as usize).saturating_sub(4))?
    };
    let data = lzari_decode(body, length as usize);
    let now = Tod::now();
    let mut files = Vec::new();
    let mut at = 0;
    for _ in 0..count {
        if at + 36 > data.len() {
            return error("this .max file ends early");
        }
        let size = u32_at(&data, at) as usize;
        let name = name_at(&data, at + 4, 32);
        at += 36;
        let Some(part) = data.get(at..at + size) else {
            return error(format!("{name} in the .max is cut short"));
        };
        files.push(file(name, part.to_vec(), now, now));
        at = (at + size + 8).div_ceil(16) * 16 - 8;
    }
    Ok(Save { entry: entry(&folder, DIR_MODE, 0, now, now), files })
}

const HIST_LEN: usize = 4096;
const MIN_MATCH: usize = 3;
const MAX_MATCH: usize = 60;
const Q1: u64 = 1 << 15;
const Q2: u64 = Q1 * 2;
const Q3: u64 = Q1 * 3;
const Q4: u64 = Q1 * 4;
const MAX_CUM: u64 = Q1 - 1;
const MAX_CHAR: usize = 256 + MAX_MATCH - MIN_MATCH + 1;

/// Okumura's LZARI (a 4 KiB window, adaptive arithmetic coding of
/// characters and match positions), as `.max` uses: `length` bytes out.
pub fn lzari_decode(src: &[u8], length: usize) -> Vec<u8> {
    struct Bits<'a> {
        src: &'a [u8],
        bit: usize,
    }
    impl Bits<'_> {
        fn next(&mut self) -> u64 {
            let byte = self.src.get(self.bit >> 3).copied().unwrap_or(0);
            let v = (byte >> (7 - (self.bit & 7))) & 1;
            self.bit += 1;
            u64::from(v)
        }
    }
    let mut bits = Bits { src, bit: 0 };
    // The character model: cumulative frequencies, sym_cum[MAX_CHAR] the total.
    let mut sym_cum: Vec<u64> = (0..=MAX_CHAR as u64).collect();
    let mut sym_freq = vec![1u64; MAX_CHAR + 1];
    sym_freq[0] = 0;
    let mut symbol_to_char: Vec<usize> = (0..=MAX_CHAR).map(|i| i.saturating_sub(1)).collect();
    let mut position_cum = vec![0u64; HIST_LEN + 1];
    let mut a = 0;
    for i in (1..=HIST_LEN).rev() {
        a += 10_000 / (200 + i as u64);
        position_cum[i - 1] = a;
    }
    let (mut low, mut high, mut code) = (0u64, Q4, 0u64);
    for _ in 0..17 {
        code = code * 2 + bits.next();
    }
    let renormalize = |low: &mut u64, high: &mut u64, code: &mut u64, bits: &mut Bits<'_>| loop {
        if *low < Q2 {
            if *low < Q1 || *high > Q3 {
                if *high > Q2 {
                    return;
                }
            } else {
                *low -= Q1;
                *code = code.saturating_sub(Q1);
                *high -= Q1;
            }
        } else {
            *low -= Q2;
            *code = code.saturating_sub(Q2);
            *high -= Q2;
        }
        *low *= 2;
        *high *= 2;
        *code = *code * 2 + bits.next();
    };

    let mut out = Vec::with_capacity(length);
    let mut history = [0u8; HIST_LEN];
    history[..HIST_LEN - MAX_MATCH].fill(b' ');
    let mut hist = HIST_LEN - MAX_MATCH;
    while out.len() < length {
        // A character (or a match length).
        let range = high - low;
        let total = sym_cum[MAX_CHAR];
        let n = ((code.saturating_sub(low) + 1) * total - 1) / range;
        let (mut lo, mut hi) = (1, MAX_CHAR + 1);
        while lo < hi {
            let mid = (lo + hi) >> 1;
            if sym_cum[mid] <= n {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        let i = lo.min(MAX_CHAR);
        high = low + sym_cum[i] * range / total;
        low += sym_cum[i - 1] * range / total;
        let symbol = MAX_CHAR + 1 - i;
        renormalize(&mut low, &mut high, &mut code, &mut bits);
        let ch = symbol_to_char[symbol];
        // Update the model.
        if sym_cum[MAX_CHAR] >= MAX_CUM {
            let mut c = 0;
            for k in (1..=MAX_CHAR).rev() {
                sym_cum[MAX_CHAR - k] = c;
                sym_freq[k] = (sym_freq[k] + 1) >> 1;
                c += sym_freq[k];
            }
            sym_cum[MAX_CHAR] = c;
        }
        let freq = sym_freq[symbol];
        let mut to = symbol;
        while sym_freq[to - 1] == freq {
            to -= 1;
        }
        if to != symbol {
            symbol_to_char.swap(to, symbol);
        }
        sym_freq[to] = freq + 1;
        for c in &mut sym_cum[MAX_CHAR - to + 1..=MAX_CHAR] {
            *c += 1;
        }

        if ch < 0x100 {
            out.push(ch as u8);
            history[hist] = ch as u8;
            hist = (hist + 1) % HIST_LEN;
            continue;
        }
        // A match: its position in the window.
        let range = high - low;
        let total = position_cum[0];
        let x = ((code.saturating_sub(low) + 1) * total - 1) / range;
        let (mut c, mut s) = (1, HIST_LEN);
        loop {
            let m = (s + c) >> 1;
            if position_cum[m] <= x {
                s = m;
            } else {
                c = m + 1;
            }
            if c >= s {
                break;
            }
        }
        let pos = c - 1;
        high = low + position_cum[pos] * range / total;
        low += position_cum[pos + 1] * range / total;
        renormalize(&mut low, &mut high, &mut code, &mut bits);
        let base = (hist + HIST_LEN - pos - 1) % HIST_LEN;
        for k in 0..ch - 0x100 + MIN_MATCH {
            if out.len() >= length {
                break;
            }
            let v = history[(base + k) % HIST_LEN];
            out.push(v);
            history[hist] = v;
            hist = (hist + 1) % HIST_LEN;
        }
    }
    out
}

// ── CodeBreaker (.cbs) ──────────────────────────────────────────────────

/// The RC4 state CodeBreaker saves are encrypted with (the permutation
/// itself, with no key schedule).
const CBS_RC4: [u8; 256] = [
    0x5f, 0x1f, 0x85, 0x6f, 0x31, 0xaa, 0x3b, 0x18, 0x21, 0xb9, 0xce, 0x1c, 0x07, 0x4c, 0x9c, 0xb4,
    0x81, 0xb8, 0xef, 0x98, 0x59, 0xae, 0xf9, 0x26, 0xe3, 0x80, 0xa3, 0x29, 0x2d, 0x73, 0x51, 0x62,
    0x7c, 0x64, 0x46, 0xf4, 0x34, 0x1a, 0xf6, 0xe1, 0xba, 0x3a, 0x0d, 0x82, 0x79, 0x0a, 0x5c, 0x16,
    0x71, 0x49, 0x8e, 0xac, 0x8c, 0x9f, 0x35, 0x19, 0x45, 0x94, 0x3f, 0x56, 0x0c, 0x91, 0x00, 0x0b,
    0xd7, 0xb0, 0xdd, 0x39, 0x66, 0xa1, 0x76, 0x52, 0x13, 0x57, 0xf3, 0xbb, 0x4e, 0xe5, 0xdc, 0xf0,
    0x65, 0x84, 0xb2, 0xd6, 0xdf, 0x15, 0x3c, 0x63, 0x1d, 0x89, 0x14, 0xbd, 0xd2, 0x36, 0xfe, 0xb1,
    0xca, 0x8b, 0xa4, 0xc6, 0x9e, 0x67, 0x47, 0x37, 0x42, 0x6d, 0x6a, 0x03, 0x92, 0x70, 0x05, 0x7d,
    0x96, 0x2f, 0x40, 0x90, 0xc4, 0xf1, 0x3e, 0x3d, 0x01, 0xf7, 0x68, 0x1e, 0xc3, 0xfc, 0x72, 0xb5,
    0x54, 0xcf, 0xe7, 0x41, 0xe4, 0x4d, 0x83, 0x55, 0x12, 0x22, 0x09, 0x78, 0xfa, 0xde, 0xa7, 0x06,
    0x08, 0x23, 0xbf, 0x0f, 0xcc, 0xc1, 0x97, 0x61, 0xc5, 0x4a, 0xe6, 0xa0, 0x11, 0xc2, 0xea, 0x74,
    0x02, 0x87, 0xd5, 0xd1, 0x9d, 0xb7, 0x7e, 0x38, 0x60, 0x53, 0x95, 0x8d, 0x25, 0x77, 0x10, 0x5e,
    0x9b, 0x7f, 0xd8, 0x6e, 0xda, 0xa2, 0x2e, 0x20, 0x4f, 0xcd, 0x8f, 0xcb, 0xbe, 0x5a, 0xe0, 0xed,
    0x2c, 0x9a, 0xd4, 0xe2, 0xaf, 0xd0, 0xa9, 0xe8, 0xad, 0x7a, 0xbc, 0xa8, 0xf2, 0xee, 0xeb, 0xf5,
    0xa6, 0x99, 0x28, 0x24, 0x6c, 0x2b, 0x75, 0x5d, 0xf8, 0xd3, 0x86, 0x17, 0xfb, 0xc0, 0x7b, 0xb3,
    0x58, 0xdb, 0xc7, 0x4b, 0xff, 0x04, 0x50, 0xe9, 0x88, 0x69, 0xc9, 0x2a, 0xab, 0xfd, 0x5b, 0x1b,
    0x8a, 0xd9, 0xec, 0x27, 0x44, 0x0e, 0x33, 0xc8, 0x6b, 0x93, 0x32, 0x48, 0xb6, 0x30, 0x43, 0xa5,
];

/// RC4 from CodeBreaker's state (encrypting and decrypting are the same).
pub fn cbs_crypt(data: &[u8]) -> Vec<u8> {
    let mut s = CBS_RC4;
    let mut j = 0u8;
    data.iter()
        .enumerate()
        .map(|(k, &b)| {
            let i = ((k + 1) & 0xff) as u8;
            j = j.wrapping_add(s[usize::from(i)]);
            s.swap(usize::from(i), usize::from(j));
            b ^ s[usize::from(s[usize::from(i)].wrapping_add(s[usize::from(j)]))]
        })
        .collect()
}

fn read_cbs(bytes: &[u8]) -> Result<Save, CardError> {
    let mut r = Reader::new(bytes, ".cbs");
    r.take(8)?;
    let header = r.u32()? as usize;
    if header < 92 + 32 || header > bytes.len() {
        return error("this .cbs file's header is too short");
    }
    let head = &bytes[..header];
    let folder = name_at(head, 20, 32);
    let (created, modified) = (time_at(head, 52), time_at(head, 60));
    let body = miniz_oxide::inflate::decompress_to_vec_zlib(&cbs_crypt(&bytes[header..]))
        .map_err(|_| CardError("this .cbs file's data does not unpack".into()))?;
    let mut files = Vec::new();
    let mut at = 0;
    while at < body.len() {
        if at + 64 > body.len() {
            return error("this .cbs file ends early");
        }
        let size = u32_at(&body, at + 16) as usize;
        let mode = u16_at(&body, at + 20);
        let name = name_at(&body, at + 32, 32);
        if mode & mode::FILE == 0 {
            return error(format!("{folder} has a folder inside it; only files can be imported"));
        }
        let Some(data) = body.get(at + 64..at + 64 + size) else {
            return error(format!("{name} in the .cbs is cut short"));
        };
        files.push(file(name, data.to_vec(), time_at(&body, at), time_at(&body, at + 8)));
        at += 64 + size;
    }
    Ok(Save { entry: entry(&folder, DIR_MODE, 0, created, modified), files })
}

// ── SharkPort / X-Port (.sps, .xps) ─────────────────────────────────────

fn read_sharkport(bytes: &[u8]) -> Result<Save, CardError> {
    struct Head {
        name: String,
        length: u32,
        mode: u16,
        created: Tod,
        modified: Tod,
    }
    let mut r = Reader::new(bytes, "SharkPort");
    r.take(17 + 4)?;
    for _ in 0..3 {
        // The folder name, the date and the comment.
        let n = r.u32()? as usize;
        r.take(n)?;
    }
    r.u32()?; // The length of what follows.
    let head = |r: &mut Reader<'_>| -> Result<Head, CardError> {
        let length = usize::from(u16_at(&bytes[r.at..], 0));
        if length < 98 {
            return error("this SharkPort file has a header too short");
        }
        let h = r.take(length)?;
        Ok(Head {
            name: name_at(h, 2, 64),
            length: u32_at(h, 66),
            // Modes are stored byte-swapped.
            mode: u16::from_be_bytes([h[0x4e], h[0x4f]]),
            created: time_at(h, 82),
            modified: time_at(h, 90),
        })
    };
    if r.at + 2 > bytes.len() {
        return error("this SharkPort file ends early");
    }
    let dir = head(&mut r)?;
    if dir.mode & mode::DIR == 0 || dir.length < 2 {
        return error("this SharkPort file's folder entry is broken");
    }
    let mut files = Vec::new();
    for _ in 0..dir.length - 2 {
        if r.at + 2 > bytes.len() {
            return error("this SharkPort file ends early");
        }
        let f = head(&mut r)?;
        if f.mode & mode::FILE == 0 {
            return error(format!(
                "{} has a folder inside it; only files can be imported",
                dir.name
            ));
        }
        let data = r.take(f.length as usize)?.to_vec();
        files.push(file(f.name, data, f.created, f.modified));
    }
    Ok(Save { entry: entry(&dir.name, DIR_MODE, 0, dir.created, dir.modified), files })
}

// ── PS3 exports (.psv) ──────────────────────────────────────────────────

fn read_psv(bytes: &[u8]) -> Result<Save, CardError> {
    let mut r = Reader::new(bytes, ".psv");
    let head = r.take(64)?;
    if u32_at(head, 4) != 0 {
        return error("this .psv file is a version this does not read");
    }
    match u32_at(head, 60) {
        2 => {}
        1 => return error("this .psv holds a PS1 save; only PS2 saves go on a PS2 memory card"),
        _ => return error("this .psv holds neither a PS1 nor a PS2 save"),
    }
    let count = u32_at(r.take(40)?, 36);
    let info = |r: &mut Reader<'_>| -> Result<(Tod, Tod, u32, u32, String), CardError> {
        let b = r.take(56)?;
        Ok((time_at(b, 0), time_at(b, 8), u32_at(b, 16), u32_at(b, 20), name_at(b, 24, 32)))
    };
    let (created, modified, _, dir_mode, folder) = info(&mut r)?;
    if dir_mode & u32::from(mode::DIR) == 0 {
        return error("this .psv file's folder entry is broken");
    }
    let mut files = Vec::new();
    for _ in 0..count {
        let (created, modified, size, mode_bits, name) = info(&mut r)?;
        let offset = r.u32()? as usize;
        if mode_bits & u32::from(mode::DIR) != 0 {
            return error(format!("{folder} has a folder inside it; only files can be imported"));
        }
        let Some(data) = bytes.get(offset..offset + size as usize) else {
            return error(format!("{name} in the .psv is cut short"));
        };
        files.push(file(name, data.to_vec(), created, modified));
    }
    Ok(Save { entry: entry(&folder, DIR_MODE, 0, created, modified), files })
}

// ── icon.sys ────────────────────────────────────────────────────────────

/// A save's title from its `icon.sys`: two Shift-JIS lines, split at a
/// byte offset. Full-width Latin letters, digits and punctuation (what
/// most titles use) read as plain ones; other characters as `·`.
pub fn icon_title(icon_sys: &[u8]) -> Option<String> {
    if icon_sys.len() < 0xc0 + 68 || !icon_sys.starts_with(b"PS2D") {
        return None;
    }
    let raw = &icon_sys[0xc0..0xc0 + 68];
    let mut end = 0;
    while end + 1 < raw.len() && (raw[end] != 0 || raw[end + 1] != 0) {
        end += 2;
    }
    let split = usize::from(u16_at(icon_sys, 6)).min(end);
    let lines: Vec<String> = [&raw[..split], &raw[split..end]]
        .iter()
        .map(|b| shift_jis_text(b))
        .filter(|l| !l.is_empty())
        .collect();
    (!lines.is_empty()).then(|| lines.join(" "))
}

fn shift_jis_text(b: &[u8]) -> String {
    let mut out = String::new();
    let mut i = 0;
    while i < b.len() && b[i] != 0 {
        let c = b[i];
        if c < 0x80 {
            out.push(char::from(c));
            i += 1;
            continue;
        }
        let Some(&d) = b.get(i + 1) else { break };
        let code = u16::from_be_bytes([c, d]);
        out.push(match code {
            0x8140 => ' ',
            0x824f..=0x8258 => char::from(b'0' + (code - 0x824f) as u8),
            0x8260..=0x8279 => char::from(b'A' + (code - 0x8260) as u8),
            0x8281..=0x829a => char::from(b'a' + (code - 0x8281) as u8),
            0x8141 => ',',
            0x8142 | 0x8144 => '.',
            0x8146 => ':',
            0x8147 => ';',
            0x8148 => '?',
            0x8149 => '!',
            0x815b..=0x815d => '-',
            0x815e => '/',
            0x8165 | 0x8166 => '\'',
            0x8167 | 0x8168 => '"',
            0x8169 => '(',
            0x816a => ')',
            0x816d => '[',
            0x816e => ']',
            0x817b => '+',
            0x8181 => '=',
            0x8193 => '%',
            0x8194 => '#',
            0x8195 => '&',
            0x8196 => '*',
            0x8197 => '@',
            _ => '·',
        });
        i += 2;
    }
    out.trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: Tod = Tod { second: 5, minute: 4, hour: 3, day: 2, month: 1, year: 2026 };

    fn sample() -> Save {
        Save {
            entry: entry("BASLUS-21000SAVE", DIR_MODE, 0, NOW, NOW),
            files: vec![
                file("icon.sys".into(), vec![1; 964], NOW, NOW),
                file("data".into(), (0..3000).map(|i| i as u8).collect(), NOW, NOW),
                file("empty".into(), Vec::new(), NOW, NOW),
            ],
        }
    }

    #[test]
    fn psu_round_trips() {
        let psu = write_psu(&sample());
        assert_eq!(psu.len(), 512 * 3 + (512 + 1024) + (512 + 3072) + 512);
        assert_eq!(format_of(&psu), Some(Format::Psu));
        let back = read(&psu).unwrap();
        assert_eq!(back.entry.name, "BASLUS-21000SAVE");
        let files: Vec<(&str, &[u8])> =
            back.files.iter().map(|(e, d)| (e.name.as_str(), d.as_slice())).collect();
        let want = sample();
        let want: Vec<(&str, &[u8])> =
            want.files.iter().map(|(e, d)| (e.name.as_str(), d.as_slice())).collect();
        assert_eq!(files, want);
        assert_eq!(back.files[1].0.created, NOW);
    }

    #[test]
    fn cbs_rc4_is_its_own_inverse() {
        let data: Vec<u8> = (0..600).map(|i| (i * 7) as u8).collect();
        let once = cbs_crypt(&data);
        assert_ne!(once, data);
        assert_eq!(cbs_crypt(&once), data);
    }

    #[test]
    fn a_cbs_file_unpacks() {
        // A header (CFU, its length, the folder name and times), then
        // RC4(zlib(file header + data)).
        let mut body = vec![0u8; 64];
        NOW.write(&mut body[0..8]);
        NOW.write(&mut body[8..16]);
        body[16..20].copy_from_slice(&5u32.to_le_bytes());
        body[20..22].copy_from_slice(&FILE_MODE.to_le_bytes());
        body[32..36].copy_from_slice(b"data");
        body.extend(b"hello");
        let mut cbs = vec![0u8; 0x128];
        cbs[..4].copy_from_slice(b"CFU\0");
        cbs[8..12].copy_from_slice(&0x128u32.to_le_bytes());
        cbs[20..29].copy_from_slice(b"BASLUS-01");
        NOW.write(&mut cbs[52..60]);
        NOW.write(&mut cbs[60..68]);
        cbs.extend(cbs_crypt(&miniz_oxide::deflate::compress_to_vec_zlib(&body, 6)));
        let save = read(&cbs).unwrap();
        assert_eq!(save.entry.name, "BASLUS-01");
        assert_eq!(save.files.len(), 1);
        assert_eq!(
            (save.files[0].0.name.as_str(), save.files[0].1.as_slice()),
            ("data", &b"hello"[..])
        );
    }

    /// A two-file save compressed by mymc+'s LZARI encoder (`lzari.py`),
    /// to check the decoder against.
    const MAX_FIXTURE: &str = "UHMyUG93ZXJTYXZlAAAAAEJBU0xVUy0xMjM0NVRFU1QAAAAAAAAAAAAAAAAAAAAAVGVzdAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAACMAQAAAgAAADgGAAD//Vh/Glf7jbNhpgZHf9gTMP/fSFfUlMoJhqGbq6v629o6WzKHlHSVQA8iLFEHA1z5CfyyRENeaTXYZvuH7X+8psMeAkqmhBXyhbhJO2PHCT6g8EfUOZvzFLYfoj6sMD2MZ2D4I1m4gJvB40yn1j15SZfoy3KVDShIgoHDRWkBkVNlCsTeZCuZV7MfvwJ66GGDfrR/pB18aqWzVX43+3pAFvsctAlHtxdN/YATzsrshR4xitUXXCZD4yzrWH0RGANQhJOtQTxNX4vHokCoE8TToL3U8WdG7U9RXwfs9shOSSkQnQ2NNWlXcVs5wofMurB0L9x4l8SFHtZrMvepSHsXIbUeABSARjFCImDnvonpRY8mJmQgstLNk1q88vK6EGMZhlTcXHtbpabx56xCJYiav1u0fq9OwEvWLhV6CaR6YboAH9tqBMtSSQLmzuhufnQOmBBOu2ZjUxLbxZbJyfWr8eB9QODdG92BG/A4utkrHA04/Dxca78VJzqF6Dl+iW0AuU/z99+3QA==";

    fn base64(text: &str) -> Vec<u8> {
        let value = |c: u8| match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            _ => 63,
        };
        let digits: Vec<u8> = text.bytes().filter(|&c| c != b'=').map(value).collect();
        digits
            .chunks(4)
            .flat_map(|q| {
                let n =
                    q.iter().enumerate().fold(0u32, |n, (i, &d)| n | u32::from(d) << (18 - 6 * i));
                n.to_be_bytes()[1..q.len()].to_vec()
            })
            .collect()
    }

    #[test]
    fn max_saves_unpack() {
        let max = base64(MAX_FIXTURE);
        assert_eq!(format_of(&max), Some(Format::Max));
        let save = read(&max).unwrap();
        assert_eq!(save.entry.name, "BASLUS-12345TEST");
        let sizes: Vec<(&str, usize)> =
            save.files.iter().map(|(e, d)| (e.name.as_str(), d.len())).collect();
        assert_eq!(sizes, [("icon.sys", 768), ("DATA", 740)]);
        assert!(save.files[0].1[..256].iter().enumerate().all(|(i, &b)| b == i as u8));
        assert_eq!(&save.files[1].1[..22], b"hello save hello save ");
        assert_eq!(save.files[1].1[739], 7);
    }

    #[test]
    fn lzari_reads_what_it_is_given() {
        // Zero bits decode as the first character the model ranks: what
        // matters here is that a stream of any bits gives the length asked
        // for without running off either end.
        let out = lzari_decode(&[0u8; 64], 300);
        assert_eq!(out.len(), 300);
        let out = lzari_decode(&[0xa5; 16], 1000);
        assert_eq!(out.len(), 1000);
    }

    #[test]
    fn titles_read_full_width_text() {
        let mut icon = vec![0u8; 0x104];
        icon[..4].copy_from_slice(b"PS2D");
        // "SOCOM II" then "Save", split after the first line's bytes.
        let line1 = [
            0x82, 0x72, 0x82, 0x6e, 0x82, 0x62, 0x82, 0x6e, 0x82, 0x6c, 0x81, 0x40, 0x82, 0x68,
            0x82, 0x68,
        ];
        let line2 = [0x82, 0x72, 0x82, 0x81, 0x82, 0x96, 0x82, 0x85];
        icon[0xc0..0xc0 + 16].copy_from_slice(&line1);
        icon[0xd0..0xd0 + 8].copy_from_slice(&line2);
        icon[6..8].copy_from_slice(&16u16.to_le_bytes());
        assert_eq!(icon_title(&icon).as_deref(), Some("SOCOM II Save"));
        assert_eq!(icon_title(b"nope"), None);
    }

    #[test]
    fn other_files_are_refused() {
        assert!(read(b"hello, this is not a save").is_err());
        assert_eq!(format_of(b"Ps2PowerSave...."), Some(Format::Max));
        assert_eq!(format_of(b"\0VSP...."), Some(Format::Psv));
    }
}
