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
//! disc N-commands fail with "no disc". Reads, seeks, standby and stop take
//! the time the mechanics need (spin-up, seek, rotation, per-sector read;
//! see `timing`). Behaviour follows PCSX2.

mod disc;
mod iso9660;
mod key;
mod mechacon;
mod nvram;
mod rtc;
mod timing;

pub use disc::{Disc, DiscType, IsoFile, MemoryImage, SECTOR_SIZE, SectorSource};
pub use nvram::{NVRAM_SIZE, NvmLayout, Nvram, REGION_PARAMS_SIZE};
pub use rtc::{DateTime, EE_CLOCK_HZ, Rtc};
use timing::{Medium, Spindle};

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
    /// Disc key bytes 0-4, 5-9 and 10-14 (after `CdReadKey`).
    pub(crate) const KEY_0: u8 = 0x20;
    pub(crate) const KEY_5: u8 = 0x28;
    pub(crate) const KEY_10: u8 = 0x30;
    /// Which parts of the key are valid (key byte 15).
    pub(crate) const KEY_VALID: u8 = 0x38;
    /// XOR applied to the key (always 0).
    pub(crate) const KEY_XOR: u8 = 0x39;
    /// How the drive decrypts the sectors it reads (see [`super::Decrypt`]).
    pub(crate) const DEC_SET: u8 = 0x3a;
}

/// Sector decryption by the drive (`DEC_SET`), as PCSX2's
/// `mechaDecryptBytes`: every byte of a block read is XORed with key byte
/// 4 (bit 0) and then rotated right (bit 1) by bits 4..7 of the setting.
/// `PS2LOGO` reads the encrypted logo in sectors 0..12 this way.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Decrypt(u8);

impl Decrypt {
    /// Decrypts `block` in place with disc key byte `key`.
    fn apply(self, key: u8, block: &mut [u8]) {
        let (xor, rotate) = (self.0 & 1 != 0, self.0 & 2 != 0);
        let shift = u32::from((self.0 >> 4) & 7);
        if !xor && !rotate {
            return;
        }
        for byte in block {
            if xor {
                *byte ^= key;
            }
            if rotate {
                *byte = byte.rotate_right(shift);
            }
        }
    }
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
    pub(crate) const SPIN: u8 = 0x02;
    pub(crate) const READ: u8 = 0x06;
    pub(crate) const PAUSE: u8 = 0x0a;
    pub(crate) const SEEK: u8 = 0x12;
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
    /// Read `remaining` sectors from `lsn` as `block`-byte blocks; the
    /// next one is under the head at EE cycle `due`.
    Read { lsn: u32, remaining: u32, block: usize, due: u64 },
    /// Write the table of contents to the DMA address.
    Toc,
    /// A seek, standby or stop: at EE cycle `due` the head is at `lsn` and
    /// the drive enters `status`.
    Move { lsn: u32, status: u8, due: u64 },
}

impl Job {
    /// EE cycle at which the job can next make progress.
    fn due(self) -> u64 {
        match self {
            Self::Read { due, .. } | Self::Move { due, .. } => due,
            Self::Toc => 0,
        }
    }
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

ps2_state::fields!(Decrypt { 0 });

impl Job {
    fn save(job: &Option<Self>, w: &mut ps2_state::Writer) {
        use ps2_state::State;
        match *job {
            None => 0u8.save(w),
            Some(Self::Read { lsn, remaining, block, due }) => {
                1u8.save(w);
                (lsn, remaining, block, due).save(w);
            }
            Some(Self::Toc) => 2u8.save(w),
            Some(Self::Move { lsn, status, due }) => {
                3u8.save(w);
                (lsn, status, due).save(w);
            }
        }
    }

