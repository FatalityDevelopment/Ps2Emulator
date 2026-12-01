//! CDP's Storage service: the two memory card slots and the network
//! adapter's hard disk (listed while the expansion bay has one fitted, see
//! [`super::expansions`]). Cards can be created,
//! inserted and ejected while the game runs (hot swap), and are saved to
//! their own files when they leave a slot and on `Flush`. A card is an
//! image (`.ps2`) or a folder of saves as PCSX2 keeps them
//! ([`ps2_sio2::folder`]). The frontend saves
//! each card to its current path on exit (see [`MemcardPaths`]), so a card
//! swapped in through CDP is never written over the one given at launch.
//!
//! The hard disk is a raw image (as PCSX2's `DEV9hdd.raw`) the drive reads
//! and writes in place; a new one is created sparse where the file system
//! allows, so it takes no room until written. Swapping it needs the game
//! stopped or restarted (drivers look for it at boot).

use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex, PoisonError},
};

use ps2_dev9::Ata;
use ps2_sio2::{MemoryCard, SECTOR_SIZE, SECTORS_8MB, folder};
use ps2_system::System;
use tonic::{Request, Response, Status};

use super::{Cdp, Reply};
use crate::cdp_proto::{
    self as cdp, StorageFormat, StorageKind, StorageMedium, StorageSlot, storage_server::Storage,
};

/// Memory card ports.
pub(crate) const PORTS: usize = 2;
/// An 8 MB card with ECC, as `.ps2` images hold it.
const FORMAT: &str = "ps2-memcard-8mb";
/// A folder of saves, as PCSX2's folder cards keep them.
const FOLDER: &str = "folder";
/// Bytes in a card image.
pub(crate) const IMAGE_SIZE: u64 = (SECTORS_8MB * SECTOR_SIZE) as u64;
/// The hard disk's slot.
pub(crate) const HDD_SLOT: &str = "hdd";
/// A raw hard disk image.
const HDD_FORMAT: &str = "ps2-hdd-raw";
const GIB: u64 = 1 << 30;
/// Sizes a new hard disk can have (the first is the default: PCSX2's).
const HDD_SIZES: [u64; 5] = [40 * GIB, 8 * GIB, 20 * GIB, 80 * GIB, 120 * GIB];

/// The file each memory card slot's card belongs to, shared by the debug
/// server (which swaps cards) and the frontend (which saves them on exit).
#[derive(Clone, Debug, Default)]
pub struct MemcardPaths(Arc<Mutex<[Option<PathBuf>; PORTS]>>);

impl MemcardPaths {
    /// The file of the card in `port` (0 or 1), if it has one.
    pub fn get(&self, port: usize) -> Option<PathBuf> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)[port].clone()
    }

    /// Records the file of the card in `port`.
    pub fn set(&self, port: usize, path: Option<PathBuf>) {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)[port] = path;
    }
}

/// Saves a card to its file (unless the file already holds it) or, for a
/// folder card, its saves to its folder; says whether anything was written.
pub fn save_card(path: &Path, card: &mut MemoryCard) -> std::io::Result<bool> {
    if card.folder_saves().is_some() {
        return folder::save(path, card);
    }
    if std::fs::read(path).is_ok_and(|on_disk| on_disk == card.image()) {
        return Ok(false);
    }
    std::fs::write(path, card.image())?;
    Ok(true)
}

/// The format a card is kept in.
fn format_of(card: &MemoryCard) -> &'static str {
    if card.folder_saves().is_some() { FOLDER } else { FORMAT }
}

fn slot_id(port: usize) -> String {
    format!("memcard-{}", port + 1)
}

fn port_of(slot: &str) -> Result<usize, Status> {
    match slot {
        "memcard-1" => Ok(0),
        "memcard-2" => Ok(1),
        other => Err(Status::not_found(format!("no storage slot {other:?}"))),
    }
}

/// The slots as Describe and `Storage.List` report them: the hard disk's
/// while one is in or the bay has one fitted.
pub(crate) fn slots(system: &System, paths: &MemcardPaths, hdd_fitted: bool) -> Vec<StorageSlot> {
    let mut slots = memcard_slots(system, paths);
    let hdd = system.bus.dev9.hdd();
    if hdd_fitted || hdd.is_some() {
        slots.push(StorageSlot {
            id: HDD_SLOT.into(),
            name: "Hard disk (network adapter)".into(),
            kind: StorageKind::HardDisk.into(),
            formats: vec![StorageFormat {
                id: HDD_FORMAT.into(),
                name: "PS2 hard disk image (raw, as PCSX2's DEV9hdd.raw)".into(),
                sizes: HDD_SIZES.to_vec(),
                extensions: vec![".raw".into()],
            }],
            hot_swap: false,
            current: hdd.map(|ata| StorageMedium {
                path: ata.path().map(|p| p.display().to_string()).unwrap_or_default(),
                format: HDD_FORMAT.into(),
                size: ata.size(),
                read_only: false,
            }),
            provided_by: String::new(),
        });
    }
    slots
}

