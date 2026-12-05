//! Tools for what is on PS2 save media: memory cards (`.ps2` images and
//! folder cards) and hard disk images (APA partitions, PFS files). They
//! read the files on this machine, so they work without an emulator; a
//! card or disk in a running emulator's slot (`slot:memcard-1`, or its
//! path) is saved to its file first, so they show what the game sees now.
//!
//! Changing a card the emulator has in a slot takes it out (saving it),
//! changes the file and puts it back, as swapping cards on a console: the
//! emulator keeps its own copy and would otherwise write over the change.
//! Hard disks are read only.

use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
    time::Duration,
};

use ps2_debug_server::cdp_proto::{
    EjectStorageRequest, FlushStorageRequest, InsertStorageRequest, ListStorageRequest,
    storage_client::StorageClient,
};
use ps2_dev9::hddfs::{Hdd, HddError, ps2x_title};
use ps2_sio2::{
    MemoryCard,
    mcfs::{Card, Save, Tod},
    savefile,
};
use rmcp::{handler::server::wrapper::Parameters, tool, tool_router};
use schemars::JsonSchema;
use serde::Deserialize;

use crate::{Problem, Ps2Tools, ToolResult, fail, ok};

/// What a small text file must fit in to be answered in place.
const INLINE_TEXT: usize = 16 << 10;
/// The attribute-area folder `ps2_hdd_list` shows in a partition.
pub(crate) const HEADER_FOLDER: &str = "#header";
/// How long to wait for the emulator when only asking whether a path is in
/// one of its slots.
const SLOT_CHECK: Duration = Duration::from_millis(500);

/// `ps2_card_list`.
#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct CardListArgs {
    /// A memory card: a `.ps2` image, a folder card (a folder of save
    /// folders, as PCSX2 keeps them), or `slot:memcard-1` / `slot:memcard-2`
    /// for the card in a running emulator.
    pub(crate) card: String,
    /// A save's folder name (`BASCUS-97275SOCOMII`) to list its files;
    /// omitted, the card's saves.
    pub(crate) save: Option<String>,
}

/// `ps2_card_extract`.
#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct CardExtractArgs {
    /// The card, as for ps2_card_list.
    pub(crate) card: String,
    /// The save's folder name.
    pub(crate) save: String,
    /// One file of the save; omitted, the whole save as a `.psu`.
    pub(crate) file: Option<String>,
    /// A file to write, or a folder to put it in. Omitted, a small text
    /// file is answered in place.
    pub(crate) to: Option<String>,
}

/// `ps2_card_import`.
#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct CardImportArgs {
    /// The card, as for ps2_card_list.
    pub(crate) card: String,
    /// The save file to put on it: `.psu`, `.max` (Action Replay Max),
    /// `.cbs` (CodeBreaker), `.sps`/`.xps` (SharkPort/X-Port) or `.psv`
    /// (PS3 export).
    pub(crate) from: String,
    /// Replace a save of the same name (default false).
    pub(crate) overwrite: Option<bool>,
}

/// `ps2_card_delete`.
#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct CardDeleteArgs {
    /// The card, as for ps2_card_list.
    pub(crate) card: String,
    /// The save's folder name.
    pub(crate) save: String,
}

/// `ps2_hdd_list`.
#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct HddListArgs {
    /// A hard disk image (`HDD.raw`), or `slot:hdd` for the one in a running
    /// emulator.
    pub(crate) disk: String,
    /// A partition, then folders, `/` between them (`__common/Your Saves`);
    /// `#header` in a partition is its attribute area (system.cnf, icon.sys,
    /// list.ico...). Omitted, the partitions.
    pub(crate) path: Option<String>,
}

/// `ps2_hdd_extract`.
#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct HddExtractArgs {
    /// The disk, as for ps2_hdd_list.
    pub(crate) disk: String,
    /// The file: partition/folder/file, or partition/#header/icon.sys.
    pub(crate) path: String,
    /// A file to write, or a folder to put it in. Omitted, a small text
    /// file is answered in place.
    pub(crate) to: Option<String>,
}