    fn load(r: &mut ps2_state::Reader<'_>) -> Result<Option<Self>, ps2_state::Error> {
        use ps2_state::State;
        let mut tag = 0u8;
        tag.load(r)?;
        Ok(match tag {
            0 => None,
            1 => {
                let mut v = (0u32, 0u32, 0usize, 0u64);
                v.load(r)?;
                Some(Self::Read { lsn: v.0, remaining: v.1, block: v.2, due: v.3 })
            }
            2 => Some(Self::Toc),
            3 => {
                let mut v = (0u32, 0u8, 0u64);
                v.load(r)?;
                Some(Self::Move { lsn: v.0, status: v.1, due: v.2 })
            }
            other => return Err(ps2_state::Error::invalid(format!("no CDVD job {other}"))),
        })
    }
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
    /// The disc is spinning (no spin-up needed before the next access).
    spinning: bool,
    /// Speed and mode chosen by the last read.
    spindle: Spindle,
    job: Option<Job>,
    /// The key from the last `CdReadKey`.
    key: [u8; 16],
    /// Decryption applied to the sectors read.
    decrypt: Decrypt,
}

/// The drive's state; the disc itself is not part of it. A state saved
/// with a disc in the drive loads only with a disc of the same size in.
impl ps2_state::State for Cdvd {
    fn save(&self, w: &mut ps2_state::Writer) {
        for byte in [self.ready, self.error, self.status, self.status_sticky] {
            byte.save(w);
        }
        for byte in [self.interrupt_status, self.ncmd, self.scmd] {
            byte.save(w);
        }
        for bytes in [&self.ncmd_params, &self.scmd_params, &self.results] {
            bytes.save(w);
        }
        self.result_pos.save(w);
        self.nvram.save(w);
        self.rtc.save(w);
        self.disc.as_ref().map(Disc::sector_count).save(w);
        self.sector.save(w);
        self.spinning.save(w);
        self.spindle.save(w);
        self.key.save(w);
        self.decrypt.save(w);
        Job::save(&self.job, w);
    }