fn memcard_slots(system: &System, paths: &MemcardPaths) -> Vec<StorageSlot> {
    (0..PORTS)
        .map(|port| StorageSlot {
            id: slot_id(port),
            name: format!("Memory card slot {}", port + 1),
            kind: StorageKind::MemoryCard.into(),
            formats: vec![
                StorageFormat {
                    id: FORMAT.into(),
                    name: "PS2 memory card (8 MB)".into(),
                    sizes: vec![IMAGE_SIZE],
                    extensions: vec![".ps2".into()],
                },
                StorageFormat {
                    id: FOLDER.into(),
                    name: "PS2 memory card folder (8 MB, as PCSX2's)".into(),
                    sizes: vec![IMAGE_SIZE],
                    extensions: Vec::new(),
                },
            ],
            hot_swap: true,
            current: system.bus.sio2.memcard(port).map(|card| StorageMedium {
                path: paths.get(port).map(|p| p.display().to_string()).unwrap_or_default(),
                format: format_of(card).into(),
                size: card.image().len() as u64,
                read_only: false,
            }),
            provided_by: String::new(),
        })
        .collect()
}

/// Saves the card in `port` to its file (if it has one); on the emulation thread.
fn flush_port(system: &mut System, paths: &MemcardPaths, port: usize) -> Result<(), Status> {
    if let (Some(card), Some(path)) = (system.bus.sio2.memcard_mut(port), paths.get(port)) {
        save_card(&path, card).map_err(|e| Status::internal(format!("{}: {e}", path.display())))?;
    }
    Ok(())
}

/// Loads a card image from `path`, or builds the card a folder holds.
fn load_card(path: &Path) -> Result<MemoryCard, Status> {
    if path.is_dir() {
        return folder::load(path)
            .map(|loaded| loaded.card)
            .map_err(|e| Status::internal(format!("{}: {e}", path.display())));
    }
    let image = std::fs::read(path).map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => {
            Status::not_found(format!("{} does not exist", path.display()))
        }
        _ => Status::internal(format!("{}: {e}", path.display())),
    })?;
    MemoryCard::from_image(image)
        .map_err(|e| Status::invalid_argument(format!("{}: {e}", path.display())))
}

/// Makes an empty hard disk image of `size` bytes, sparse where the file
/// system allows (NTFS needs the file marked first).
fn create_hdd_image(path: &Path, size: u64) -> std::io::Result<()> {
    let file = std::fs::File::create_new(path)?;
    #[cfg(windows)]
    {
        // Best effort: without it the image is a plain file of zeros.
        let _ = std::process::Command::new("fsutil")
            .args(["sparse", "setflag"])
            .arg(path)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    }
    file.set_len(size)
}

impl Cdp {
    fn paths(&self) -> MemcardPaths {
        self.0.shared.memcards.clone()
    }

    fn hdd_fitted(&self) -> bool {
        self.0.shared.hdd_fitted.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Puts the image at `path` in the drive bay, replacing what was there.
    async fn insert_hdd(&self, path: PathBuf) -> Result<StorageMedium, Status> {
        let ata = Ata::open(&path).map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => {
                Status::not_found(format!("{} does not exist", path.display()))
            }
            _ => Status::invalid_argument(format!("{}: {e}", path.display())),
        })?;
        let medium = StorageMedium {
            path: path.display().to_string(),
            format: HDD_FORMAT.into(),
            size: ata.size(),
            read_only: false,
        };
        self.0
            .host
            .call(move |system, _| {
                system.bus.dev9.eject_hdd();
                system.bus.dev9.insert_hdd(ata);
            })
            .await?;
        self.0.shared.hdd_fitted.store(true, std::sync::atomic::Ordering::Relaxed);
        Ok(medium)
    }

    async fn flush_hdd(&self) -> Result<(), Status> {
        self.0
            .host
            .call(|system, _| match system.bus.dev9.hdd_mut() {
                Some(ata) => ata.flush().map_err(|e| Status::internal(format!("hard disk: {e}"))),
                None => Ok(()),
            })
            .await?
    }

    /// Takes the card out of `port`, saving it to its file first.
    async fn eject_port(&self, port: usize) -> Result<(), Status> {
        let paths = self.paths();
        self.0
            .host
            .call(move |system, _| {
                flush_port(system, &paths, port)?;
                system.bus.sio2.eject_memcard(port);
                paths.set(port, None);
                Ok::<_, Status>(())
            })
            .await?
    }

    async fn insert_card(
        &self,
        port: usize,
        path: PathBuf,
        card: MemoryCard,
    ) -> Result<StorageMedium, Status> {
        self.eject_port(port).await?;
        let paths = self.paths();
        let size = card.image().len() as u64;
        let format = format_of(&card);
        let shown = path.display().to_string();
        self.0
            .host
            .call(move |system, _| {
                system.bus.sio2.insert_memcard(port, card);
                paths.set(port, Some(path));
            })
            .await?;
        Ok(StorageMedium { path: shown, format: format.into(), size, read_only: false })
    }
}