/// A size as an assistant reads it.
fn size_text(n: u64) -> String {
    match n {
        n if n >= 1 << 30 => format!("{:.1} GiB", n as f64 / f64::from(1u32 << 30)),
        n if n >= 1 << 20 => format!("{:.1} MiB", n as f64 / f64::from(1u32 << 20)),
        n if n >= 1 << 10 => format!("{:.1} KiB", n as f64 / 1024.0),
        n => format!("{n} bytes"),
    }
}

/// A card date as written (`2026-11-30 14:02`), or nothing when unset.
fn tod_text(t: Tod) -> String {
    if t.is_date() {
        format!("{:04}-{:02}-{:02} {:02}:{:02}", t.year, t.month, t.day, t.hour, t.minute)
    } else {
        String::new()
    }
}

/// Unix seconds as a UTC date, or nothing when unset.
fn unix_text(seconds: i64) -> String {
    if seconds == 0 { String::new() } else { format!("{} UTC", tod_text(Tod::from_unix(seconds))) }
}

/// Text that may be answered in place.
fn printable(bytes: &[u8]) -> bool {
    bytes.len() <= INLINE_TEXT
        && bytes.iter().all(|&b| matches!(b, b'\t' | b'\n' | b'\r' | 0x20..0x7f))
}

/// Where `name` goes for `to`: `to` itself, or `name` in it if a folder.
fn target(to: &str, name: &str) -> PathBuf {
    let to = PathBuf::from(to);
    if to.is_dir() { to.join(name) } else { to }
}

/// Writes `bytes` (called `name`) to `to`, or answers them if small text.
fn deliver(bytes: &[u8], name: &str, to: Option<&str>) -> Result<String, String> {
    let Some(to) = to else {
        if printable(bytes) {
            return Ok(format!(
                "{name} ({} bytes):\n{}",
                bytes.len(),
                String::from_utf8_lossy(bytes)
            ));
        }
        return Err(format!(
            "{name} is {} of binary: give `to` (a file, or a folder to put {name} in)",
            size_text(bytes.len() as u64)
        ));
    };
    let path = target(to, name);
    std::fs::write(&path, bytes).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(format!("wrote {name} ({}) to {}", size_text(bytes.len() as u64), path.display()))
}

/// A memory card read from its file or folder.
struct CardFile {
    path: PathBuf,
    image: Vec<u8>,
    /// For a folder card, the saves its folder held.
    folder_saves: Option<BTreeSet<String>>,
    /// Folder saves left out because the card was full.
    skipped: Vec<String>,
}

impl CardFile {
    fn load(path: &Path) -> Result<Self, String> {
        let shown = || path.display().to_string();
        if path.is_dir() {
            let loaded = ps2_sio2::folder::load(path).map_err(|e| format!("{}: {e}", shown()))?;
            return Ok(Self {
                path: path.into(),
                image: loaded.card.image().to_vec(),
                folder_saves: loaded.card.folder_saves().cloned(),
                skipped: loaded.skipped,
            });
        }
        let image = std::fs::read(path).map_err(|e| format!("{}: {e}", shown()))?;
        MemoryCard::from_image(image.clone())
            .map_err(|e| format!("{} is not a PS2 memory card image ({e})", shown()))?;
        Ok(Self { path: path.into(), image, folder_saves: None, skipped: Vec::new() })
    }

    fn card(&mut self) -> Result<Card<'_>, String> {
        Card::open(&mut self.image).map_err(|e| format!("{}: {e}", self.path.display()))
    }

    fn saves(&mut self) -> Result<Vec<Save>, String> {
        Ok(self.card()?.saves())
    }

    fn save(&mut self, name: &str) -> Result<Save, String> {
        let saves = self.saves()?;
        let found = saves.into_iter().find(|s| s.entry.name.eq_ignore_ascii_case(name));
        found.ok_or_else(|| format!("there is no save {name} on {}", self.path.display()))
    }

    /// Writes the card back to its file or folder.
    fn store(self) -> Result<(), String> {
        let shown = self.path.display().to_string();
        if let Some(saves) = self.folder_saves {
            let mut card = MemoryCard::from_image(self.image).map_err(|e| e.to_string())?;
            card.set_folder_saves(Some(saves));
            ps2_sio2::folder::save(&self.path, &mut card).map_err(|e| format!("{shown}: {e}"))?;
            return Ok(());
        }
        // Through a temporary file, so a failed write leaves the card whole.
        let mut temporary = self.path.clone().into_os_string();
        temporary.push(".tmp");
        std::fs::write(&temporary, &self.image)
            .and_then(|()| std::fs::rename(&temporary, &self.path))
            .map_err(|e| format!("{shown}: {e}"))
    }
}

