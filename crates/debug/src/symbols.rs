//! Names for addresses: the [`SymbolMap`], filled from ELF symbol tables
//! ([`elf_symbols`]) and from what clients push (Code Designer's label
//! sets).
//!
//! Addresses are normalized ([`ps2_analysis::address::normalize`]): every
//! alias of an address has the same symbols. Each address keeps one symbol
//! per source; a client's name wins over the ELF's.

use std::collections::BTreeMap;

use ps2_analysis::address::normalize;

/// The source ELF symbols are loaded under.
pub const ELF_SOURCE: &str = "elf";

/// What a symbol names.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SymbolKind {
    /// Code: a function's entry point.
    Function,
    /// Data: a variable or table.
    Object,
    /// A plain label (no size or type known).
    Label,
}

/// A name for an address.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Symbol {
    /// The name.
    pub name: String,
    /// Bytes it covers (0: unknown, the address alone).
    pub size: u32,
    /// What it names.
    pub kind: SymbolKind,
    /// Where it came from: [`ELF_SOURCE`], or the name a client pushed it
    /// under (a label set).
    pub source: String,
}

/// Symbols by address.
#[derive(Clone, Debug, Default)]
pub struct SymbolMap {
    /// Per normalized address, one symbol per source.
    symbols: BTreeMap<u32, Vec<Symbol>>,
}

/// The symbol a lookup found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Found<'a> {
    /// Its (normalized) address.
    pub address: u32,
    /// The symbol.
    pub symbol: &'a Symbol,
    /// How far into it the looked-up address is.
    pub offset: u32,
}

/// The symbol a display shows when several sources name an address: the
/// last pushed by a client, else the ELF's.
fn preferred(symbols: &[Symbol]) -> Option<&Symbol> {
    symbols.iter().rev().find(|s| s.source != ELF_SOURCE).or_else(|| symbols.last())
}

impl SymbolMap {
    /// An empty map.
    pub fn new() -> Self {
        Self::default()
    }

    /// Addresses with at least one symbol.
    pub fn len(&self) -> usize {
        self.symbols.len()
    }

    /// Whether there are no symbols.
    pub fn is_empty(&self) -> bool {
        self.symbols.is_empty()
    }

    /// Names `address`, replacing what `symbol.source` named it before.
    pub fn insert(&mut self, address: u32, symbol: Symbol) {
        let entry = self.symbols.entry(normalize(address, false)).or_default();
        entry.retain(|s| s.source != symbol.source);
        entry.push(symbol);
    }

    /// Removes `source`'s symbol at `address` (every source's with `None`).
    /// Returns whether there was one.
    pub fn remove(&mut self, address: u32, source: Option<&str>) -> bool {
        let at = normalize(address, false);
        let Some(entry) = self.symbols.get_mut(&at) else { return false };
        let before = entry.len();
        entry.retain(|s| source.is_some_and(|source| s.source != source));
        let removed = entry.len() != before;
        if entry.is_empty() {
            self.symbols.remove(&at);
        }
        removed
    }

    /// Removes every symbol from `source`; returns how many.
    pub fn clear_source(&mut self, source: &str) -> usize {
        let mut removed = 0;
        self.symbols.retain(|_, entry| {
            let before = entry.len();
            entry.retain(|s| s.source != source);
            removed += before - entry.len();
            !entry.is_empty()
        });
        removed
    }

    /// The symbol shown for exactly `address`.
    pub fn at(&self, address: u32) -> Option<&Symbol> {
        preferred(self.symbols.get(&normalize(address, false))?)
    }

    /// Every source's symbol at `address`.
    pub fn all_at(&self, address: u32) -> &[Symbol] {
        self.symbols.get(&normalize(address, false)).map_or(&[], Vec::as_slice)
    }

