//! The hard disk on the network adapter's ATA interface: an ATA-6 drive
//! backed by a raw image (as PCSX2's `DEV9hdd.raw`), reached through the
//! SPEED's ATA registers and its DMA FIFO.
//!
//! Follows PCSX2's `DEV9/ATA` (`ATA_State.cpp`, `ATA_Transfer.cpp`,
//! `ATA_Info.cpp` and `Commands/*`): the task file registers with their
//! high-order bytes for LBA48, IDENTIFY DEVICE, PIO and DMA reads, DMA
//! writes, SET FEATURES (transfer modes, write cache), SMART, FLUSH CACHE,
//! the idle and seek commands, and Sony's `0x8E` security command, whose
//! IDENTIFY answers the drive's SCE ID (from a `.hddid` file beside the
//! image, else PCSX2's default).
//!
//! Unlike PCSX2, the image is read and written on the emulation thread as
//! each command runs (PCSX2 queues writes for an I/O thread): a command's
//! data is ready as soon as it is issued, and a write is on disk when it
//! completes.

use std::{
    fs::File,
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};

/// Bytes in a sector.
pub const SECTOR: usize = 512;

/// The ATA registers (offsets from `DEV9_BASE`).
pub(crate) mod reg {
    pub(crate) const BASE: u32 = 0x40;
    pub(crate) const DATA: u32 = 0x40;
    /// Error on reads, features on writes.
    pub(crate) const ERROR: u32 = 0x42;
    pub(crate) const NSECTOR: u32 = 0x44;
    pub(crate) const SECTOR: u32 = 0x46;
    pub(crate) const LCYL: u32 = 0x48;
    pub(crate) const HCYL: u32 = 0x4a;
    pub(crate) const SELECT: u32 = 0x4c;
    /// Status on reads, command on writes.
    pub(crate) const STATUS: u32 = 0x4e;
    /// Alternate status on reads, device control on writes.
    pub(crate) const CONTROL: u32 = 0x5c;
    pub(crate) const END: u32 = 0x60;
}

mod status {
    pub(super) const ERR: u8 = 0x01;
    pub(super) const ECC: u8 = 0x04;
    pub(super) const DRQ: u8 = 0x08;
    pub(super) const SEEK: u8 = 0x10;
    pub(super) const WRERR: u8 = 0x20;
    pub(super) const READY: u8 = 0x40;
    pub(super) const BUSY: u8 = 0x80;
}

mod error {
    pub(super) const TRACK0: u8 = 0x02;
    pub(super) const ABORT: u8 = 0x04;
    pub(super) const ID: u8 = 0x10;
    pub(super) const ICRC: u8 = 0x80;
}

/// Status read when the bay has no drive (as on a PS2 without one).
const NO_DRIVE: u16 = 0xff7f;

/// A hard disk image: anything that reads, writes and seeks.
pub trait Disk: Read + Write + Seek + Send {}
impl<T: Read + Write + Seek + Send> Disk for T {}

/// What a PIO transfer does when its block has been read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PioNext {
    /// The transfer is over.
    Done,
    /// The next sector of a READ SECTORS / READ MULTIPLE.
    ReadBlock,
}

/// The drive.
pub struct Ata {
    disk: Box<dyn Disk>,
    /// The image's file, when opened from one.
    path: Option<PathBuf>,
    /// Bytes in the image.
    size: u64,
    lba48_supported: bool,
    /// The SCE ID Sony's IDENTIFY returns.
    sce_id: [u8; SECTOR],
    identify: [u8; SECTOR],

    pio_mode: i8,
    mdma_mode: i8,
    udma_mode: i8,
    heads: u8,
    sectors: u8,
    cylinders: u16,
    multiple: u8,
    lba48: bool,
    smart_enabled: bool,
    write_cache: bool,
    smart_self_tests: u8,

    /// nIEN clear in the device control register.
    irq_enabled: bool,
    /// HOB set: reads return the previous (high-order) bytes.
    hob_read: bool,
    error: u8,
    select: u8,
    feature: u8,
    feature_hob: u8,
    sector: u8,
    sector_hob: u8,
    lcyl: u8,
    lcyl_hob: u8,
    hcyl: u8,
    hcyl_hob: u8,
    count: u8,
    count_hob: u8,
    status: u8,
    /// After an error the SEEK bit reads as it was (1 set, -1 clear) until
    /// STATUS is read.
    seek_lock: i8,
    /// INTRQ is asserted (cleared by reading STATUS or a new command).
    pending: bool,