/// A save's title, from its icon.sys.
fn title(save: &Save) -> Option<String> {
    let (_, icon) = save.files.iter().find(|(f, _)| f.name.eq_ignore_ascii_case("icon.sys"))?;
    savefile::icon_title(icon)
}

fn save_bytes(save: &Save) -> u64 {
    save.files.iter().map(|(_, d)| d.len() as u64).sum()
}

/// The text `ps2_card_list` answers.
fn card_listing(card: &mut CardFile, save: Option<&str>) -> Result<String, String> {
    let name = card.path.display().to_string();
    if let Some(wanted) = save {
        let save = card.save(wanted)?;
        let mut text = format!(
            "{name}/{}: {}, {} files\n",
            save.entry.name,
            title(&save).unwrap_or_else(|| "no icon.sys".into()),
            save.files.len()
        );
        for (f, data) in &save.files {
            let when = tod_text(f.modified);
            text +=
                &format!("  {}  {}{}\n", f.name, size_text(data.len() as u64), when_suffix(&when));
        }
        return Ok(text);
    }
    let kind = if card.folder_saves.is_some() { "folder card" } else { "card image" };
    let free = card.card()?.free();
    let saves = card.saves()?;
    let mut text =
        format!("{name}: {kind}, {} saves, {} free\n", saves.len(), size_text(free as u64));
    for s in &saves {
        let when = tod_text(s.entry.modified);
        let title = title(s).map(|t| format!(" \"{t}\"")).unwrap_or_default();
        text += &format!(
            "  {}{title}  {} files, {}{}\n",
            s.entry.name,
            s.files.len(),
            size_text(save_bytes(s)),
            when_suffix(&when)
        );
    }
    if saves.is_empty() {
        text += "  (no saves)\n";
    }
    if !card.skipped.is_empty() {
        text += &format!("left out (the card is full): {}\n", card.skipped.join(", "));
    }
    Ok(text)
}

fn when_suffix(when: &str) -> String {
    if when.is_empty() { String::new() } else { format!(", {when}") }
}

/// Splits a path given with `/` or `\` into its parts.
fn parts(path: &str) -> Vec<&str> {
    path.split(['/', '\\']).map(str::trim).filter(|p| !p.is_empty()).collect()
}

fn hdd_error(e: HddError) -> String {
    e.0
}