#[tonic::async_trait]
impl Storage for Cdp {
    async fn list(&self, _: Request<cdp::ListStorageRequest>) -> Reply<cdp::ListStorageReply> {
        let paths = self.paths();
        let fitted = self.hdd_fitted();
        let slots = self.0.host.call(move |system, _| slots(system, &paths, fitted)).await?;
        Ok(Response::new(cdp::ListStorageReply { slots }))
    }

    async fn create(
        &self,
        request: Request<cdp::CreateStorageRequest>,
    ) -> Reply<cdp::CreateStorageReply> {
        let request = request.into_inner();
        if request.slot == HDD_SLOT {
            if !request.format.is_empty() && request.format != HDD_FORMAT {
                return Err(Status::invalid_argument(format!("hard disks are {HDD_FORMAT}")));
            }
            let size = if request.size == 0 { HDD_SIZES[0] } else { request.size };
            if size < 8 * GIB || size % ps2_dev9::SECTOR as u64 != 0 {
                return Err(Status::invalid_argument("a hard disk is at least 8 GiB, in sectors"));
            }
            if request.path.is_empty() {
                return Err(Status::invalid_argument("where should the hard disk be created?"));
            }
            let path = PathBuf::from(&request.path);
            create_hdd_image(&path, size).map_err(|e| match e.kind() {
                std::io::ErrorKind::AlreadyExists => {
                    Status::already_exists(format!("{} already exists", path.display()))
                }
                _ => Status::internal(format!("{}: {e}", path.display())),
            })?;
            let medium = if request.insert {
                self.insert_hdd(path).await?
            } else {
                StorageMedium {
                    path: path.display().to_string(),
                    format: HDD_FORMAT.into(),
                    size,
                    read_only: false,
                }
            };
            return Ok(Response::new(cdp::CreateStorageReply { medium: Some(medium) }));
        }
        let port = port_of(&request.slot)?;
        let as_folder = request.format == FOLDER;
        if !request.format.is_empty() && request.format != FORMAT && !as_folder {
            return Err(Status::invalid_argument(format!("memory cards are {FORMAT} or {FOLDER}")));
        }
        if request.size != 0 && request.size != IMAGE_SIZE {
            return Err(Status::invalid_argument(format!("memory cards are {IMAGE_SIZE} bytes")));
        }
        let path = PathBuf::from(&request.path);
        if request.path.is_empty() {
            return Err(Status::invalid_argument("where should the card be created?"));
        }
        if path.exists() {
            return Err(Status::already_exists(format!("{} already exists", path.display())));
        }
        let failed = |e: std::io::Error| Status::internal(format!("{}: {e}", path.display()));
        let card = if as_folder {
            // An empty folder: the card it holds is freshly formatted.
            std::fs::create_dir_all(&path).map_err(failed)?;
            folder::load(&path).map_err(failed)?.card
        } else {
            let card = MemoryCard::blank();
            std::fs::write(&path, card.image()).map_err(failed)?;
            card
        };
        let medium = if request.insert {
            self.insert_card(port, path, card).await?
        } else {
            StorageMedium {
                path: path.display().to_string(),
                format: format_of(&card).into(),
                size: IMAGE_SIZE,
                read_only: false,
            }
        };
        Ok(Response::new(cdp::CreateStorageReply { medium: Some(medium) }))
    }

    async fn insert(
        &self,
        request: Request<cdp::InsertStorageRequest>,
    ) -> Reply<cdp::InsertStorageReply> {
        let request = request.into_inner();
        if request.slot == HDD_SLOT {
            if request.read_only {
                return Err(Status::unimplemented("read-only hard disks are not supported"));
            }
            let medium = self.insert_hdd(PathBuf::from(&request.path)).await?;
            return Ok(Response::new(cdp::InsertStorageReply { medium: Some(medium) }));
        }
        let port = port_of(&request.slot)?;
        if request.read_only {
            return Err(Status::unimplemented("read-only memory cards are not supported"));
        }
        let path = PathBuf::from(&request.path);
        let card = load_card(&path)?;
        let medium = self.insert_card(port, path, card).await?;
        Ok(Response::new(cdp::InsertStorageReply { medium: Some(medium) }))
    }