    fn load(&mut self, r: &mut ps2_state::Reader<'_>) -> Result<(), ps2_state::Error> {
        for byte in [&mut self.ready, &mut self.error, &mut self.status, &mut self.status_sticky] {
            byte.load(r)?;
        }
        for byte in [&mut self.interrupt_status, &mut self.ncmd, &mut self.scmd] {
            byte.load(r)?;
        }
        for bytes in [&mut self.ncmd_params, &mut self.scmd_params, &mut self.results] {
            bytes.load(r)?;
        }
        self.result_pos.load(r)?;
        self.nvram.load(r)?;
        self.rtc.load(r)?;
        let mut disc: Option<u32> = None;
        disc.load(r)?;
        let here = self.disc.as_ref().map(Disc::sector_count);
        if disc.is_some() && disc != here {
            return Err(ps2_state::Error::invalid(if here.is_none() {
                "the state was saved with a disc in the drive; insert it first"
            } else {
                "the disc in the drive is not the one the state was saved with"
            }));
        }
        self.sector.load(r)?;
        self.spinning.load(r)?;
        self.spindle.load(r)?;
        self.key.load(r)?;
        self.decrypt.load(r)?;
        self.job = Job::load(r)?;
        Ok(())
    }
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
            spinning: false,
            spindle: Spindle::default(),
            job: None,
            key: [0; 16],
            decrypt: Decrypt::default(),
        }
    }

    /// Inserts `disc` and closes the tray; the drive is spinning, paused
    /// (the disc is detected instantly, like PCSX2's fast boot).
    pub fn insert_disc(&mut self, disc: Disc) {
        self.disc = Some(disc);
        self.status = status::PAUSE;
        self.status_sticky = status::PAUSE;
        self.sector = 0;
        self.spinning = true;
    }

    /// Opens the tray and removes the disc.
    pub fn eject_disc(&mut self) -> Option<Disc> {
        self.status = status::TRAY_OPEN;
        self.status_sticky |= status::TRAY_OPEN;
        self.job = None;
        self.spinning = false;
        self.disc.take()
    }

    /// The disc in the drive.
    pub fn disc(&self) -> Option<&Disc> {
        self.disc.as_ref()
    }

    /// The disc in the drive, to read files from.
    pub fn disc_mut(&mut self) -> Option<&mut Disc> {
        self.disc.as_mut()
    }

    /// Whether a read or TOC request is waiting for the DMA pump.
    #[inline]
    pub fn has_job(&self) -> bool {
        self.job.is_some()
    }

    /// EE cycle at which the pending job can next make progress
    /// (`u64::MAX` without a job). Calling [`Cdvd::transfer`] earlier does
    /// nothing.
    #[inline]
    pub fn next_due(&self) -> u64 {
        self.job.map_or(u64::MAX, Job::due)
    }

    /// Whether the pending job completes without a running DMA (`GetToc`,
    /// seeks).
    pub fn job_ignores_dma(&self) -> bool {
        matches!(self.job, Some(Job::Toc | Job::Move { .. }))
    }

    /// Advances the pending job at EE cycle `now` with up to `budget` bytes
    /// of DMA space, passing each block read by then to `sink`. Returns
    /// `None` without a job.
    pub fn transfer(
        &mut self,
        now: u64,
        budget: usize,
        mut sink: impl FnMut(&[u8]),
    ) -> Option<Transfer> {
        let job = self.job?;
        let mut result = Transfer { bytes: 0, finished: false, release_dma: false };
        match job {
            Job::Move { lsn, status, due } => {
                if now >= due {
                    self.sector = lsn;
                    self.spinning = status != status::STOP;
                    self.job = None;
                    self.status = status;
                    self.complete(0);
                    result.finished = true;
                }
            }
            Job::Toc => {
                let toc = self.toc();
                sink(&toc);
                result.bytes = toc.len();
                self.finish(None);
                (result.finished, result.release_dma) = (true, true);
            }
            Job::Read { mut lsn, mut remaining, block, mut due } => {
                let medium = self.medium();
                let mut buffer = vec![0u8; block];
                while remaining > 0 && budget - result.bytes >= block && due <= now {
                    if self.format_block(lsn, &mut buffer).is_err() {
                        self.finish(Some(error::END_OF_DISC));
                        (result.finished, result.release_dma) = (true, true);
                        return Some(result);
                    }
                    self.decrypt.apply(self.key[4], &mut buffer);
                    sink(&buffer);
                    result.bytes += block;
                    self.status = status::READ;
                    (lsn, remaining) = (lsn + 1, remaining - 1);
                    due += self.spindle.sector_time(medium, self.radial(lsn));
                }
                self.sector = lsn;
                if remaining == 0 {
                    self.finish(None);
                    (result.finished, result.release_dma) = (true, true);
                } else {
                    self.job = Some(Job::Read { lsn, remaining, block, due });
                    result.release_dma = budget - result.bytes < block;
                }
            }
        }
        Some(result)
    }

    /// Reads register `offset`; `None` for registers that are not modelled.
    /// Reading `ERROR` clears it and `SDATAOUT` pops a result byte.
    pub fn read(&mut self, offset: u8) -> Option<u8> {
        match offset {
            reg::ERROR => Some(std::mem::take(&mut self.error)),
            reg::SDATAOUT => Some(self.pop_result()),
            _ => self.peek(offset),
        }
    }

    /// Register `offset` as a read returns it, without a read's side
    /// effects.
    pub fn peek(&self, offset: u8) -> Option<u8> {
        Some(match offset {
            reg::NCMD => self.ncmd,
            reg::NREADY => self.ready,
            reg::ERROR => self.error,
            reg::BREAK | reg::RSV => 0,
            reg::INTR_STAT => self.interrupt_status,
            reg::STATUS => self.status,
            reg::STATUS_STICKY => self.status_sticky,
            reg::DISC_TYPE => self.disc.as_ref().map_or(DISC_TYPE_NONE, |d| d.kind() as u8),
            reg::SPEED => self.speed(),
            reg::SCMD => self.scmd,
            reg::SREADY => self.sready(),
            reg::SDATAOUT => self.results.get(self.result_pos).copied().unwrap_or(0),
            reg::KEY_0..=0x24 => self.key[usize::from(offset - reg::KEY_0)],
            reg::KEY_5..=0x2c => self.key[usize::from(offset - reg::KEY_5) + 5],
            reg::KEY_10..=0x34 => self.key[usize::from(offset - reg::KEY_10) + 10],
            reg::KEY_VALID => self.key[15],
            reg::KEY_XOR => 0,
            reg::DEC_SET => self.decrypt.0,
            _ => return None,
        })
    }

    /// Writes register `offset` at EE cycle `now`. Returns `Some(raise)`
    /// when handled, where `raise` asks for the IOP CDVD interrupt.
    pub fn write(&mut self, offset: u8, value: u8, now: u64) -> Option<bool> {
        let mut interrupt = false;
        match offset {
            reg::NCMD => interrupt = self.n_command(value, now),
            reg::NREADY => {
                if self.ncmd_params.len() < 16 {
                    self.ncmd_params.push(value);
                }
            }
            reg::ERROR | reg::BREAK | reg::STATUS | reg::DISC_TYPE => {}
            reg::INTR_STAT => self.interrupt_status &= !value,
            reg::DEC_SET => self.decrypt = Decrypt(value),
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

    fn medium(&self) -> Medium {
        if self.is_dvd() { Medium::Dvd } else { Medium::Cd }
    }

    /// Starts a timed job; the drive is busy in `status` until it ends.
    fn begin(&mut self, job: Job, status: u8) {
        self.job = Some(job);
        self.status = status;
        self.ready = READY_BUSY | ready::MECHA_INIT | ready::DEV9_CONNECTED;
    }

    /// When a seek (or read, `read`) from the current head position to
    /// `lsn`, started at `now`, reaches its target. Spins the disc up.
    fn arrival(&mut self, now: u64, lsn: u32, read: bool) -> u64 {
        let delta = self.sector.abs_diff(lsn);
        let to = self.radial(lsn);
        let time = self.spindle.access_time(self.medium(), delta, to, self.spinning, read);
        self.spinning = true;
        now + time
    }

    /// Layer 1 start of a dual-layer disc.
    fn layer1_start(&self) -> Option<u32> {
        self.disc.as_ref().and_then(Disc::layer1_start)
    }

    /// Radial position of `lsn` (layer 1 restarts from the centre).
    fn radial(&self, lsn: u32) -> u32 {
        match self.layer1_start() {
            Some(start) if lsn >= start => lsn - start,
            _ => lsn,
        }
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

    /// Starts an N-command at EE cycle `now`; returns whether to raise the
    /// interrupt now. Reads, seeks, standby, stop and `GetToc` complete
    /// later, from [`Cdvd::transfer`].
    fn n_command(&mut self, command: u8, now: u64) -> bool {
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
                self.spinning = false;
                Ok(None)
            }
            _ if !self.has_disc() => Err(error::NO_DISC),
            ncmd::PAUSE => {
                // Pausing abandons a read or seek in progress.
                self.job = None;
                Ok(Some(status::PAUSE))
            }
            ncmd::STANDBY | ncmd::SEEK => {
                let lsn = if command == ncmd::SEEK { u32_param(0) } else { 0 };
                let due = self.arrival(now, lsn, false);
                self.begin(Job::Move { lsn, status: status::PAUSE, due }, status::SEEK);
                Ok(None)
            }
            ncmd::STOP => {
                let job = Job::Move { lsn: 0, status: status::STOP, due: now + timing::SPIN_DOWN };
                self.begin(job, status::SPIN);
                Ok(None)
            }
            ncmd::READ | ncmd::DVD_READ => {
                let spindle =
                    Spindle::from_param(params.get(9).copied().unwrap_or(0), self.medium());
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
                block.and_then(|block| {
                    self.spindle = spindle.ok_or(error::BAD_PARAMETERS)?;
                    let (lsn, remaining) = (u32_param(0), u32_param(4));
                    let due = self.arrival(now, lsn, true);
                    self.begin(Job::Read { lsn, remaining, block, due }, status::SEEK);
                    Ok(None)
                })
            }
            ncmd::GET_TOC => {
                self.job = Some(Job::Toc);
                Ok(None)
            }
            ncmd::READ_KEY => {
                let serial =
                    self.disc.as_ref().and_then(Disc::boot_path).and_then(key::disc_serial);
                self.key = key::read_key(serial.as_deref(), u32_param(3));
                Ok(None)
            }
            ncmd::CHANGE_SPINDLE => Ok(None),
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
                // Header: layer, sector number on that layer (big-endian),
                // then zeros. Both PTP layers number from 0x30000.
                let radial = self.radial(lsn);
                let number = (radial + DVD_LSN_OFFSET).to_be_bytes();
                buffer[0] = 0x20 | u8::from(radial != lsn);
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

    /// `GetToc` result, as PCSX2 builds it for ISO images. DVDs return
    /// the DVD structure (single or dual layer, PTP); CDs one Mode 1 data
    /// track starting at LSN 0.
    fn toc(&self) -> Vec<u8> {
        let Some(disc) = &self.disc else { return Vec::new() };
        if !disc.kind().is_dvd() {
            return cd_toc(disc.sector_count());
        }
        let mut toc = vec![0u8; 2048];
        // Layer 0 ends just before layer 1, or at the end of the disc.
        let (header, layers, end) = match disc.layer1_start() {
            Some(start) => ([0x24, 0x02, 0xf2, 0x00, 0x41, 0x95], [0x21, 0x10], start),
            None => ([0x04, 0x02, 0xf2, 0x00, 0x86, 0x72], [0x01, 0x00], disc.sector_count()),
        };
        toc[..6].copy_from_slice(&header);
        toc[12..20].copy_from_slice(&[0x01, 0x02, layers[0], layers[1], 0x00, 0x03, 0x00, 0x00]);
        toc[20..24].copy_from_slice(&(end + DVD_LSN_OFFSET - 1).to_be_bytes());
        toc
    }
}

/// CD table of contents: first (0xA0) and last (0xA1) track, lead-out
/// (0xA2) at the end of the disc, then 10-byte entries per track (here
/// one Mode 1 data track at LSN 0).
fn cd_toc(sectors: u32) -> Vec<u8> {
    const MODE1_TRACK: u8 = 0x41;
    const TRACK1: usize = 40;
    let mut toc = vec![0u8; 1024];
    toc[0] = MODE1_TRACK;
    (toc[2], toc[7]) = (0xa0, 0x01);
    (toc[12], toc[17]) = (0xa1, 0x01);
    toc[22] = 0xa2;
    toc[27..30].copy_from_slice(&msf(sectors));
    (toc[TRACK1], toc[TRACK1 + 2]) = (MODE1_TRACK, 0x01);
    toc[TRACK1 + 7..TRACK1 + 10].copy_from_slice(&msf(0));
    toc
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
        assert_eq!(cdvd.read(0x40), None);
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

    /// Pumps the job with `budget`-byte DMA buffers, as soon as it can make
    /// progress, until it finishes.
    fn drain(cdvd: &mut Cdvd, budget: usize) -> (Vec<u8>, usize) {
        let (mut data, mut buffers, mut left) = (Vec::new(), 0, budget);
        while let Some(transfer) =
            cdvd.transfer(cdvd.next_due(), left, |block| data.extend_from_slice(block))
        {
            left = left.saturating_sub(transfer.bytes); // GetToc ignores the budget
            if transfer.release_dma {
                (buffers, left) = (buffers + 1, budget);
            }
            if transfer.finished {
                break;
            }
        }
        (data, buffers)
    }

    #[test]
    fn read_key_fills_the_key_registers_from_the_serial() {
        let mut cdvd = cdvd();
        let config = b"BOOT2 = cdrom0:\\SLUS_123.45;1\n";
        let image = disc::tests::iso_with(&[("SYSTEM.CNF", config)], 64);
        cdvd.insert_disc(Disc::new(Box::new(MemoryImage(image))));
        for byte in [0, 0, 0, 75, 0, 0, 0] {
            cdvd.write(reg::NREADY, byte, 0);
        }
        assert_eq!(cdvd.write(reg::NCMD, ncmd::READ_KEY, 0), Some(true));
        let expected = key::read_key(Some("SLUS-12345"), 75);
        let head: Vec<u8> = (reg::KEY_0..=0x24).map(|r| cdvd.read(r).unwrap()).collect();
        assert_eq!(head, expected[..5]);
        assert_eq!(cdvd.read(reg::KEY_10 + 4), Some(expected[14]));
        assert_eq!(cdvd.read(reg::KEY_VALID), Some(0x05));
        assert_eq!(cdvd.read(reg::KEY_XOR), Some(0));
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
        assert_eq!(cdvd.read(reg::STATUS), Some(status::SEEK));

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
    fn dec_set_decrypts_the_sectors_read_with_key_byte_4() {
        let mut cdvd = cdvd();
        cdvd.insert_disc(cd_disc(64));
        cdvd.key[4] = 0xdd;
        // XOR only: SOCOM II's logo background (0xdd) becomes black.
        cdvd.write(reg::DEC_SET, 0x01, 0);
        assert_eq!(cdvd.read(reg::DEC_SET), Some(0x01));
        start_read(&mut cdvd, ncmd::READ, 0x40, 1, 0);
        let (data, _) = drain(&mut cdvd, SECTOR_SIZE);
        assert!(data.iter().all(|&b| b == 0x40 ^ 0xdd));
        // XOR, then rotate right by 3.
        cdvd.write(reg::DEC_SET, 0x33, 0);
        start_read(&mut cdvd, ncmd::READ, 0x3f, 1, 0);
        let (data, _) = drain(&mut cdvd, SECTOR_SIZE);
        assert!(data.iter().all(|&b| b == (0x3f ^ 0xdd_u8).rotate_right(3)));
        // Off again: sectors come through as stored.
        cdvd.write(reg::DEC_SET, 0, 0);
        start_read(&mut cdvd, ncmd::READ, 0x3f, 1, 0);
        let (data, _) = drain(&mut cdvd, SECTOR_SIZE);
        assert!(data.iter().all(|&b| b == 0x3f));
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

    /// A dual-layer DVD: layer 0's volume ends at `LAYER1`, where layer
    /// 1's volume descriptor sits; other sectors are filled with 0x77.
    struct DualLayer(Vec<u8>);

    const LAYER1: u32 = 300_000;

    impl SectorSource for DualLayer {
        fn sector_count(&self) -> u32 {
            500_000
        }

        fn read_sector(&mut self, lsn: u32, out: &mut [u8; SECTOR_SIZE]) -> std::io::Result<()> {
            let start = lsn as usize * SECTOR_SIZE;
            match self.0.get(start..start + SECTOR_SIZE) {
                Some(sector) => out.copy_from_slice(sector),
                None => out.fill(0x77),
            }
            if lsn == LAYER1 {
                out[..6].copy_from_slice(b"\x01CD001");
            }
            Ok(())
        }
    }

    #[test]
    fn dual_layer_dvd_headers_and_toc_follow_the_layer_break() {
        let mut cdvd = cdvd();
        let mut image = disc::tests::iso_with(&[("SYSTEM.CNF", b"BOOT2 = cdrom0:\\X.ELF;1\n")], 64);
        image[16 * SECTOR_SIZE + 80..16 * SECTOR_SIZE + 84].copy_from_slice(&LAYER1.to_le_bytes());
        cdvd.insert_disc(Disc::new(Box::new(DualLayer(image))));
        assert_eq!(cdvd.disc().unwrap().layer1_start(), Some(LAYER1));

        start_read(&mut cdvd, ncmd::DVD_READ, LAYER1 - 1, 2, 0);
        let (data, _) = drain(&mut cdvd, 2 * DVD_BLOCK);
        assert_eq!(data[..4], [0x20, 0x07, 0x93, 0xdf], "layer 0, LSN 299999 + 0x30000");
        assert_eq!(data[DVD_BLOCK..DVD_BLOCK + 4], [0x21, 0x03, 0x00, 0x00], "layer 1 restarts");

        cdvd.write(reg::NCMD, ncmd::GET_TOC, 0);
        let (toc, _) = drain(&mut cdvd, 0);
        assert_eq!(toc[..6], [0x24, 0x02, 0xf2, 0x00, 0x41, 0x95]);
        assert_eq!(toc[14..16], [0x21, 0x10], "PTP");
        assert_eq!(toc[20..24], (LAYER1 + 0x30000 - 1).to_be_bytes());
    }

    #[test]
    fn cd_toc_lists_one_data_track_and_the_lead_out() {
        let mut cdvd = cdvd();
        cdvd.insert_disc(cd_disc(64));
        cdvd.write(reg::NCMD, ncmd::GET_TOC, 0);
        let (toc, _) = drain(&mut cdvd, 0);
        assert_eq!(toc.len(), 1024);
        assert_eq!((toc[0], toc[2], toc[7], toc[12], toc[17]), (0x41, 0xa0, 1, 0xa1, 1));
        assert_eq!(toc[22..30], [0xa2, 0, 0, 0, 0, 0x00, 0x02, 0x64], "lead-out at 0:02:64");
        assert_eq!(toc[40..50], [0x41, 0, 1, 0, 0, 0, 0, 0x00, 0x02, 0x00], "track 1 at 0:02:00");
    }

    #[test]
    fn reads_wait_for_the_seek_and_each_sector() {
        let mut cdvd = cdvd();
        cdvd.insert_disc(cd_disc(64));
        // From the centre to LSN 40: a fast seek, then 24x CLV (capped 10.3x).
        start_read(&mut cdvd, ncmd::READ, 40, 2, 0);
        let spindle = Spindle::from_param(0, Medium::Cd).unwrap();
        let first = spindle.access_time(Medium::Cd, 40, 40, true, true);
        assert_eq!(cdvd.next_due(), first);
        let mut sink = |_: &[u8]| {};
        let early = cdvd.transfer(first - 1, 8 * SECTOR_SIZE, &mut sink).unwrap();
        assert_eq!(early.bytes, 0, "still seeking");
        assert_eq!(cdvd.read(reg::STATUS), Some(status::SEEK));

        let one = cdvd.transfer(first, 8 * SECTOR_SIZE, &mut sink).unwrap();
        assert_eq!((one.bytes, one.finished, one.release_dma), (SECTOR_SIZE, false, false));
        assert_eq!(cdvd.read(reg::STATUS), Some(status::READ));
        let second = first + spindle.sector_time(Medium::Cd, 41);
        assert_eq!(cdvd.next_due(), second);
        assert!(cdvd.transfer(second, 8 * SECTOR_SIZE, &mut sink).unwrap().finished);

        // The head is now at 42: reading on (issued at cycle 0) needs only
        // half a revolution.
        start_read(&mut cdvd, ncmd::READ, 43, 1, 0);
        let half_turn = spindle.rotation_time(Medium::Cd, 43) / 2;
        assert_eq!(cdvd.next_due(), half_turn + spindle.sector_time(Medium::Cd, 43));
    }

    #[test]
    fn seek_standby_and_stop_complete_later() {
        let mut cdvd = cdvd();
        cdvd.insert_disc(cd_disc(64));
        cdvd.write(reg::NREADY, 30, 0);
        for _ in 0..3 {
            cdvd.write(reg::NREADY, 0, 0);
        }
        assert_eq!(cdvd.write(reg::NCMD, ncmd::SEEK, 100), Some(false));
        assert!(cdvd.job_ignores_dma());
        assert_eq!(
            (cdvd.read(reg::STATUS), cdvd.read(reg::NREADY).unwrap() & READY_BUSY),
            (Some(status::SEEK), READY_BUSY)
        );
        let due = cdvd.next_due();
        assert!(due > 100);
        assert!(!cdvd.transfer(due - 1, 0, |_| {}).unwrap().finished);
        assert!(cdvd.transfer(due, 0, |_| {}).unwrap().finished);
        assert_eq!(cdvd.read(reg::STATUS), Some(status::PAUSE));
        assert_eq!(cdvd.sector, 30);

        assert_eq!(cdvd.write(reg::NCMD, ncmd::STOP, 0), Some(false));
        assert_eq!(cdvd.read(reg::STATUS), Some(status::SPIN));
        assert_eq!(cdvd.next_due(), timing::SPIN_DOWN);
        drain(&mut cdvd, 0);
        assert_eq!(cdvd.read(reg::STATUS), Some(status::STOP));

        // A stopped disc spins up again for standby.
        cdvd.write(reg::NCMD, ncmd::STANDBY, 0);
        assert_eq!(cdvd.next_due(), timing::SPIN_UP);
        drain(&mut cdvd, 0);
        assert_eq!(cdvd.read(reg::STATUS), Some(status::PAUSE));
        assert!(cdvd.spinning);
    }

    #[test]
    fn pause_abandons_a_read_and_bad_speeds_are_rejected() {
        let mut cdvd = cdvd();
        cdvd.insert_disc(cd_disc(64));
        start_read(&mut cdvd, ncmd::READ, 40, 4, 0);
        assert_eq!(cdvd.write(reg::NCMD, ncmd::PAUSE, 0), Some(true));
        assert!(!cdvd.has_job());
        assert_eq!(cdvd.read(reg::STATUS), Some(status::PAUSE));

        // Speed field 6 does not exist.
        let params = [40u32.to_le_bytes(), 1u32.to_le_bytes()].concat();
        for byte in params.into_iter().chain([0, 6, 0]) {
            cdvd.write(reg::NREADY, byte, 0);
        }
        assert_eq!(cdvd.write(reg::NCMD, ncmd::READ, 0), Some(true));
        assert_eq!(cdvd.read(reg::ERROR), Some(error::BAD_PARAMETERS));
    }

    #[test]
    fn nop_with_parameters_is_rejected() {
        let mut cdvd = cdvd();
        cdvd.write(reg::NREADY, 1, 0);
        cdvd.write(reg::NCMD, ncmd::NOP, 0);
        assert_eq!(cdvd.read(reg::ERROR), Some(error::BAD_PARAMETERS));
    }
}