/// The text `ps2_hdd_list` answers.
fn hdd_listing(path: &Path, inner: &[&str]) -> Result<String, String> {
    let file = std::fs::File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut hdd = Hdd::open(std::io::BufReader::new(file))
        .map_err(|e| format!("{}: {}", path.display(), e.0))?;
    let Some((id, rest)) = inner.split_first() else {
        let mut text = format!("{}: {} partitions\n", path.display(), hdd.partitions.len());
        for p in hdd.partitions.clone() {
            let header = hdd.header_files(&p).unwrap_or_default();
            let title = match header.iter().find(|f| f.name == "icon.sys") {
                Some(f) => hdd.read_header_file(&p, f).ok().and_then(|b| ps2x_title(&b)),
                None => None,
            };
            let fs = if matches!(hdd.pfs(&p), Ok(Some(_))) { "PFS" } else { "no file system" };
            let title = title.map(|t| format!(" \"{t}\"")).unwrap_or_default();
            let when = unix_text(p.created);
            text += &format!(
                "  {}{title}  {}, {fs}, type 0x{:x}{}\n",
                p.id,
                size_text(p.length * ps2_dev9::hddfs::SECTOR),
                p.kind,
                when_suffix(&when)
            );
        }
        return Ok(text);
    };
    let p = hdd.partition(id).map_err(hdd_error)?;
    let header = hdd.header_files(&p).map_err(hdd_error)?;
    if rest.first().is_some_and(|f| *f == HEADER_FOLDER) {
        let mut text = format!("{}/{HEADER_FOLDER}: the attribute area\n", p.id);
        for f in &header {
            text += &format!("  {}  {}\n", f.name, size_text(u64::from(f.size)));
        }
        if header.is_empty() {
            text += "  (none)\n";
        }
        return Ok(text);
    }
    let shown = [p.id.as_str()].into_iter().chain(rest.iter().copied()).collect::<Vec<_>>();
    let mut text = format!("{}\n", shown.join("/"));
    if rest.is_empty() && !header.is_empty() {
        text += &format!(
            "  {HEADER_FOLDER}/  the attribute area ({})\n",
            header.iter().map(|f| f.name.as_str()).collect::<Vec<_>>().join(", ")
        );
    }
    match hdd.pfs(&p).map_err(hdd_error)? {
        Some(mut fs) => {
            let entries = fs.list(rest).map_err(hdd_error)?;
            for e in &entries {
                let when = unix_text(e.modified);
                if e.directory {
                    text += &format!("  {}/{}\n", e.name, when_suffix(&when));
                } else {
                    text += &format!("  {}  {}{}\n", e.name, size_text(e.size), when_suffix(&when));
                }
            }
            if entries.is_empty() {
                text += "  (empty)\n";
            }
        }
        None => text += "  (no PFS file system)\n",
    }
    Ok(text)
}

/// Copies a file off a disk image (`ps2_hdd_extract`).
fn hdd_extract(path: &Path, inner: &[&str], to: Option<&str>) -> Result<String, String> {
    let file = std::fs::File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut hdd = Hdd::open(std::io::BufReader::new(file))
        .map_err(|e| format!("{}: {}", path.display(), e.0))?;
    let (Some((id, rest)), true) = (inner.split_first(), inner.len() > 1) else {
        return Err("which file? give the partition and the file's path in it".into());
    };
    let p = hdd.partition(id).map_err(hdd_error)?;
    let name = (*inner.last().expect("two parts or more")).to_owned();
    if rest[0] == HEADER_FOLDER {
        let header = hdd.header_files(&p).map_err(hdd_error)?;
        let wanted = rest.get(1).copied().unwrap_or_default();
        let Some(f) = header.iter().find(|f| f.name.eq_ignore_ascii_case(wanted)) else {
            return Err(format!("{} has no attribute-area file {wanted}", p.id));
        };
        let bytes = hdd.read_header_file(&p, f).map_err(hdd_error)?;
        return deliver(&bytes, &f.name, to);
    }
    let Some(mut fs) = hdd.pfs(&p).map_err(hdd_error)? else {
        return Err(format!("{} has no PFS file system", p.id));
    };
    let size = fs.file_size(rest).map_err(hdd_error)?;
    let Some(to) = to else {
        if size as usize > INLINE_TEXT {
            return Err(format!(
                "{name} is {}: give `to` (a file, or a folder to put {name} in)",
                size_text(size)
            ));
        }
        let mut bytes = Vec::new();
        fs.copy(rest, &mut bytes).map_err(hdd_error)?;
        return deliver(&bytes, &name, None);
    };
    let out = target(to, &name);
    let mut writer = std::io::BufWriter::new(
        std::fs::File::create(&out).map_err(|e| format!("{}: {e}", out.display()))?,
    );
    let written = fs.copy(rest, &mut writer).map_err(hdd_error)?;
    std::io::Write::flush(&mut writer).map_err(|e| format!("{}: {e}", out.display()))?;
    Ok(format!("wrote {name} ({}) to {}", size_text(written), out.display()))
}

/// A card's or disk's file, and the running emulator's slot it is in.
struct Medium {
    path: PathBuf,
    slot: Option<String>,
}