    /// Sectors in the transfer under way (-1 after an addressing error).
    nsector: i32,
    /// A DMA transfer is ready for the SPEED's FIFO.
    pub(crate) dma_ready: bool,
    read_buffer: Vec<u8>,
    write_buffer: Vec<u8>,
    write_lba: u64,
    transferred: usize,
    pio: [u8; SECTOR],
    pio_at: usize,
    pio_end: usize,
    pio_next: PioNext,
    sectors_per_irq: u32,

    /// The interrupt line as the drive drives it: SPEED cause bit 0.
    pub(crate) intrq: bool,
    /// INTRQ was raised since the SPEED last looked.
    pub(crate) raised: bool,
}

ps2_state::unit_enum!(PioNext { PioNext::Done, PioNext::ReadBlock });

// The drive's registers and the transfer under way; the image, its size
// and its identity are the host's.
ps2_state::fields!(Ata {
    pio_mode,
    mdma_mode,
    udma_mode,
    heads,
    sectors,
    cylinders,
    multiple,
    lba48,
    smart_enabled,
    write_cache,
    smart_self_tests,
    irq_enabled,
    hob_read,
    error,
    select,
    feature,
    feature_hob,
    sector,
    sector_hob,
    lcyl,
    lcyl_hob,
    hcyl,
    hcyl_hob,
    count,
    count_hob,
    status,
    seek_lock,
    pending,
    nsector,
    dma_ready,
    read_buffer,
    write_buffer,
    write_lba,
    transferred,
    pio,
    pio_at,
    pio_end,
    pio_next,
    sectors_per_irq,
    intrq,
    raised,
});

impl std::fmt::Debug for Ata {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Ata")
            .field("size", &self.size)
            .field("status", &self.status)
            .field("error", &self.error)
            .finish_non_exhaustive()
    }
}

