//! CDVD drive and MechaCon (mechanism controller).
//!
//! The IOP talks to the drive through 8-bit registers at `0x1f40_2000`:
//!
//! - **N-commands** (`NCMD`, `0x04`) operate the drive (read sectors, seek,
//!   ...). They complete asynchronously and raise the IOP CDVD interrupt.
//! - **S-commands** (`SCMD`, `0x16`) go to the MechaCon: version, real-time
//!   clock, NVRAM, configuration, IDs. They complete immediately; results
//!   are read back byte by byte from `SDATAOUT` (`0x18`).
//!
//! With a [`Disc`] inserted, reads become a job the system pumps into IOP
//! RAM through CDVD DMA (IOP channel 3, see [`Cdvd::transfer`]); without one,
//! disc N-commands fail with "no disc". Behaviour follows PCSX2.

mod disc;
mod iso9660;
mod mechacon;
mod nvram;
mod rtc;

pub use disc::{Disc, DiscType, IsoFile, MemoryImage, SECTOR_SIZE, SectorSource};
pub use nvram::{NVRAM_SIZE, NvmLayout, Nvram};
pub use rtc::{DateTime, EE_CLOCK_HZ, Rtc};

/// Base physical address of the CDVD registers (IOP side).
pub const CDVD_BASE: u32 = 0x1f40_2000;
/// End of the CDVD register window.
pub const CDVD_END: u32 = 0x1f40_2100;

/// Register offsets from [`CDVD_BASE`].
mod reg {
    pub(crate) const NCMD: u8 = 0x04;
    /// Read: drive ready; write: N-command parameter.
    pub(crate) const NREADY: u8 = 0x05;
    /// Read: error (cleared on read); write: "how to" (unused).
    pub(crate) const ERROR: u8 = 0x06;
    pub(crate) const BREAK: u8 = 0x07;
    pub(crate) const INTR_STAT: u8 = 0x08;
    pub(crate) const STATUS: u8 = 0x0a;
    pub(crate) const STATUS_STICKY: u8 = 0x0b;
    pub(crate) const DISC_TYPE: u8 = 0x0f;
    pub(crate) const SPEED: u8 = 0x13;
    pub(crate) const RSV: u8 = 0x15;
    pub(crate) const SCMD: u8 = 0x16;
    /// Read: S-command FIFO status; write: S-command parameter.
    pub(crate) const SREADY: u8 = 0x17;
    pub(crate) const SDATAOUT: u8 = 0x18;
}

/// `NREADY` bits.
mod ready {
    pub(crate) const ERROR: u8 = 0x01;
    pub(crate) const DEV9_CONNECTED: u8 = 0x04;
    pub(crate) const MECHA_INIT: u8 = 0x08;
    pub(crate) const READY: u8 = 0x40;
}

/// Drive status (`STATUS`).
mod status {
    pub(crate) const STOP: u8 = 0x00;
    pub(crate) const TRAY_OPEN: u8 = 0x01;
    pub(crate) const READ: u8 = 0x06;
    pub(crate) const PAUSE: u8 = 0x0a;
}

/// `SREADY` bit: the result FIFO is empty.
pub(crate) const SREADY_EMPTY: u8 = 0x40;
/// `INTR_STAT` bit: N-command complete.
const IRQ_COMMAND_COMPLETE: u8 = 1 << 1;
const DISC_TYPE_NONE: u8 = 0x00;

/// N-command codes.
mod ncmd {
    pub(crate) const NOP: u8 = 0x00;
    pub(crate) const RESET: u8 = 0x01;
    pub(crate) const STANDBY: u8 = 0x02;
    pub(crate) const STOP: u8 = 0x03;
    pub(crate) const PAUSE: u8 = 0x04;
    pub(crate) const SEEK: u8 = 0x05;
    pub(crate) const READ: u8 = 0x06;
    pub(crate) const DVD_READ: u8 = 0x08;
    pub(crate) const GET_TOC: u8 = 0x09;
    pub(crate) const READ_KEY: u8 = 0x0c;
    pub(crate) const CHANGE_SPINDLE: u8 = 0x0f;
}