    async fn eject(
        &self,
        request: Request<cdp::EjectStorageRequest>,
    ) -> Reply<cdp::EjectStorageReply> {
        let slot = request.into_inner().slot;
        if slot == HDD_SLOT {
            self.0.host.call(|system, _| drop(system.bus.dev9.eject_hdd())).await?;
            return Ok(Response::new(cdp::EjectStorageReply {}));
        }
        let port = port_of(&slot)?;
        self.eject_port(port).await?;
        Ok(Response::new(cdp::EjectStorageReply {}))
    }

    async fn flush(
        &self,
        request: Request<cdp::FlushStorageRequest>,
    ) -> Reply<cdp::FlushStorageReply> {
        let slot = request.into_inner().slot;
        if slot.is_empty() || slot == HDD_SLOT {
            self.flush_hdd().await?;
            if slot == HDD_SLOT {
                return Ok(Response::new(cdp::FlushStorageReply {}));
            }
        }
        let ports = if slot.is_empty() { vec![0, 1] } else { vec![port_of(&slot)?] };
        let paths = self.paths();
        self.0
            .host
            .call(move |system, _| {
                ports.into_iter().try_for_each(|port| flush_port(system, &paths, port))
            })
            .await??;
        Ok(Response::new(cdp::FlushStorageReply {}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cards_are_saved_only_when_changed() {
        let dir = std::env::temp_dir().join(format!("ps2-memcard-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("card.ps2");
        let mut card = MemoryCard::blank();
        assert_eq!(card.image().len() as u64, IMAGE_SIZE);
        assert_eq!(format_of(&card), FORMAT);
        assert!(save_card(&path, &mut card).unwrap(), "a new file is written");
        assert!(!save_card(&path, &mut card).unwrap(), "the same image is not written again");
        let mut changed = card.image().to_vec();
        changed[0] ^= 1;
        assert!(save_card(&path, &mut MemoryCard::from_image(changed).unwrap()).unwrap());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn folder_cards_load_from_and_save_to_their_folder() {
        let dir = std::env::temp_dir().join(format!("ps2-memcard-folder-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("BASLUS-00000TEST")).unwrap();
        std::fs::write(dir.join("BASLUS-00000TEST").join("data"), [1, 2, 3]).unwrap();
        let mut card = load_card(&dir).unwrap();
        assert_eq!(format_of(&card), FOLDER);
        assert_eq!(card.folder_saves().map(std::collections::BTreeSet::len), Some(1));
        save_card(&dir, &mut card).unwrap();
        assert!(dir.join("_pcsx2_superblock").exists());
        assert!(dir.join("BASLUS-00000TEST").join("_pcsx2_index").exists());
        assert!(!save_card(&dir, &mut card).unwrap(), "an unchanged card writes nothing");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_hard_disk_slot_shows_while_a_disk_is_fitted_or_in() {
        let mut system =
            System::new(ps2_system::Bios::new(vec![0; ps2_system::BIOS_SIZE]).unwrap());
        let paths = MemcardPaths::default();
        assert_eq!(slots(&system, &paths, false).len(), PORTS, "no bay, no hard disk slot");
        let fitted = slots(&system, &paths, true);
        assert_eq!(fitted[PORTS].id, HDD_SLOT);
        assert_eq!(fitted[PORTS].formats[0].sizes[0], 40 * GIB);
        assert!(fitted[PORTS].current.is_none());

        let dir = std::env::temp_dir().join(format!("ps2-hdd-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("DEV9hdd.raw");
        create_hdd_image(&path, 8 * GIB).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 8 * GIB);
        assert!(create_hdd_image(&path, 8 * GIB).is_err(), "an image is never overwritten");
        system.bus.dev9.insert_hdd(Ata::open(&path).unwrap());
        let listed = slots(&system, &paths, false);
        let medium = listed[PORTS].current.as_ref().expect("the disk is in");
        assert_eq!((medium.size, medium.path.as_str()), (8 * GIB, path.to_str().unwrap()));
        drop(system);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn slots_and_paths() {
        assert_eq!(port_of("memcard-2").unwrap(), 1);
        assert!(port_of("hdd").is_err());
        let paths = MemcardPaths::default();
        let other = paths.clone();
        paths.set(0, Some(PathBuf::from("a.ps2")));
        assert_eq!(other.get(0), Some(PathBuf::from("a.ps2")), "clones share the paths");
        assert_eq!(other.get(1), None);
    }
}
