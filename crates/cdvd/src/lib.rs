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
//! Only an empty drive is modelled so far: disc N-commands fail with
//! "no disc", which is what a console with no game inserted reports.

mod mechacon;
mod nvram;
mod rtc;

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
}

/// Error codes reported through `ERROR`.
mod error {
    pub(crate) const NO_DISC: u8 = 0x12;
    pub(crate) const BAD_PARAMETERS: u8 = 0x22;
}

/// The CDVD drive and MechaCon.
#[derive(Debug, Clone)]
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
        }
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
            reg::DISC_TYPE => DISC_TYPE_NONE,
            // The spindle is stopped without a disc.
            reg::SPEED => 0,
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
        false
    }

    fn sready(&self) -> u8 {
        if self.result_pos >= self.results.len() { SREADY_EMPTY } else { 0 }
    }

    fn pop_result(&mut self) -> u8 {
        let value = self.results.get(self.result_pos).copied().unwrap_or(0);
        self.result_pos = (self.result_pos + 1).min(self.results.len());
        value
    }

    /// Starts an N-command; returns whether to raise the interrupt.
    fn n_command(&mut self, command: u8) -> bool {
        self.ncmd = command;
        let params = std::mem::take(&mut self.ncmd_params);
        self.error = match command {
            ncmd::NOP | ncmd::RESET if !params.is_empty() => error::BAD_PARAMETERS,
            ncmd::NOP => 0,
            ncmd::RESET => {
                self.status = status::STOP;
                self.scmd_params.clear();
                0
            }
            _ => error::NO_DISC,
        };
        self.ready = ready::READY | ready::MECHA_INIT | ready::DEV9_CONNECTED;
        if self.error != 0 {
            self.ready |= ready::ERROR;
        }
        self.interrupt_status |= IRQ_COMMAND_COMPLETE;
        true
    }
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

    #[test]
    fn nop_with_parameters_is_rejected() {
        let mut cdvd = cdvd();
        cdvd.write(reg::NREADY, 1, 0);
        cdvd.write(reg::NCMD, ncmd::NOP, 0);
        assert_eq!(cdvd.read(reg::ERROR), Some(error::BAD_PARAMETERS));
    }
}