/// Error codes reported through `ERROR`.
mod error {
    pub(crate) const NO_DISC: u8 = 0x12;
    pub(crate) const WRONG_DISC_TYPE: u8 = 0x14;
    pub(crate) const BAD_PARAMETERS: u8 = 0x22;
    /// Outermost track reached / unreadable sector.
    pub(crate) const END_OF_DISC: u8 = 0x32;
}

/// `NREADY` busy bit (a command is executing).
const READY_BUSY: u8 = 0x80;
/// DVD sector block: 12-byte header, 2048 data bytes, 4-byte EDC.
const DVD_BLOCK: usize = 2064;
/// DVD sector numbers on disc start at 0x30000 (layer 0).
const DVD_LSN_OFFSET: u32 = 0x30000;

/// Work the drive hands to the system's DMA pump.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Job {
    /// Read `remaining` sectors from `lsn` as `block`-byte blocks.
    Read { lsn: u32, remaining: u32, block: usize },
    /// Write the table of contents to the DMA address.
    Toc,
}

/// Result of [`Cdvd::transfer`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Transfer {
    /// Bytes written to the sink.
    pub bytes: usize,
    /// The command finished (successfully or not); raise the CDVD interrupt.
    pub finished: bool,
    /// The DMA buffer should be released (full, or the command finished).
    pub release_dma: bool,
}

/// The CDVD drive and MechaCon.
#[derive(Debug)]
pub struct Cdvd {
    ready: u8,
    error: u8,
    status: u8,
    status_sticky: u8,
    interrupt_status: u8,
    ncmd: u8,
    ncmd_params: Vec<u8>,
    pub(crate) scmd: u8,
    pub(crate) scmd_params: Vec<u8>,
    pub(crate) results: Vec<u8>,
    pub(crate) result_pos: usize,
    /// EEPROM contents.
    pub nvram: Nvram,
    /// Real-time clock.
    pub rtc: Rtc,
    disc: Option<Disc>,
    /// Current head position.
    sector: u32,
    job: Option<Job>,
}

impl Cdvd {
    /// An empty drive with the given NVRAM layout and clock start time.
    pub fn new(layout: NvmLayout, start: DateTime) -> Self {
        Self {
            ready: ready::READY | ready::MECHA_INIT | ready::DEV9_CONNECTED,
            error: 0,
            status: status::TRAY_OPEN,
            status_sticky: status::TRAY_OPEN,
            interrupt_status: 0,
            ncmd: 0,
            ncmd_params: Vec::with_capacity(16),
            scmd: 0,
            scmd_params: Vec::with_capacity(16),
            results: Vec::with_capacity(16),
            result_pos: 0,
            nvram: Nvram::new(layout),
            rtc: Rtc::new(start),
            disc: None,
            sector: 0,
            job: None,
        }
    }

    /// Inserts `disc` and closes the tray; the drive spins up paused.
    pub fn insert_disc(&mut self, disc: Disc) {
        self.disc = Some(disc);
        self.status = status::PAUSE;
        self.status_sticky = status::PAUSE;
        self.sector = 0;
    }

    /// Opens the tray and removes the disc.
    pub fn eject_disc(&mut self) -> Option<Disc> {
        self.status = status::TRAY_OPEN;
        self.status_sticky |= status::TRAY_OPEN;
        self.job = None;
        self.disc.take()
    }

    /// The disc in the drive.
    pub fn disc(&self) -> Option<&Disc> {
        self.disc.as_ref()
    }

    /// Whether a read or TOC request is waiting for the DMA pump.
    #[inline]
    pub fn has_job(&self) -> bool {
        self.job.is_some()
    }

    /// Whether the pending job writes without a running DMA (`GetToc`).
    pub fn job_ignores_dma(&self) -> bool {
        self.job == Some(Job::Toc)
    }