impl Ps2Tools {
    /// Resolves `given` (a path, or `slot:<id>`) and saves what the
    /// emulator holds of it to its file.
    async fn medium(&self, given: &str) -> Result<Medium, Problem> {
        let mut storage = StorageClient::new(self.channel.clone());
        let medium = if let Some(id) = given.strip_prefix("slot:") {
            let slots = storage.list(ListStorageRequest {}).await?.into_inner().slots;
            let Some(slot) = slots.iter().find(|s| s.id.eq_ignore_ascii_case(id)) else {
                let ids: Vec<&str> = slots.iter().map(|s| s.id.as_str()).collect();
                return Err(format!("no slot {id}; the slots are {}", ids.join(", ")).into());
            };
            match slot.current.as_ref().filter(|m| !m.path.is_empty()) {
                Some(m) => Medium { path: m.path.clone().into(), slot: Some(slot.id.clone()) },
                None => return Err(format!("{} is empty", slot.name).into()),
            }
        } else {
            let path = PathBuf::from(given);
            // A path may be what a running emulator has in a slot; with no
            // emulator, it is just a file.
            let listed =
                tokio::time::timeout(SLOT_CHECK, storage.list(ListStorageRequest {})).await;
            let slot = match listed {
                Ok(Ok(reply)) => reply.into_inner().slots.into_iter().find_map(|s| {
                    let current = s.current.as_ref()?;
                    same_path(Path::new(&current.path), &path).then_some(s.id)
                }),
                _ => None,
            };
            Medium { path, slot }
        };
        if let Some(slot) = &medium.slot {
            storage.flush(FlushStorageRequest { slot: slot.clone() }).await?;
        }
        Ok(medium)
    }

    /// Changes a card with `change`; a card in a running emulator's slot
    /// is taken out first and put back after.
    async fn change_card(
        &self,
        given: &str,
        change: impl FnOnce(&mut CardFile) -> Result<String, String>,
    ) -> Result<String, Problem> {
        let medium = self.medium(given).await?;
        let mut storage = StorageClient::new(self.channel.clone());
        if let Some(slot) = &medium.slot {
            storage.eject(EjectStorageRequest { slot: slot.clone() }).await?;
        }
        let result = CardFile::load(&medium.path).and_then(|mut card| {
            let done = change(&mut card)?;
            card.store()?;
            Ok(done)
        });
        let mut text = result.map_err(Problem::Argument);
        if let Some(slot) = &medium.slot {
            let insert = InsertStorageRequest {
                slot: slot.clone(),
                path: medium.path.display().to_string(),
                ..Default::default()
            };
            storage.insert(insert).await?;
            if let Ok(text) = &mut text {
                *text += &format!(" ({slot} was taken out and put back, as swapping cards)");
            }
        }
        text
    }
}

/// Whether two paths name the same file (any case, either slash).
fn same_path(a: &Path, b: &Path) -> bool {
    let norm = |p: &Path| p.display().to_string().replace('\\', "/").to_lowercase();
    norm(a) == norm(b) || matches!((a.canonicalize(), b.canonicalize()), (Ok(x), Ok(y)) if x == y)
}

