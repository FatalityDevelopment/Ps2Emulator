//! Folder memory cards, as PCSX2 keeps them: a folder (usually named like
//! `Mcd001.ps2`) holding each save as a folder of its files, so saves can
//! be copied, diffed and kept in git one by one.
//!
//! The card is built when the folder is inserted: a freshly formatted
//! 8 MiB card with every save written into it, as long as they fit. Saving
//! writes the card's saves back into the folder, and removes the folders of
//! saves deleted on the console (only saves that came from the folder or
//! were saved there since; a save that did not fit is never touched).
//!
//! PCSX2's own files start with `_pcsx2_`: `_pcsx2_superblock` (the card's
//! first page) and, in a save's folder, `_pcsx2_index` (YAML: the folder's
//! times under `$ROOT`, each file's order and times under its name, in
//! Unix seconds of the card's date fields read as UTC), and the optional
//! `_pcsx2_meta_directory` and `_pcsx2_meta/<file>` (raw 512-byte
//! directory entries).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::mcfs::{self, Card, DIR_MODE, Entry, FILE_MODE, Save, Tod};
use crate::memcard::MemoryCard;

const PREFIX: &str = "_pcsx2_";
const INDEX: &str = "_pcsx2_index";
const META_DIRECTORY: &str = "_pcsx2_meta_directory";
const META_FILES: &str = "_pcsx2_meta";
const SUPERBLOCK: &str = "_pcsx2_superblock";

/// A folder card, inserted.
#[derive(Debug)]
pub struct Loaded {
    /// The card, holding the folder's saves.
    pub card: MemoryCard,
    /// Saves left out because the card was full.
    pub skipped: Vec<String>,
}

/// One entry of `_pcsx2_index`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct IndexEntry {
    order: Option<u64>,
    created: Option<i64>,
    modified: Option<i64>,
}

fn unquote(s: &str) -> String {
    let s = s.trim();
    if s.len() >= 2 && s.starts_with('"') && s.ends_with('"') {
        let mut out = String::new();
        let mut chars = s[1..s.len() - 1].chars();
        while let Some(c) = chars.next() {
            out.push(if c == '\\' { chars.next().unwrap_or('\\') } else { c });
        }
        out
    } else if s.len() >= 2 && s.starts_with('\'') && s.ends_with('\'') {
        s[1..s.len() - 1].replace("''", "'")
    } else {
        s.to_owned()
    }
}

fn set_field(entry: &mut IndexEntry, key: &str, value: &str) {
    let value = value.trim();
    match key.trim() {
        "order" => entry.order = value.parse().ok(),
        "timeCreated" => entry.created = value.parse().ok(),
        "timeModified" => entry.modified = value.parse().ok(),
        _ => {}
    }
}

/// Reads a `_pcsx2_index`: names (and `$ROOT`, `%ROOT` in old cards) to
/// order and times, in block or flow style. Only that shape is understood.
fn parse_index(text: &str) -> BTreeMap<String, IndexEntry> {
    let mut out = BTreeMap::new();
    let name = |k: &str| if k == "%ROOT" { "$ROOT".to_owned() } else { k.to_owned() };
    if text.trim_start().starts_with('{') {
        // {name: {order: 1, timeCreated: 2}, ...}
        let body = text.trim().trim_start_matches('{');
        for part in body.split('}') {
            let Some((key, fields)) = part.split_once('{') else { continue };
            let key = unquote(key.trim().trim_start_matches(',').trim().trim_end_matches(':'));
            let mut entry = IndexEntry::default();
            for pair in fields.split(',') {
                if let Some((k, v)) = pair.split_once(':') {
                    set_field(&mut entry, k, v);
                }
            }
            out.insert(name(&key), entry);
        }
        return out;
    }
    let mut current: Option<String> = None;
    for line in text.lines() {
        if line.trim().is_empty() || line.trim_start().starts_with('#') || line.starts_with("---") {
            continue;
        }
        let indented = line.starts_with([' ', '\t']);
        let Some((key, value)) = split_key(line.trim()) else { continue };
        if !indented {
            let key = name(&unquote(key));
            out.insert(key.clone(), IndexEntry::default());
            current = Some(key);
        } else if let Some(entry) = current.as_ref().and_then(|k| out.get_mut(k)) {
            set_field(entry, key, value);
        }
    }
    out
}