    /// Advances the pending job with up to `budget` bytes of DMA space,
    /// passing each produced block to `sink`. Returns `None` without a job.
    pub fn transfer(&mut self, budget: usize, mut sink: impl FnMut(&[u8])) -> Option<Transfer> {
        let job = self.job?;
        let mut result = Transfer { bytes: 0, finished: false, release_dma: false };
        match job {
            Job::Toc => {
                let toc = self.toc();
                sink(&toc);
                result.bytes = toc.len();
                self.finish(None);
                (result.finished, result.release_dma) = (true, true);
            }
            Job::Read { mut lsn, mut remaining, block } => {
                let mut buffer = vec![0u8; block];
                while remaining > 0 && budget - result.bytes >= block {
                    if self.format_block(lsn, &mut buffer).is_err() {
                        self.finish(Some(error::END_OF_DISC));
                        (result.finished, result.release_dma) = (true, true);
                        return Some(result);
                    }
                    sink(&buffer);
                    result.bytes += block;
                    (lsn, remaining) = (lsn + 1, remaining - 1);
                }
                self.sector = lsn;
                if remaining == 0 {
                    self.finish(None);
                    (result.finished, result.release_dma) = (true, true);
                } else {
                    self.job = Some(Job::Read { lsn, remaining, block });
                    result.release_dma = budget - result.bytes < block;
                }
            }
        }
        Some(result)
    }

    /// Reads register `offset`; `None` for registers that are not modelled.
    pub fn read(&mut self, offset: u8) -> Option<u8> {
        Some(match offset {
            reg::NCMD => self.ncmd,
            reg::NREADY => self.ready,
            reg::ERROR => std::mem::take(&mut self.error),
            reg::BREAK | reg::RSV => 0,
            reg::INTR_STAT => self.interrupt_status,
            reg::STATUS => self.status,
            reg::STATUS_STICKY => self.status_sticky,
            reg::DISC_TYPE => self.disc.as_ref().map_or(DISC_TYPE_NONE, |d| d.kind() as u8),
            reg::SPEED => self.speed(),
            reg::SCMD => self.scmd,
            reg::SREADY => self.sready(),
            reg::SDATAOUT => self.pop_result(),
            _ => return None,
        })
    }

    /// Writes register `offset` at EE cycle `now`. Returns `Some(raise)`
    /// when handled, where `raise` asks for the IOP CDVD interrupt.
    pub fn write(&mut self, offset: u8, value: u8, now: u64) -> Option<bool> {
        let mut interrupt = false;
        match offset {
            reg::NCMD => interrupt = self.n_command(value),
            reg::NREADY => {
                if self.ncmd_params.len() < 16 {
                    self.ncmd_params.push(value);
                }
            }
            reg::ERROR | reg::BREAK | reg::STATUS | reg::DISC_TYPE => {}
            reg::INTR_STAT => self.interrupt_status &= !value,
            reg::SCMD => self.s_command(value, now),
            reg::SREADY => {
                if self.scmd_params.len() < 16 {
                    self.scmd_params.push(value);
                }
            }
            _ => return None,
        }
        Some(interrupt)
    }

    /// Whether the drive reports a disc as present.
    pub fn has_disc(&self) -> bool {
        self.disc.is_some()
    }

    fn is_dvd(&self) -> bool {
        self.disc.as_ref().is_some_and(|d| d.kind().is_dvd())
    }

    /// `SPEED`: maximum speed while a disc spins (PCSX2's encoding).
    fn speed(&self) -> u8 {
        match &self.disc {
            Some(_) if self.status != status::STOP => {
                if self.is_dvd() {
                    3 + 0xf
                } else {
                    5 - 1
                }
            }
            _ => 0,
        }
    }

    fn sready(&self) -> u8 {
        if self.result_pos >= self.results.len() { SREADY_EMPTY } else { 0 }
    }

    fn pop_result(&mut self) -> u8 {
        let value = self.results.get(self.result_pos).copied().unwrap_or(0);
        self.result_pos = (self.result_pos + 1).min(self.results.len());
        value
    }