    /// The symbol covering `address`: one at it, or the nearest before it
    /// whose size reaches it.
    pub fn lookup(&self, address: u32) -> Option<Found<'_>> {
        let at = normalize(address, false);
        let (&start, symbols) = self.symbols.range(..=at).next_back()?;
        let symbol = preferred(symbols)?;
        let offset = at - start;
        if offset == 0 {
            return Some(Found { address: start, symbol, offset });
        }
        // A sized symbol from any source covers it.
        let sized =
            symbols.iter().filter(|s| offset < s.size).max_by_key(|s| s.source != ELF_SOURCE)?;
        Some(Found { address: start, symbol: sized, offset })
    }

    /// Addresses named `name` (any source), in order.
    pub fn find(&self, name: &str) -> Vec<u32> {
        self.symbols
            .iter()
            .filter(|(_, symbols)| symbols.iter().any(|s| s.name == name))
            .map(|(&address, _)| address)
            .collect()
    }

    /// The shown symbol of each address from `from` on, in order.
    pub fn iter_from(&self, from: u32) -> impl Iterator<Item = (u32, &Symbol)> {
        self.symbols
            .range(normalize(from, false)..)
            .filter_map(|(&address, symbols)| Some((address, preferred(symbols)?)))
    }
}

/// Why an ELF's symbols could not be read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ElfSymbolsError {
    /// Not a little-endian 32-bit ELF.
    NotElf32,
    /// A header, section or entry runs past the end of the file.
    Truncated,
}

impl std::fmt::Display for ElfSymbolsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::NotElf32 => "not a little-endian 32-bit ELF file",
            Self::Truncated => "the ELF file is truncated",
        })
    }
}

impl std::error::Error for ElfSymbolsError {}

fn u16_at(file: &[u8], at: usize) -> Result<u16, ElfSymbolsError> {
    let bytes = file.get(at..at + 2).ok_or(ElfSymbolsError::Truncated)?;
    Ok(u16::from_le_bytes([bytes[0], bytes[1]]))
}