/// A `key: value` line's key and value; the key may be quoted and hold ':'.
fn split_key(line: &str) -> Option<(&str, &str)> {
    if let Some(quote) = line.chars().next().filter(|c| *c == '"' || *c == '\'') {
        let close = line[1..].find(quote)? + 1;
        let rest = line[close + 1..].trim_start().strip_prefix(':')?;
        return Some((&line[..=close], rest));
    }
    line.split_once(':')
}

/// A `_pcsx2_index` for a save, in block style.
fn format_index(save: &Save) -> String {
    let quote = |s: &str| format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""));
    let mut out = format!(
        "$ROOT:\n  timeCreated: {}\n  timeModified: {}\n",
        save.entry.created.to_unix(),
        save.entry.modified.to_unix()
    );
    for (i, (f, _)) in save.files.iter().enumerate() {
        out += &format!(
            "{}:\n  order: {}\n  timeCreated: {}\n  timeModified: {}\n",
            quote(&f.name),
            i + 1,
            f.created.to_unix(),
            f.modified.to_unix()
        );
    }
    out
}

fn mtime(meta: &fs::Metadata) -> Tod {
    let seconds = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_secs() as i64);
    Tod::from_unix(seconds)
}

fn now() -> Tod {
    Tod::from_unix(SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64))
}

/// A raw entry PCSX2 kept for a folder or file, when it has one.
fn meta_entry(path: &Path) -> Option<Entry> {
    let mut raw = fs::read(path).ok()?;
    if raw.len() < 0x60 {
        return None;
    }
    raw.resize(512, 0);
    Some(Entry::parse(&raw))
}

/// A name that can be a file or folder name on any host.
fn safe_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.starts_with(PREFIX)
        && !name
            .chars()
            .any(|c| matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') || c < ' ')
}

/// A save folder as a save: its files in index order, with their times.
fn read_save(dir: &Path, name: &str) -> io::Result<Save> {
    let index = fs::read_to_string(dir.join(INDEX)).map(|t| parse_index(&t)).unwrap_or_default();
    let root = index.get("$ROOT").copied().unwrap_or_default();
    let folder_time = mtime(&fs::metadata(dir)?);
    let mut entry = Entry {
        mode: DIR_MODE,
        length: 0,
        created: root.created.map_or(folder_time, Tod::from_unix),
        cluster: 0,
        parent_entry: 0,
        modified: root.modified.map_or(folder_time, Tod::from_unix),
        attr: 0,
        name: name.to_owned(),
    };
    if let Some(meta) = meta_entry(&dir.join(META_DIRECTORY)) {
        entry.created = meta.created;
        entry.modified = meta.modified;
    }
    let mut files = Vec::new();
    for item in fs::read_dir(dir)? {
        let item = item?;
        let file_name = item.file_name().to_string_lossy().into_owned();
        let meta = item.metadata()?;
        if !meta.is_file() || file_name.starts_with(PREFIX) {
            continue;
        }
        let ix = index.get(&file_name).copied().unwrap_or_default();
        let time = mtime(&meta);
        let mut e = Entry {
            mode: FILE_MODE,
            length: 0,
            created: ix.created.map_or(time, Tod::from_unix),
            cluster: 0,
            parent_entry: 0,
            modified: ix.modified.map_or(time, Tod::from_unix),
            attr: 0,
            name: file_name.clone(),
        };
        if let Some(m) = meta_entry(&dir.join(META_FILES).join(&file_name)) {
            e.created = m.created;
            e.modified = m.modified;
        }
        files.push((ix.order.unwrap_or(u64::MAX), e, fs::read(item.path())?));
    }
    files.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.name.cmp(&b.1.name)));
    Ok(Save { entry, files: files.into_iter().map(|(_, e, d)| (e, d)).collect() })
}