    /// Starts an N-command; returns whether to raise the interrupt now.
    /// Reads and `GetToc` complete later, from [`Cdvd::transfer`].
    fn n_command(&mut self, command: u8) -> bool {
        self.ncmd = command;
        let params = std::mem::take(&mut self.ncmd_params);
        let u32_param = |n: usize| {
            u32::from_le_bytes(std::array::from_fn(|k| params.get(n + k).copied().unwrap_or(0)))
        };
        let result = match command {
            ncmd::NOP | ncmd::RESET if !params.is_empty() => Err(error::BAD_PARAMETERS),
            ncmd::NOP => Ok(None),
            ncmd::RESET => {
                // PCSX2 stops the drive on reset, disc or not.
                self.status = status::STOP;
                self.scmd_params.clear();
                self.job = None;
                Ok(None)
            }
            _ if !self.has_disc() => Err(error::NO_DISC),
            ncmd::STANDBY | ncmd::PAUSE => {
                if command == ncmd::STANDBY {
                    self.sector = 0;
                }
                Ok(Some(status::PAUSE))
            }
            ncmd::STOP => {
                self.sector = 0;
                Ok(Some(status::STOP))
            }
            ncmd::SEEK => {
                self.sector = u32_param(0);
                Ok(Some(status::PAUSE))
            }
            ncmd::READ | ncmd::DVD_READ => {
                let block = if command == ncmd::DVD_READ {
                    if self.is_dvd() { Ok(DVD_BLOCK) } else { Err(error::WRONG_DISC_TYPE) }
                } else {
                    match params.get(10).copied().unwrap_or(0) {
                        0 => Ok(SECTOR_SIZE),
                        1 if !self.is_dvd() => Ok(2328),
                        2 if !self.is_dvd() => Ok(2340),
                        _ => Err(error::BAD_PARAMETERS),
                    }
                };
                block.map(|block| {
                    let (lsn, remaining) = (u32_param(0), u32_param(4));
                    self.job = Some(Job::Read { lsn, remaining, block });
                    self.status = status::READ;
                    self.ready = READY_BUSY | ready::MECHA_INIT | ready::DEV9_CONNECTED;
                    None
                })
            }
            ncmd::GET_TOC => {
                self.job = Some(Job::Toc);
                Ok(None)
            }
            ncmd::READ_KEY | ncmd::CHANGE_SPINDLE => Ok(None),
            _ => Err(error::BAD_PARAMETERS),
        };
        match result {
            // Deferred: completed by `transfer`.
            Ok(None) if self.job.is_some() => false,
            Ok(new_status) => {
                if let Some(new_status) = new_status {
                    self.status = new_status;
                }
                self.complete(0);
                true
            }
            Err(code) => {
                self.complete(code);
                true
            }
        }
    }

    /// Ends the current command: ready (with `ERROR` if `code != 0`) and the
    /// command-complete interrupt flag set.
    fn complete(&mut self, code: u8) {
        self.error = code;
        self.ready = ready::READY | ready::MECHA_INIT | ready::DEV9_CONNECTED;
        if code != 0 {
            self.ready |= ready::ERROR;
        }
        self.interrupt_status |= IRQ_COMMAND_COMPLETE;
    }

    /// Ends a deferred job, pausing the drive.
    fn finish(&mut self, error: Option<u8>) {
        self.job = None;
        self.status = status::PAUSE;
        self.complete(error.unwrap_or(0));
    }