#[tool_router(router = storage_router, vis = "pub(crate)")]
impl Ps2Tools {
    #[tool(description = "What is on a PS2 memory card (a .ps2 image, a folder card, or \
                          slot:memcard-1 for the card in a running emulator): its saves with \
                          their titles, sizes and dates and the space free; or, with `save`, \
                          that save's files. Needs no emulator.")]
    async fn ps2_card_list(&self, Parameters(args): Parameters<CardListArgs>) -> ToolResult {
        let medium = tri!(self, self.medium(&args.card).await);
        let mut card = tri!(self, CardFile::load(&medium.path));
        ok(tri!(self, card_listing(&mut card, args.save.as_deref())))
    }

    #[tool(description = "Copy a save off a memory card, whole as a .psu, or one of its files \
                          (`file`); to a file or folder (`to`), or answered in place if it is \
                          small text.")]
    async fn ps2_card_extract(&self, Parameters(args): Parameters<CardExtractArgs>) -> ToolResult {
        let medium = tri!(self, self.medium(&args.card).await);
        let mut card = tri!(self, CardFile::load(&medium.path));
        let save = tri!(self, card.save(&args.save));
        let (bytes, name) = match &args.file {
            None => (savefile::write_psu(&save), format!("{}.psu", save.entry.name)),
            Some(wanted) => {
                let found = save.files.iter().find(|(f, _)| f.name.eq_ignore_ascii_case(wanted));
                let Some((f, data)) = found else {
                    return fail(format!("{} has no file {wanted}", save.entry.name));
                };
                (data.clone(), f.name.clone())
            }
        };
        ok(tri!(self, deliver(&bytes, &name, args.to.as_deref())))
    }

    #[tool(description = "Put a save on a memory card, from a save file of any common format \
                          (.psu, .max, .cbs, .sps/.xps, .psv). A card in a running emulator is \
                          taken out and put back, as swapping cards.")]
    async fn ps2_card_import(&self, Parameters(args): Parameters<CardImportArgs>) -> ToolResult {
        let bytes =
            tri!(self, std::fs::read(&args.from).map_err(|e| format!("{}: {e}", args.from)));
        let save = tri!(self, savefile::read(&bytes).map_err(|e| format!("{}: {e}", args.from)));
        let overwrite = args.overwrite.unwrap_or(false);
        let done = self
            .change_card(&args.card, move |card| {
                let name = save.entry.name.clone();
                let mut c = card.card()?;
                let exists = c.saves().iter().any(|s| s.entry.name.eq_ignore_ascii_case(&name));
                if exists && !overwrite {
                    return Err(format!(
                        "{name} is already on the card (overwrite: true replaces it)"
                    ));
                }
                if exists {
                    c.delete_save(&name).map_err(|e| e.to_string())?;
                }
                c.add_save(&save).map_err(|e| e.to_string())?;
                let title = title(&save).map(|t| format!(" \"{t}\"")).unwrap_or_default();
                Ok(format!("put {name}{title} on {}", card.path.display()))
            })
            .await;
        ok(tri!(self, done))
    }

    #[tool(description = "Delete a save from a memory card. A card in a running emulator is \
                          taken out and put back, as swapping cards.")]
    async fn ps2_card_delete(&self, Parameters(args): Parameters<CardDeleteArgs>) -> ToolResult {
        let save = args.save.clone();
        let done = self
            .change_card(&args.card, move |card| {
                card.card()?.delete_save(&save).map_err(|e| e.to_string())?;
                Ok(format!("deleted {save} from {}", card.path.display()))
            })
            .await;
        ok(tri!(self, done))
    }

    #[tool(description = "What is on a PS2 hard disk image (HDD.raw, or slot:hdd for the one in \
                          a running emulator): its partitions with installed games' titles; or, \
                          with `path`, a partition's files and folders (`#header` holds its \
                          attribute-area files: system.cnf, icon.sys...). Read only; needs no \
                          emulator.")]
    async fn ps2_hdd_list(&self, Parameters(args): Parameters<HddListArgs>) -> ToolResult {
        let medium = tri!(self, self.medium(&args.disk).await);
        let path = args.path.unwrap_or_default();
        let listed = tokio::task::spawn_blocking(move || hdd_listing(&medium.path, &parts(&path)))
            .await
            .map_err(|e| e.to_string());
        ok(tri!(self, listed.and_then(|r| r)))
    }

    #[tool(description = "Copy a file off a PS2 hard disk image: partition/folder/file, or \
                          partition/#header/icon.sys; to a file or folder (`to`), or answered \
                          in place if it is small text.")]
    async fn ps2_hdd_extract(&self, Parameters(args): Parameters<HddExtractArgs>) -> ToolResult {
        let medium = tri!(self, self.medium(&args.disk).await);
        let HddExtractArgs { path, to, .. } = args;
        let copied = tokio::task::spawn_blocking(move || {
            hdd_extract(&medium.path, &parts(&path), to.as_deref())
        })
        .await
        .map_err(|e| e.to_string());
        ok(tri!(self, copied.and_then(|r| r)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_is_answered_in_place_and_binary_is_not() {
        assert!(printable(b"BOOT2 = cdrom0:\\SCUS_973.75;1\r\n"));
        assert!(!printable(&[0, 1, 2]));
        assert!(deliver(&[0, 1], "x.bin", None).unwrap_err().contains("give `to`"));
        assert_eq!(parts(" a/b\\c/ "), ["a", "b", "c"]);
        assert!(same_path(Path::new("C:\\Cards\\Mem2"), Path::new("c:/cards/mem2")));
    }
}