fn u32_at(file: &[u8], at: usize) -> Result<u32, ElfSymbolsError> {
    let bytes = file.get(at..at + 4).ok_or(ElfSymbolsError::Truncated)?;
    Ok(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

/// The function, object and label symbols of an ELF file's symbol tables
/// (`.symtab`, `.dynsym`), at their addresses, under [`ELF_SOURCE`].
/// Undefined, section and file symbols are left out. A stripped ELF has
/// none.
pub fn elf_symbols(file: &[u8]) -> Result<Vec<(u32, Symbol)>, ElfSymbolsError> {
    if file.get(..6) != Some(&[0x7f, b'E', b'L', b'F', 1, 1]) {
        return Err(ElfSymbolsError::NotElf32);
    }
    let section_headers = u32_at(file, 0x20)? as usize;
    let entry_size = usize::from(u16_at(file, 0x2e)?);
    let sections = usize::from(u16_at(file, 0x30)?);
    if sections == 0 {
        return Ok(Vec::new());
    }
    if entry_size < 0x28 {
        return Err(ElfSymbolsError::Truncated);
    }
    let section = |k: usize| -> Result<(u32, usize, usize, usize), ElfSymbolsError> {
        let at = section_headers + k * entry_size;
        // (type, offset, size, link)
        Ok((
            u32_at(file, at + 4)?,
            u32_at(file, at + 0x10)? as usize,
            u32_at(file, at + 0x14)? as usize,
            u32_at(file, at + 0x18)? as usize,
        ))
    };
    let mut out = Vec::new();
    for k in 0..sections {
        let (kind, offset, size, link) = section(k)?;
        // SHT_SYMTAB, SHT_DYNSYM
        if kind != 2 && kind != 11 {
            continue;
        }
        let (_, names_at, names_size, _) = section(link)?;
        let names = file.get(names_at..names_at + names_size).ok_or(ElfSymbolsError::Truncated)?;
        let table = file.get(offset..offset + size).ok_or(ElfSymbolsError::Truncated)?;
        for entry in table.chunks_exact(16) {
            let name_at = u32_at(entry, 0)? as usize;
            let value = u32_at(entry, 4)?;
            let length = u32_at(entry, 8)?;
            let info = entry[12];
            let index = u16_at(entry, 14)?;
            let kind = match info & 0xf {
                0 => SymbolKind::Label,
                1 => SymbolKind::Object,
                2 => SymbolKind::Function,
                _ => continue, // sections, files, TLS
            };
            if index == 0 || name_at == 0 {
                continue; // undefined, or unnamed
            }
            let Some(name) = names.get(name_at..).and_then(|n| n.split(|&b| b == 0).next()) else {
                continue;
            };
            if name.is_empty() {
                continue;
            }
            let name = String::from_utf8_lossy(name).into_owned();
            out.push((value, Symbol { name, size: length, kind, source: ELF_SOURCE.into() }));
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn label(name: &str, size: u32, source: &str) -> Symbol {
        Symbol { name: name.into(), size, kind: SymbolKind::Function, source: source.into() }
    }

    #[test]
    fn aliases_share_symbols_and_clients_win() {
        let mut map = SymbolMap::new();
        map.insert(0x0010_0000, label("main", 0x40, ELF_SOURCE));
        assert_eq!(map.at(0x8010_0000).unwrap().name, "main");
        map.insert(0xa010_0000, label("game_main", 0, "labels"));
        assert_eq!(map.at(0x0010_0000).unwrap().name, "game_main");
        assert_eq!(map.all_at(0x0010_0000).len(), 2);
        assert_eq!(map.clear_source("labels"), 1);
        assert_eq!(map.at(0x0010_0000).unwrap().name, "main");
    }

    #[test]
    fn lookups_find_the_covering_symbol() {
        let mut map = SymbolMap::new();
        map.insert(0x0010_0000, label("main", 0x40, ELF_SOURCE));
        map.insert(0x0010_0100, label("tick", 0, "labels"));
        let found = map.lookup(0x8010_0010).unwrap();
        assert_eq!(
            (found.address, found.symbol.name.as_str(), found.offset),
            (0x0010_0000, "main", 0x10)
        );
        assert!(map.lookup(0x0010_0040).is_none(), "past main's size");
        assert!(map.lookup(0x0010_0104).is_none(), "labels cover their address only");
        assert_eq!(map.find("tick"), [0x0010_0100]);
        assert!(map.remove(0x0010_0100, Some("labels")));
        assert!(map.at(0x0010_0100).is_none());
    }

    /// A minimal ELF: null section, `.symtab` and `.strtab`.
    fn elf(symbols: &[(&str, u32, u32, u8, u16)]) -> Vec<u8> {
        let mut names = vec![0u8];
        let mut table = vec![0u8; 16]; // the null symbol
        for &(name, value, size, info, index) in symbols {
            let at = names.len() as u32;
            names.extend_from_slice(name.as_bytes());
            names.push(0);
            for field in [at, value, size] {
                table.extend_from_slice(&field.to_le_bytes());
            }
            table.extend_from_slice(&[info, 0]);
            table.extend_from_slice(&index.to_le_bytes());
        }
        let mut file = vec![0u8; 0x34];
        file[..6].copy_from_slice(&[0x7f, b'E', b'L', b'F', 1, 1]);
        let table_at = file.len();
        file.extend_from_slice(&table);
        let names_at = file.len();
        file.extend_from_slice(&names);
        let headers_at = file.len();
        let mut header = |kind: u32, offset: usize, size: usize, link: u32| {
            let mut h = vec![0u8; 0x28];
            h[4..8].copy_from_slice(&kind.to_le_bytes());
            h[0x10..0x14].copy_from_slice(&(offset as u32).to_le_bytes());
            h[0x14..0x18].copy_from_slice(&(size as u32).to_le_bytes());
            h[0x18..0x1c].copy_from_slice(&link.to_le_bytes());
            file.extend_from_slice(&h);
        };
        header(0, 0, 0, 0);
        header(2, table_at, table.len(), 2);
        header(3, names_at, names.len(), 0);
        file[0x20..0x24].copy_from_slice(&(headers_at as u32).to_le_bytes());
        file[0x2e..0x30].copy_from_slice(&0x28u16.to_le_bytes());
        file[0x30..0x32].copy_from_slice(&3u16.to_le_bytes());
        file
    }

    #[test]
    fn elf_symbol_tables_are_read() {
        let file = elf(&[
            ("main", 0x0010_0008, 0x40, 0x12, 1), // global function
            ("score", 0x0030_0000, 4, 0x11, 2),   // global object
            ("printf", 0, 0, 0x12, 0),            // undefined: left out
            (".text", 0x0010_0000, 0, 0x03, 1),   // section: left out
        ]);
        let symbols = elf_symbols(&file).unwrap();
        let names: Vec<_> = symbols.iter().map(|(a, s)| (*a, s.name.as_str(), s.kind)).collect();
        assert_eq!(
            names,
            [
                (0x0010_0008, "main", SymbolKind::Function),
                (0x0030_0000, "score", SymbolKind::Object)
            ]
        );
        assert_eq!(elf_symbols(b"not an elf"), Err(ElfSymbolsError::NotElf32));
    }
}