    /// Formats sector `lsn` as a `buffer.len()`-byte block.
    fn format_block(&mut self, lsn: u32, buffer: &mut [u8]) -> std::io::Result<()> {
        let disc = self.disc.as_mut().ok_or(std::io::ErrorKind::NotFound)?;
        if lsn >= disc.sector_count() {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        let mut data = [0u8; SECTOR_SIZE];
        disc.read_sector(lsn, &mut data)?;
        buffer.fill(0);
        match buffer.len() {
            DVD_BLOCK => {
                // Header: layer 0, sector number (big-endian), then zeros.
                let number = (lsn + DVD_LSN_OFFSET).to_be_bytes();
                buffer[0] = 0x20;
                buffer[1..4].copy_from_slice(&number[1..]);
                buffer[12..12 + SECTOR_SIZE].copy_from_slice(&data);
            }
            // Mode 2 Form 1 without sync: 4-byte header, 8-byte subheader.
            2340 => {
                buffer[..3].copy_from_slice(&msf(lsn));
                buffer[3] = 2;
                buffer[12..12 + SECTOR_SIZE].copy_from_slice(&data);
            }
            // Subheader, then data (ECC/EDC left zero: ISO images have none).
            2328 => buffer[8..8 + SECTOR_SIZE].copy_from_slice(&data),
            _ => buffer.copy_from_slice(&data),
        }
        Ok(())
    }

    /// `GetToc` result. DVDs return the single-layer DVD structure PCSX2
    /// reports; CDs a zeroed 1 KiB table (track data is not modelled).
    fn toc(&self) -> Vec<u8> {
        let Some(disc) = &self.disc else { return Vec::new() };
        if !disc.kind().is_dvd() {
            return vec![0; 1024];
        }
        let mut toc = vec![0u8; 2048];
        toc[..6].copy_from_slice(&[0x04, 0x02, 0xf2, 0x00, 0x86, 0x72]);
        toc[12..20].copy_from_slice(&[0x01, 0x02, 0x01, 0x00, 0x00, 0x03, 0x00, 0x00]);
        let max_lsn = disc.sector_count() + DVD_LSN_OFFSET - 1;
        toc[20..24].copy_from_slice(&max_lsn.to_be_bytes());
        toc
    }
}

/// CD position of `lsn` as BCD minutes/seconds/frames (2-second lead-in).
fn msf(lsn: u32) -> [u8; 3] {
    let frames = lsn + 150;
    let bcd = |v: u32| ((v / 10) << 4 | (v % 10)) as u8;
    [bcd(frames / 75 / 60), bcd(frames / 75 % 60), bcd(frames % 75)]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cdvd() -> Cdvd {
        let start = DateTime { year: 26, month: 11, day: 9, hour: 12, minute: 34, second: 56 };
        Cdvd::new(NvmLayout::V1, start)
    }

    #[test]
    fn empty_drive_reports_tray_open_and_ready() {
        let mut cdvd = cdvd();
        assert_eq!(cdvd.read(reg::STATUS), Some(status::TRAY_OPEN));
        assert_eq!(cdvd.read(reg::NREADY), Some(0x4c));
        assert_eq!(cdvd.read(reg::DISC_TYPE), Some(0));
        assert_eq!(cdvd.read(reg::SREADY), Some(SREADY_EMPTY));
        assert_eq!(cdvd.read(0x30), None);
    }

    #[test]
    fn n_commands_interrupt_and_fail_without_disc() {
        let mut cdvd = cdvd();
        assert_eq!(cdvd.write(reg::NCMD, ncmd::NOP, 0), Some(true));
        assert_eq!(cdvd.read(reg::INTR_STAT), Some(IRQ_COMMAND_COMPLETE));
        assert_eq!(cdvd.read(reg::ERROR), Some(0));
        cdvd.write(reg::INTR_STAT, IRQ_COMMAND_COMPLETE, 0);
        assert_eq!(cdvd.read(reg::INTR_STAT), Some(0));

        // Read sectors (0x06) needs a disc.
        assert_eq!(cdvd.write(reg::NCMD, 0x06, 0), Some(true));
        assert_eq!(cdvd.read(reg::NREADY).unwrap() & ready::ERROR, ready::ERROR);
        assert_eq!(cdvd.read(reg::ERROR), Some(error::NO_DISC));
        assert_eq!(cdvd.read(reg::ERROR), Some(0), "cleared on read");

        assert_eq!(cdvd.write(reg::NCMD, ncmd::RESET, 0), Some(true));
        assert_eq!(cdvd.read(reg::STATUS), Some(status::STOP));
        assert_eq!(cdvd.read(reg::NREADY).unwrap() & ready::ERROR, 0);
    }

    /// A PS2 CD image with `sectors` sectors; sector n is filled with n.
    fn cd_disc(sectors: u32) -> Disc {
        let mut image =
            disc::tests::iso_with(&[("SYSTEM.CNF", b"BOOT2 = cdrom0:\\X.ELF;1\n")], sectors);
        for n in 40..sectors as usize {
            image[n * SECTOR_SIZE..(n + 1) * SECTOR_SIZE].fill(n as u8);
        }
        Disc::new(Box::new(MemoryImage(image)))
    }

    /// Issues a read (`command`) of `count` sectors from `lsn` in `mode`.
    fn start_read(cdvd: &mut Cdvd, command: u8, lsn: u32, count: u32, mode: u8) -> bool {
        let params = [lsn.to_le_bytes(), count.to_le_bytes()].concat();
        for byte in params.into_iter().chain([0, 0, mode]) {
            cdvd.write(reg::NREADY, byte, 0);
        }
        cdvd.write(reg::NCMD, command, 0).unwrap()
    }

    /// Pumps the job with `budget`-byte DMA buffers until it finishes.
    fn drain(cdvd: &mut Cdvd, budget: usize) -> (Vec<u8>, usize) {
        let (mut data, mut buffers) = (Vec::new(), 0);
        while let Some(transfer) = cdvd.transfer(budget, |block| data.extend_from_slice(block)) {
            buffers += usize::from(transfer.release_dma);
            if transfer.finished {
                break;
            }
        }
        (data, buffers)
    }

    #[test]
    fn inserted_disc_reports_its_type_and_spins() {
        let mut cdvd = cdvd();
        cdvd.insert_disc(cd_disc(64));
        assert_eq!(cdvd.read(reg::DISC_TYPE), Some(DiscType::Ps2Cd as u8));
        assert_eq!(cdvd.read(reg::STATUS), Some(status::PAUSE));
        assert_eq!(cdvd.read(reg::SPEED), Some(4));
        cdvd.eject_disc();
        assert_eq!(cdvd.read(reg::STATUS), Some(status::TRAY_OPEN));
    }

    #[test]
    fn cd_read_completes_through_dma_buffers() {
        let mut cdvd = cdvd();
        cdvd.insert_disc(cd_disc(64));
        assert!(!start_read(&mut cdvd, ncmd::READ, 40, 3, 0), "completes later");
        assert_eq!(cdvd.read(reg::NREADY).unwrap() & READY_BUSY, READY_BUSY);
        assert_eq!(cdvd.read(reg::STATUS), Some(status::READ));

        // Two-sector DMA buffers: the read needs two of them.
        let (data, buffers) = drain(&mut cdvd, 2 * SECTOR_SIZE);
        assert_eq!(buffers, 2);
        assert_eq!(data.len(), 3 * SECTOR_SIZE);
        assert!(data[..SECTOR_SIZE].iter().all(|&b| b == 40));
        assert!(data[2 * SECTOR_SIZE..].iter().all(|&b| b == 42));
        assert_eq!(cdvd.read(reg::INTR_STAT), Some(IRQ_COMMAND_COMPLETE));
        assert_eq!(cdvd.read(reg::ERROR), Some(0));
        assert_eq!(cdvd.read(reg::STATUS), Some(status::PAUSE));
    }

    #[test]
    fn cd_raw_modes_place_data_after_headers() {
        let mut cdvd = cdvd();
        cdvd.insert_disc(cd_disc(64));
        start_read(&mut cdvd, ncmd::READ, 41, 1, 2);
        let (data, _) = drain(&mut cdvd, 4096);
        assert_eq!(data.len(), 2340);
        assert_eq!(data[..4], [0x00, 0x02, 0x41, 0x02], "MSF of LSN 41 (+150) and mode 2");
        assert!(data[12..12 + SECTOR_SIZE].iter().all(|&b| b == 41));

        start_read(&mut cdvd, ncmd::READ, 41, 1, 1);
        let (data, _) = drain(&mut cdvd, 4096);
        assert_eq!(data.len(), 2328);
        assert!(data[8..8 + SECTOR_SIZE].iter().all(|&b| b == 41));
    }

    #[test]
    fn reading_past_the_end_fails() {
        let mut cdvd = cdvd();
        cdvd.insert_disc(cd_disc(64));
        start_read(&mut cdvd, ncmd::READ, 63, 2, 0);
        let (data, _) = drain(&mut cdvd, 8 * SECTOR_SIZE);
        assert_eq!(data.len(), SECTOR_SIZE, "the last sector is still delivered");
        assert_eq!(cdvd.read(reg::ERROR), Some(error::END_OF_DISC));
    }

    #[test]
    fn dvd_reads_on_a_cd_and_drive_commands_without_disc_fail() {
        let mut cdvd = cdvd();
        cdvd.insert_disc(cd_disc(64));
        assert!(start_read(&mut cdvd, ncmd::DVD_READ, 0, 1, 0));
        assert_eq!(cdvd.read(reg::ERROR), Some(error::WRONG_DISC_TYPE));
        cdvd.eject_disc();
        assert!(start_read(&mut cdvd, ncmd::READ, 0, 1, 0));
        assert_eq!(cdvd.read(reg::ERROR), Some(error::NO_DISC));
    }

    /// A DVD-sized disc backed by a small image.
    struct Dvd(Vec<u8>);

    impl SectorSource for Dvd {
        fn sector_count(&self) -> u32 {
            400_000
        }

        fn read_sector(&mut self, lsn: u32, out: &mut [u8; SECTOR_SIZE]) -> std::io::Result<()> {
            let start = lsn as usize * SECTOR_SIZE;
            match self.0.get(start..start + SECTOR_SIZE) {
                Some(sector) => out.copy_from_slice(sector),
                None => out.fill(0x77),
            }
            Ok(())
        }
    }

    #[test]
    fn dvd_reads_carry_sector_headers_and_toc_reports_size() {
        let mut cdvd = cdvd();
        let image = disc::tests::iso_with(&[("SYSTEM.CNF", b"BOOT2 = cdrom0:\\X.ELF;1\n")], 64);
        cdvd.insert_disc(Disc::new(Box::new(Dvd(image))));
        assert_eq!(cdvd.read(reg::DISC_TYPE), Some(DiscType::Ps2Dvd as u8));

        start_read(&mut cdvd, ncmd::DVD_READ, 0x1234, 1, 0);
        let (data, _) = drain(&mut cdvd, DVD_BLOCK);
        assert_eq!(data.len(), DVD_BLOCK);
        assert_eq!(data[..4], [0x20, 0x03, 0x12, 0x34], "layer 0, LSN + 0x30000");
        assert!(data[12..12 + SECTOR_SIZE].iter().all(|&b| b == 0x77));

        assert!(!cdvd.write(reg::NCMD, ncmd::GET_TOC, 0).unwrap());
        assert!(cdvd.job_ignores_dma());
        let (toc, _) = drain(&mut cdvd, 0);
        assert_eq!(toc[..6], [0x04, 0x02, 0xf2, 0x00, 0x86, 0x72]);
        assert_eq!(toc[20..24], (400_000u32 + 0x30000 - 1).to_be_bytes());
        assert_eq!(cdvd.read(reg::INTR_STAT), Some(IRQ_COMMAND_COMPLETE));
    }

    #[test]
    fn nop_with_parameters_is_rejected() {
        let mut cdvd = cdvd();
        cdvd.write(reg::NREADY, 1, 0);
        cdvd.write(reg::NCMD, ncmd::NOP, 0);
        assert_eq!(cdvd.read(reg::ERROR), Some(error::BAD_PARAMETERS));
    }
}