impl Ata {
    /// Opens a raw image read-write; its `.hddid` file, if any, gives the
    /// SCE ID.
    pub fn open(path: &Path) -> io::Result<Self> {
        let file = File::options().read(true).write(true).open(path)?;
        let size = file.metadata()?.len();
        if size < 8 * 1024 * 1024 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "too small for a PS2 hard disk image",
            ));
        }
        let sce_id = std::fs::read(path.with_extension("hddid"))
            .ok()
            .filter(|id| id.len() <= SECTOR)
            .map(|id| {
                let mut sce = [0; SECTOR];
                sce[..id.len()].copy_from_slice(&id);
                sce
            });
        let mut ata = Self::new(Box::new(file), size, sce_id);
        ata.path = Some(path.to_path_buf());
        Ok(ata)
    }

    /// The image's file, when opened from one.
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// A drive over `disk` of `size` bytes; `sce_id` defaults to PCSX2's.
    pub fn new(disk: Box<dyn Disk>, size: u64, sce_id: Option<[u8; SECTOR]>) -> Self {
        let mut ata = Self {
            disk,
            path: None,
            size,
            lba48_supported: size > ((1 << 28) - 1) * SECTOR as u64,
            sce_id: sce_id.unwrap_or_else(default_sce_id),
            identify: [0; SECTOR],
            pio_mode: 4,
            mdma_mode: 2,
            udma_mode: -1,
            heads: 16,
            sectors: 63,
            cylinders: 0,
            multiple: 128,
            lba48: false,
            smart_enabled: true,
            write_cache: true,
            smart_self_tests: 0,
            irq_enabled: false,
            hob_read: false,
            error: 0,
            select: 0,
            feature: 0,
            feature_hob: 0,
            sector: 0,
            sector_hob: 0,
            lcyl: 0,
            lcyl_hob: 0,
            hcyl: 0,
            hcyl_hob: 0,
            count: 0,
            count_hob: 0,
            status: 0,
            seek_lock: 0,
            pending: false,
            nsector: 0,
            dma_ready: false,
            read_buffer: Vec::new(),
            write_buffer: Vec::new(),
            write_lba: 0,
            transferred: 0,
            pio: [0; SECTOR],
            pio_at: 0,
            pio_end: 0,
            pio_next: PioNext::Done,
            sectors_per_irq: 1,
            intrq: false,
            raised: false,
        };
        ata.hard_reset();
        ata.make_identify();
        ata
    }

    /// Bytes in the image.
    pub fn size(&self) -> u64 {
        self.size
    }

    /// Writes what the image's file has buffered.
    pub fn flush(&mut self) -> io::Result<()> {
        self.disk.flush()
    }

    /// A hard reset (power on, `IF_CTRL` HDD reset).
    pub(crate) fn hard_reset(&mut self) {
        self.reset(true);
    }

    fn reset(&mut self, hard: bool) {
        self.pre_diagnostic();
        self.heads = 16;
        self.sectors = 63;
        self.cylinders = 0;
        self.multiple = 128;
        // The UDMA mode survives a soft reset.
        if hard {
            self.pio_mode = 4;
            self.mdma_mode = 2;
            self.udma_mode = -1;
        } else {
            self.pio_mode = 4;
            if self.udma_mode == -1 {
                self.mdma_mode = 2;
            }
        }
        self.status |= status::SEEK;
        self.seek_lock = 0;
        self.execute_diagnostic(false);
        self.irq_enabled = false;
    }

    fn raise(&mut self) {
        self.intrq = true;
        self.raised = true;
    }

    fn device(&self) -> u8 {
        (self.select >> 4) & 1
    }

    // ------------------------------------------------------------ registers

    /// Reads an ATA register (`offset` from `DEV9_BASE`).
    pub(crate) fn read(&mut self, offset: u32) -> u16 {
        let selected = self.device() == 0;
        let hob = self.hob_read;
        match offset {
            reg::DATA => self.read_pio(),
            reg::ERROR if selected => self.error.into(),
            reg::NSECTOR if selected => if hob { self.count_hob } else { self.count }.into(),
            reg::SECTOR if selected => if hob { self.sector_hob } else { self.sector }.into(),
            reg::LCYL if selected => if hob { self.lcyl_hob } else { self.lcyl }.into(),
            reg::HCYL if selected => if hob { self.hcyl_hob } else { self.hcyl }.into(),
            reg::ERROR | reg::NSECTOR | reg::SECTOR | reg::LCYL | reg::HCYL => 0,
            reg::SELECT => self.select.into(),
            reg::STATUS | reg::CONTROL => {
                if offset == reg::STATUS {
                    self.pending = false;
                    self.intrq = false;
                }
                if !selected {
                    return 0;
                }
                if self.seek_lock != 0 {
                    let seek = if self.seek_lock > 0 { status::SEEK } else { 0 };
                    if offset == reg::STATUS {
                        self.seek_lock = 0;
                    }
                    return ((self.status & !status::SEEK) | seek).into();
                }
                self.status.into()
            }
            _ => 0xff,
        }
    }

    /// Writes an ATA register.
    pub(crate) fn write(&mut self, offset: u32, value: u16) {
        // Only the command and control registers take writes while busy.
        if offset != reg::STATUS
            && offset != reg::CONTROL
            && self.status & (status::BUSY | status::DRQ) != 0
        {
            return;
        }
        let byte = value as u8;
        match offset {
            reg::ERROR => {
                self.hob_read = false;
                self.feature_hob = std::mem::replace(&mut self.feature, byte);
            }
            reg::NSECTOR => {
                self.hob_read = false;
                self.count_hob = std::mem::replace(&mut self.count, byte);
            }
            reg::SECTOR => {
                self.hob_read = false;
                self.sector_hob = std::mem::replace(&mut self.sector, byte);
            }
            reg::LCYL => {
                self.hob_read = false;
                self.lcyl_hob = std::mem::replace(&mut self.lcyl, byte);
            }
            reg::HCYL => {
                self.hob_read = false;
                self.hcyl_hob = std::mem::replace(&mut self.hcyl, byte);
            }
            reg::SELECT => {
                let (old, new) = (self.device(), (byte >> 4) & 1);
                // INTRQ is only seen while the drive is selected.
                if old == 0 && new == 1 {
                    self.intrq = false;
                } else if old == 1 && new == 0 && self.irq_enabled && self.pending {
                    self.raise();
                }
                self.select = byte;
            }
            reg::CONTROL => {
                if value & 0x2 != 0 {
                    self.intrq = false;
                    self.irq_enabled = false;
                } else {
                    if self.device() == 0 && !self.irq_enabled && self.pending {
                        self.raise();
                    }
                    self.irq_enabled = true;
                }
                if value & 0x4 != 0 {
                    self.reset(false);
                }
                if value & 0x80 != 0 {
                    self.hob_read = true;
                }
            }
            reg::STATUS => {
                self.hob_read = false;
                self.pending = false;
                self.intrq = false;
                self.execute(byte);
            }
            _ => {}
        }
    }

    // ------------------------------------------------------------ addressing

    /// The LBA in the task file; `None` (and an abort) outside LBA mode.
    fn lba(&mut self) -> Option<u64> {
        if self.select & 0x40 == 0 {
            self.status |= status::ERR;
            self.error |= error::ABORT;
            return None;
        }
        let low = u64::from(self.sector) | u64::from(self.lcyl) << 8 | u64::from(self.hcyl) << 16;
        Some(if self.lba48 {
            low | u64::from(self.sector_hob) << 24
                | u64::from(self.lcyl_hob) << 32
                | u64::from(self.hcyl_hob) << 40
        } else {
            low | u64::from(self.select & 0x0f) << 24
        })
    }

    fn set_lba(&mut self, lba: u64) {
        if self.select & 0x40 == 0 {
            self.status |= status::ERR;
            self.error |= error::ABORT;
            return;
        }
        self.sector = lba as u8;
        self.lcyl = (lba >> 8) as u8;
        self.hcyl = (lba >> 16) as u8;
        if self.lba48 {
            self.sector_hob = (lba >> 24) as u8;
            self.lcyl_hob = (lba >> 32) as u8;
            self.hcyl_hob = (lba >> 40) as u8;
        } else {
            self.select = (self.select & 0xf0) | ((lba >> 24) & 0x0f) as u8;
        }
    }

    /// Whether `sectors` from the task file's LBA are on the disk; else
    /// `sectors` becomes what is (-1 when the start is past the end).
    fn can_access(&mut self, sectors: &mut i32) -> bool {
        let mut last = (self.size / SECTOR as u64) as i64 - 1;
        if self.select & 0x40 == 0 {
            last = last
                .min(i64::from(self.cylinders) * i64::from(self.heads) * i64::from(self.sectors));
        }
        let Some(start) = self.lba() else { return false };
        let start = start as i64;
        if start > last {
            *sectors = -1;
            return false;
        }
        let end = start + i64::from(*sectors);
        if end > last {
            *sectors = (i64::from(*sectors) - (end - last)) as i32;
            return false;
        }
        true
    }

    fn can_seek(&mut self) -> bool {
        let mut none = 0;
        self.can_access(&mut none)
    }

    /// Checks the transfer's range, flagging an ID error (and ending the
    /// command when nothing is in range).
    fn check_range(&mut self) -> bool {
        let mut sectors = self.nsector;
        let whole = self.can_access(&mut sectors);
        self.nsector = sectors;
        if !whole {
            self.status |= status::ERR;
            self.error |= error::ID;
            if self.nsector == -1 {
                self.status &= !status::SEEK;
                self.seek_lock = -1;
                self.post_no_data();
                return false;
            }
            self.seek_lock = 1;
        }
        true
    }

    /// After a transfer that hit the end of the disk, points the task file
    /// at the sector in error.
    fn error_at_transfer_end(&mut self) {
        if self.status & status::ERR != 0 {
            if let Some(lba) = self.lba() {
                let at = lba + self.nsector.max(0) as u64 + 1;
                self.set_lba(at);
            }
        }
    }

    /// The sector count, with 0 meaning 256 (65536 for LBA48).
    fn take_count(&mut self, lba48: bool) {
        self.lba48 = lba48;
        self.nsector = if lba48 {
            match (i32::from(self.count_hob) << 8) | i32::from(self.count) {
                0 => 65536,
                n => n,
            }
        } else {
            match self.count {
                0 => 256,
                n => n.into(),
            }
        };
    }

    /// Reads the transfer's sectors into the read buffer; false (with an
    /// error ending the command) when the image cannot be read.
    fn read_sectors(&mut self) -> bool {
        let Some(lba) = self.lba() else { return false };
        let bytes = self.nsector.max(0) as usize * SECTOR;
        self.read_buffer.resize(bytes, 0);
        let read = self
            .disk
            .seek(SeekFrom::Start(lba * SECTOR as u64))
            .and_then(|_| self.disk.read_exact(&mut self.read_buffer));
        if read.is_err() {
            self.fail(error::ABORT);
            return false;
        }
        true
    }

    fn fail(&mut self, bits: u8) {
        self.status |= status::ERR;
        self.error |= bits;
        self.post_no_data();
    }

    // ------------------------------------------------------------ commands

    fn execute(&mut self, command: u8) {
        let lba48 = self.lba48_supported;
        match command {
            0x00 => self.nop(),
            0x10 => self.recalibrate(),
            0x20 => self.read_pio_command(false, 1),
            0x24 if lba48 => self.read_pio_command(true, 1),
            0x29 if lba48 => self.read_pio_command(true, self.multiple.into()),
            0x40 => self.read_verify(false),
            0x42 if lba48 => self.read_verify(true),
            0x70 => self.seek(),
            0x90 => self.execute_diagnostic(true),
            0x91 => self.init_parameters(),
            0xb0 => self.smart(),
            0xc4 => self.read_pio_command(false, self.multiple.into()),
            0xc6 => self.set_multiple(),
            0xc8 => self.read_dma(false),
            0xca => self.write_dma(false),
            0x25 if lba48 => self.read_dma(true),
            0x35 if lba48 => self.write_dma(true),
            0xe1 | 0xe3 => self.no_data(),
            0xe7 => self.flush_cache(),
            0xea if lba48 => self.flush_cache(),
            0xec => self.identify_device(),
            0xef => self.set_features(),
            0x8e => self.sce(),
            _ => self.abort(),
        }
    }

    /// Starts a command; false while the drive is not ready.
    fn pre(&mut self) -> bool {
        if self.status & status::READY == 0 {
            return false;
        }
        self.status |= status::BUSY;
        self.status &= !(status::WRERR | status::DRQ | status::ERR);
        self.error = 0;
        true
    }

    fn post_no_data(&mut self) {
        self.status &= !status::BUSY;
        self.pending = true;
        if self.irq_enabled {
            self.raise();
        }
    }

    /// Ends a command with ABORT, keeping the SEEK bit as it was.
    fn abort(&mut self) {
        self.pre();
        self.error |= error::ABORT;
        self.status |= status::ERR;
        self.seek_lock = if self.status & status::SEEK != 0 { 1 } else { -1 };
        self.post_no_data();
    }

    fn no_data(&mut self) {
        if self.pre() {
            self.post_no_data();
        }
    }

    fn nop(&mut self) {
        // NOP always ends in an error.
        if self.pre() {
            self.error |= error::ABORT;
            self.status |= status::ERR;
            self.seek_lock = if self.status & status::SEEK != 0 { 1 } else { -1 };
            self.post_no_data();
        }
    }

    fn pre_diagnostic(&mut self) {
        self.status |= status::BUSY;
        self.status &= !status::READY;
        self.pending = false;
        self.intrq = false;
    }

    fn execute_diagnostic(&mut self, interrupt: bool) {
        self.pre_diagnostic();
        // Device 0 passed (and device 1 is absent).
        self.error = 0x01 | (self.error & error::ICRC);
        self.count = 1;
        self.sector = 1;
        self.lcyl = 0;
        self.hcyl = 0;
        self.status &= !(status::DRQ | status::ECC | status::ERR);
        self.status &= !status::BUSY;
        self.status |= status::READY;
        self.select &= !(1 << 4);
        if interrupt {
            self.pending = true;
            if self.irq_enabled {
                self.raise();
            }
        }
    }

    fn recalibrate(&mut self) {
        if !self.pre() {
            return;
        }
        self.lba48 = false;
        self.select &= 0xf0;
        self.hcyl = 0;
        self.lcyl = 0;
        self.sector = if self.select & 0x40 != 0 { 0 } else { 1 };
        self.status |= status::SEEK;
        self.post_no_data();
    }

    fn seek(&mut self) {
        if !self.pre() {
            return;
        }
        self.lba48 = false;
        self.status &= !status::SEEK;
        // As PCSX2 has it: a seek that can be done reports an ID error.
        if self.can_seek() {
            self.status |= status::ERR;
            self.seek_lock = -1;
            self.error |= error::ID;
        } else {
            self.status |= status::SEEK;
        }
        self.post_no_data();
    }

    fn init_parameters(&mut self) {
        // Runs even when the drive is not ready.
        self.pre();
        self.sectors = self.count;
        self.heads = (self.select & 0x7) + 1;
        self.post_no_data();
    }

    fn set_multiple(&mut self) {
        if self.pre() {
            self.multiple = self.count;
            self.post_no_data();
        }
    }

    fn read_verify(&mut self, lba48: bool) {
        if !self.pre() {
            return;
        }
        self.take_count(lba48);
        self.status &= !status::SEEK;
        if self.can_seek() {
            self.status |= status::SEEK;
        } else {
            self.status |= status::ERR;
            self.seek_lock = -1;
            self.error |= error::TRACK0;
        }
        if self.check_range() {
            self.post_no_data();
        }
    }

    fn flush_cache(&mut self) {
        if !self.pre() {
            return;
        }
        if self.disk.flush().is_err() {
            self.status |= status::ERR;
            self.error |= error::ABORT;
        }
        self.post_no_data();
    }

    fn set_features(&mut self) {
        if !self.pre() {
            return;
        }
        match self.feature {
            0x02 => self.write_cache = true,
            0x82 => {
                // Writes go straight to the image: there is no cache to flush.
                self.write_cache = false;
            }
            0x03 => {
                let mode = (self.count & 0x07) as i8;
                match self.count >> 3 {
                    0x00 => (self.pio_mode, self.mdma_mode, self.udma_mode) = (4, -1, -1),
                    0x01 => (self.pio_mode, self.mdma_mode, self.udma_mode) = (mode, -1, -1),
                    0x04 => (self.mdma_mode, self.udma_mode) = (mode, -1),
                    0x08 => (self.mdma_mode, self.udma_mode) = (-1, mode),
                    _ => return self.abort(),
                }
            }
            _ => {}
        }
        self.post_no_data();
    }

    fn smart(&mut self) {
        if self.status & status::READY == 0 {
            return;
        }
        if self.hcyl != 0xc2 || self.lcyl != 0x4f || (!self.smart_enabled && self.feature != 0xd8) {
            return self.abort();
        }
        match self.feature {
            0xd8 | 0xd9 => {
                self.pre();
                self.smart_enabled = self.feature == 0xd8;
                self.post_no_data();
            }
            0xd2 => {
                self.pre();
                if self.sector != 0x00 && self.sector != 0xf1 {
                    return self.abort();
                }
                self.post_no_data();
            }
            0xd3 => self.no_data_after_pre(),
            0xda => self.smart_status(),
            0xd4 => match self.sector {
                0..=2 | 127 => {
                    self.count_self_test();
                    self.no_data_after_pre();
                }
                129 | 130 => {
                    self.count_self_test();
                    self.smart_status();
                }
                _ => self.abort(),
            },
            _ => self.abort(),
        }
    }

    fn count_self_test(&mut self) {
        if self.sector != 127 {
            self.smart_self_tests = self.smart_self_tests % 21 + 1;
        }
    }

    fn no_data_after_pre(&mut self) {
        self.pre();
        self.post_no_data();
    }

    fn smart_status(&mut self) {
        self.pre();
        // No threshold exceeded.
        self.hcyl = 0xc2;
        self.lcyl = 0x4f;
        self.post_no_data();
    }

    fn sce(&mut self) {
        match self.feature {
            0xec => {
                self.pre();
                let id = self.sce_id;
                self.pio_next = PioNext::Done;
                self.start_pio(&id, true);
            }
            _ => self.abort(),
        }
    }

    // ------------------------------------------------------------ PIO

    fn start_pio(&mut self, data: &[u8], interrupt: bool) {
        self.pio_at = 0;
        self.pio_end = SECTOR / 2;
        let n = data.len().min(SECTOR);
        self.pio[..n].copy_from_slice(&data[..n]);
        self.status &= !status::BUSY;
        self.status |= status::DRQ;
        if self.irq_enabled && interrupt {
            self.pending = true;
            self.raise();
        }
    }

    fn read_pio(&mut self) -> u16 {
        if self.pio_at >= self.pio_end {
            return 0xff;
        }
        let at = self.pio_at * 2;
        let word = u16::from_le_bytes([self.pio[at], self.pio[at + 1]]);
        self.pio_at += 1;
        if self.pio_at >= self.pio_end {
            self.pio_done();
        }
        word
    }

    fn pio_done(&mut self) {
        self.pio_at = 0;
        self.pio_end = 0;
        match self.pio_next {
            PioNext::Done => self.status &= !status::DRQ,
            PioNext::ReadBlock => {
                self.status |= status::BUSY;
                self.status &= !status::DRQ;
                self.next_read_block();
            }
        }
    }

    fn identify_device(&mut self) {
        if !self.pre() {
            return;
        }
        self.make_identify();
        self.pio_next = PioNext::Done;
        let data = self.identify;
        self.start_pio(&data, true);
    }

    fn read_pio_command(&mut self, lba48: bool, per_irq: u32) {
        if !self.pre() {
            return;
        }
        if per_irq == 0 {
            return self.abort();
        }
        self.sectors_per_irq = per_irq;
        self.take_count(lba48);
        self.status &= !status::SEEK;
        if !self.can_seek() {
            self.status |= status::ERR;
            self.seek_lock = -1;
            self.error |= error::ID;
            return self.post_no_data();
        }
        self.status |= status::SEEK;
        if !self.check_range() || !self.read_sectors() {
            return;
        }
        self.transferred = 0;
        self.pio_next = PioNext::ReadBlock;
        let block: [u8; SECTOR] = self.read_buffer[..SECTOR].try_into().expect("a sector");
        self.start_pio(&block, true);
    }

    fn next_read_block(&mut self) {
        self.transferred += SECTOR;
        if self.transferred >= self.nsector.max(0) as usize * SECTOR {
            self.error_at_transfer_end();
            self.status &= !status::BUSY;
            self.pio_next = PioNext::Done;
            self.transferred = 0;
            return;
        }
        let at = self.transferred;
        let block: [u8; SECTOR] = self.read_buffer[at..at + SECTOR].try_into().expect("a sector");
        let interrupt = (at / SECTOR) as u32 % self.sectors_per_irq == 0;
        self.start_pio(&block, interrupt);
    }

    // ------------------------------------------------------------ DMA

    fn dma_command(&mut self, lba48: bool) -> bool {
        if !self.pre() {
            return false;
        }
        self.take_count(lba48);
        self.status &= !status::SEEK;
        if !self.can_seek() {
            self.nsector = -1;
            self.status |= status::ERR;
            self.seek_lock = -1;
            self.error |= error::ID;
            self.post_no_data();
            return false;
        }
        self.status |= status::SEEK;
        self.check_range()
    }

    fn read_dma(&mut self, lba48: bool) {
        if self.dma_command(lba48) && self.read_sectors() {
            self.transferred = 0;
            self.status &= !status::BUSY;
            self.status |= status::DRQ;
            self.dma_ready = true;
        }
    }

    fn write_dma(&mut self, lba48: bool) {
        if !self.dma_command(lba48) {
            return;
        }
        let Some(lba) = self.lba() else { return };
        self.write_lba = lba;
        self.write_buffer = vec![0; self.nsector.max(0) as usize * SECTOR];
        self.transferred = 0;
        self.status &= !status::BUSY;
        self.status |= status::DRQ;
        self.dma_ready = true;
    }

    fn dma_mode(&self) -> bool {
        self.udma_mode >= 0 || self.mdma_mode >= 0
    }

    /// Moves read data into `fifo` (up to its length); returns the bytes
    /// moved.
    pub(crate) fn dma_to_fifo(&mut self, fifo: &mut [u8]) -> usize {
        if !self.dma_mode() || fifo.is_empty() || self.nsector == -1 {
            return 0;
        }
        let total = self.nsector.max(0) as usize * SECTOR;
        let n = fifo.len().min(total - self.transferred);
        fifo[..n].copy_from_slice(&self.read_buffer[self.transferred..self.transferred + n]);
        self.transferred += n;
        if self.transferred >= total {
            self.error_at_transfer_end();
            self.nsector = 0;
            self.transferred = 0;
            self.status &= !(status::DRQ | status::BUSY);
            self.dma_ready = false;
            self.pending = true;
            if self.irq_enabled {
                self.raise();
            }
        }
        n
    }

    /// Takes data to write from `fifo`; returns the bytes taken.
    pub(crate) fn dma_from_fifo(&mut self, fifo: &[u8]) -> usize {
        if !self.dma_mode() || fifo.is_empty() || self.nsector == -1 {
            return 0;
        }
        let total = self.nsector.max(0) as usize * SECTOR;
        let n = fifo.len().min(total - self.transferred);
        self.write_buffer[self.transferred..self.transferred + n].copy_from_slice(&fifo[..n]);
        self.transferred += n;
        if self.transferred >= total {
            self.error_at_transfer_end();
            self.nsector = 0;
            self.transferred = 0;
            self.status &= !status::DRQ;
            self.dma_ready = false;
            let written = self
                .disk
                .seek(SeekFrom::Start(self.write_lba * SECTOR as u64))
                .and_then(|_| self.disk.write_all(&self.write_buffer));
            self.write_buffer = Vec::new();
            if written.is_err() {
                self.status |= status::ERR | status::WRERR;
            }
            self.post_no_data();
        }
        n
    }

    // ------------------------------------------------------------ IDENTIFY

    fn make_identify(&mut self) {
        let sectors = self.size / SECTOR as u64;
        let sectors28 = sectors.min((1 << 28) - 1) as u32;
        let sectors48 = if self.lba48_supported { sectors.min((1 << 48) - 1) } else { 0 };
        let chs = u64::from(sectors28).min(16_514_064);
        let default_cylinders = (chs / 16 / 63).min(0xffff) as u16;
        self.cylinders = (chs / u64::from(self.heads) / u64::from(self.sectors)).min(0xffff) as u16;
        let current = u32::from(self.cylinders) * u32::from(self.heads) * u32::from(self.sectors);

        let mut w = [0u16; 256];
        w[0] = 0x0040;
        w[1] = default_cylinders;
        w[2] = 0xc837;
        w[3] = 16;
        w[4] = (SECTOR * 63) as u16;
        w[5] = SECTOR as u16;
        w[6] = 63;
        let strings: [(usize, &str, usize); 3] =
            [(10, "PCSX2-DEV9-ATA-HDD", 20), (23, "FIRM100", 8), (27, "PCSX2-DEV9-ATA-HDD", 40)];
        let mut bytes = [0u8; SECTOR];
        for (word, text, length) in strings {
            let field = &mut bytes[word * 2..word * 2 + length];
            field.fill(b' ');
            field[..text.len()].copy_from_slice(text.as_bytes());
        }
        w[47] = 128 | 0x80 << 8;
        w[49] = (1 << 11) | (1 << 9) | (1 << 8);
        w[50] = 1 << 14;
        w[51] = (self.pio_mode.max(2) as u16) << 8;
        w[53] = 1 | (1 << 1) | (1 << 2);
        w[54] = self.cylinders;
        w[55] = self.heads.into();
        w[56] = self.sectors.into();
        [w[57], w[58]] = [current as u16, (current >> 16) as u16];
        w[59] = u16::from(self.multiple) | (1 << 8);
        [w[60], w[61]] = [sectors28 as u16, (sectors28 >> 16) as u16];
        w[63] = 0x07 | if self.mdma_mode >= 0 { 1 << (self.mdma_mode + 8) } else { 0 };
        w[64] = 0x03;
        w[65..=68].fill(120);
        w[80] = 0x70;
        w[81] = 0x18;
        w[82] = (1 << 0) | (1 << 5) | (1 << 14);
        let lba48 = u16::from(self.lba48_supported) << 10;
        w[83] = lba48 | (1 << 12) | (1 << 13) | (1 << 14);
        w[84] = (1 << 0) | (1 << 1) | (1 << 14);
        w[85] = u16::from(self.smart_enabled) | u16::from(self.write_cache) << 5 | (1 << 14);
        w[86] = lba48 | (1 << 12) | (1 << 13);
        w[87] = (1 << 0) | (1 << 1) | (1 << 14);
        w[88] = 0x7f | if self.udma_mode >= 0 { 1 << (self.udma_mode + 8) } else { 0 };
        w[93] =
            if self.device() == 1 { (1 << 14) | (0x3 << 8) } else { (1 << 14) | (1 << 3) | 0x3 };
        for (k, word) in w[100..104].iter_mut().enumerate() {
            *word = (sectors48 >> (16 * k)) as u16;
        }
        w[106] = 1 << 14;
        for (k, word) in w.iter().enumerate() {
            // The strings were written as bytes.
            if !(10..20).contains(&k) && !(23..47).contains(&k) {
                bytes[k * 2..k * 2 + 2].copy_from_slice(&word.to_le_bytes());
            }
        }
        // The integrity word: a signature and a checksum making the sum 0.
        bytes[510] = 0xa5;
        let sum = bytes[..511].iter().fold(0u8, |sum, &b| sum.wrapping_add(b));
        bytes[511] = 0u8.wrapping_sub(sum);
        self.identify = bytes;
    }
}

/// PCSX2's SCE ID for a drive without a `.hddid` file.
fn default_sce_id() -> [u8; SECTOR] {
    let mut id = [0; SECTOR];
    id[..32].copy_from_slice(b"Sony Computer Entertainment Inc.");
    id[0x20..0x2a].copy_from_slice(b"SCPH-20401");
    id[0x30..0x34].copy_from_slice(b"  40");
    id[0x43] = 0x01;
    id[0x46..0x4a].copy_from_slice(&[0x1a, 0x01, 0x02, 0x20]);
    id[0x4c..0x50].copy_from_slice(&[0x01, 0x03, 0x11, 0x01]);
    id
}

/// What the status register reads with no drive in the bay.
pub(crate) const fn absent_status() -> u16 {
    NO_DRIVE
}