/// Builds the card a folder holds; a missing folder is an empty card.
pub fn load(dir: &Path) -> io::Result<Loaded> {
    let mut image = mcfs::format(now());
    let mut skipped = Vec::new();
    let mut loaded = BTreeSet::new();
    if dir.is_dir() {
        let mut names: Vec<String> = fs::read_dir(dir)?
            .filter_map(Result::ok)
            .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| safe_name(n))
            .collect();
        names.sort();
        let mut card = Card::open(&mut image).map_err(io::Error::other)?;
        for name in names {
            let save = read_save(&dir.join(&name), &name)?;
            match card.add_save(&save) {
                Ok(()) => {
                    loaded.insert(name);
                }
                Err(_) => skipped.push(name),
            }
        }
    }
    let mut card = MemoryCard::from_image(image).map_err(io::Error::other)?;
    card.set_folder_saves(Some(loaded));
    Ok(Loaded { card, skipped })
}

/// Writes `data` unless the file already holds it; says whether it wrote.
fn write_if_changed(path: &Path, data: &[u8]) -> io::Result<bool> {
    if fs::read(path).is_ok_and(|old| old == data) {
        return Ok(false);
    }
    fs::write(path, data)?;
    Ok(true)
}

/// Writes the card's saves into the folder and removes the folders of
/// saves deleted from it; says whether anything changed. A save whose name
/// cannot be a folder name stays on the card only.
pub fn save(dir: &Path, card: &mut MemoryCard) -> io::Result<bool> {
    let mut image = card.image().to_vec();
    let saves = match Card::open(&mut image) {
        Ok(c) => c.saves(),
        // Not formatted (yet): there is nothing to write.
        Err(_) => return Ok(false),
    };
    fs::create_dir_all(dir)?;
    let mut changed = false;
    if !dir.join(SUPERBLOCK).exists() {
        fs::write(dir.join(SUPERBLOCK), &card.image()[..512])?;
    }
    let mut now_on_card = BTreeSet::new();
    for save in saves.iter().filter(|s| safe_name(&s.entry.name)) {
        let folder = dir.join(&save.entry.name);
        fs::create_dir_all(&folder)?;
        now_on_card.insert(save.entry.name.clone());
        let mut kept = BTreeSet::new();
        for (f, data) in save.files.iter().filter(|(f, _)| safe_name(&f.name)) {
            changed |= write_if_changed(&folder.join(&f.name), data)?;
            kept.insert(f.name.clone());
            let meta = folder.join(META_FILES).join(&f.name);
            if meta.exists() {
                changed |= write_if_changed(&meta, &f.pack())?;
            }
        }
        for item in fs::read_dir(&folder)? {
            let item = item?;
            let name = item.file_name().to_string_lossy().into_owned();
            if item.file_type()?.is_file() && !name.starts_with(PREFIX) && !kept.contains(&name) {
                fs::remove_file(item.path())?;
                changed = true;
            }
        }
        changed |= write_if_changed(&folder.join(INDEX), format_index(save).as_bytes())?;
        if folder.join(META_DIRECTORY).exists() {
            changed |= write_if_changed(&folder.join(META_DIRECTORY), &save.entry.pack())?;
        }
    }
    let before = card.folder_saves().cloned().unwrap_or_default();
    for gone in before.difference(&now_on_card) {
        let folder = dir.join(gone);
        if folder.is_dir() {
            fs::remove_dir_all(folder)?;
            changed = true;
        }
    }
    card.set_folder_saves(Some(now_on_card));
    Ok(changed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("ps2-folder-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn the_index_reads_in_block_and_flow_style() {
        let block = parse_index(
            "$ROOT:\n  timeCreated: 100\n  timeModified: 200\n\"a b:c\":\n  order: 2\nicon.sys:\n  order: 1\n",
        );
        assert_eq!(
            block["$ROOT"],
            IndexEntry { order: None, created: Some(100), modified: Some(200) }
        );
        assert_eq!(block["a b:c"].order, Some(2));
        assert_eq!(block["icon.sys"].order, Some(1));
        let flow = parse_index("{%ROOT: {timeCreated: 1, timeModified: 2}, data.bin: {order: 3}}");
        assert_eq!(flow["$ROOT"].modified, Some(2));
        assert_eq!(flow["data.bin"].order, Some(3));
    }

    #[test]
    fn a_folder_loads_into_a_card_and_saves_back() {
        let dir = temp("roundtrip");
        let save_dir = dir.join("BASLUS-20001GAME");
        fs::create_dir_all(&save_dir).unwrap();
        fs::write(save_dir.join("icon.sys"), [1u8; 964]).unwrap();
        fs::write(save_dir.join("data"), vec![7u8; 3000]).unwrap();
        fs::write(
            save_dir.join(INDEX),
            "$ROOT:\n  timeCreated: 1502572530\n  timeModified: 1502572530\ndata:\n  order: 1\nicon.sys:\n  order: 2\n",
        )
        .unwrap();
        fs::create_dir_all(dir.join("_pcsx2_deleted_OLD")).unwrap();

        let Loaded { mut card, skipped } = load(&dir).unwrap();
        assert!(skipped.is_empty());
        let mut image = card.image().to_vec();
        let saves = Card::open(&mut image).unwrap().saves();
        assert_eq!(saves.len(), 1);
        let s = &saves[0];
        assert_eq!(s.entry.created.to_unix(), 1_502_572_530);
        assert_eq!(
            s.files.iter().map(|(f, _)| f.name.as_str()).collect::<Vec<_>>(),
            ["data", "icon.sys"]
        );

        // The first save writes the index in full (with each file's times); then an unchanged card writes
        // nothing.
        save(&dir, &mut card).unwrap();
        assert!(!save(&dir, &mut card).unwrap());
        assert!(dir.join(SUPERBLOCK).exists());

        // A save written on the console appears; one deleted there goes.
        let mut image = card.image().to_vec();
        let mut c = Card::open(&mut image).unwrap();
        let mut new = s.clone();
        new.entry.name = "BESLES-50000NEW".into();
        c.add_save(&new).unwrap();
        let mut card = MemoryCard::from_image(image).unwrap();
        card.set_folder_saves(Some(["BASLUS-20001GAME".to_owned()].into()));
        assert!(save(&dir, &mut card).unwrap());
        assert_eq!(fs::read(dir.join("BESLES-50000NEW").join("data")).unwrap(), vec![7u8; 3000]);

        let mut empty = MemoryCard::from_image(mcfs::format(now())).unwrap();
        empty.set_folder_saves(card.folder_saves().cloned());
        assert!(save(&dir, &mut empty).unwrap());
        assert!(!dir.join("BASLUS-20001GAME").exists());
        assert!(!dir.join("BESLES-50000NEW").exists());
        assert!(dir.join("_pcsx2_deleted_OLD").exists());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn saves_that_do_not_fit_are_left_alone() {
        let dir = temp("full");
        for name in ["A", "B"] {
            fs::create_dir_all(dir.join(name)).unwrap();
            fs::write(dir.join(name).join("big"), vec![0u8; 5 * 1024 * 1024]).unwrap();
        }
        let Loaded { mut card, skipped } = load(&dir).unwrap();
        assert_eq!(skipped, ["B"]);
        save(&dir, &mut card).unwrap();
        assert!(dir.join("B").join("big").exists(), "a save that did not fit is kept");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_missing_folder_is_an_empty_card() {
        let dir = temp("missing");
        let Loaded { card, skipped } = load(&dir).unwrap();
        assert!(skipped.is_empty());
        assert_eq!(card.folder_saves().map(BTreeSet::len), Some(0));
    }
}
