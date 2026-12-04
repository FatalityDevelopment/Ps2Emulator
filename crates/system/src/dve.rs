//! The "BA0" window at `0x1a00_0000`: the command interface of the DVE
//! (digital video encoder) on later consoles.
//!
//! The boot ROM sends DVE commands while initialising the GS and polls the
//! status register until it reports "ready". Real register semantics are
//! undocumented; this follows PCSX2's model (`Memory.cpp`, `ba0R16` /
//! `ba0W16`), which only handles 16-bit accesses:
//!
//! | Offset | Register |
//! |---|---|
//! | `0x00` | command: bit 7 starts, bits 0..3 give the transfer size |
//! | `0x02` | mode: `0x43` write, `0x42` read, `0x41`/`0x4f` fail |
//! | `0x06` | status: bit 1 ready, bit 0 error; writes clear both |
//! | `0x0a` | power: 0 = off (reported as an error) |
//! | `0x10..` | data: register number, then values |
//!
//! A started command counts up the status register on each poll, so the
//! ready bit appears on the second read after it starts.

/// Base of the BA0 window.
pub const BASE: u32 = 0x1a00_0000;
/// End of the BA0 window (64 KiB, as PCSX2 maps it).
pub const END: u32 = 0x1a01_0000;

const COMMAND: usize = 0x00;
const MODE: usize = 0x02;
const STATUS: usize = 0x06;
const POWER: usize = 0x0a;
const DATA: usize = 0x10;

const COMMAND_START: u16 = 0x80;
const MODE_READ: u16 = 0x42;
const MODE_WRITE: u16 = 0x43;
const MODE_FAIL: [u16; 2] = [0x41, 0x4f];
const STATUS_ERROR: u16 = 1 << 0;
const STATUS_READY: u16 = 1 << 1;
/// Status counts up to this value while a command executes.
const STATUS_DONE: u16 = 3;

/// DVE command interface state.
#[derive(Debug, Clone)]
pub struct Dve {
    /// Interface registers, indexed by byte offset (as PCSX2).
    regs: [u16; 256],
    /// The encoder's own registers, reached through commands.
    dve_regs: [u16; 256],
    current_reg: u8,
    executing: bool,
    error: bool,
}

impl Default for Dve {
    fn default() -> Self {
        let mut regs = [0; 256];
        regs[POWER] = 1;
        Self { regs, dve_regs: [0; 256], current_reg: 0, executing: false, error: false }
    }
}

ps2_state::fields!(Dve { regs, dve_regs, current_reg, executing, error });

impl Dve {
    /// 16-bit read of `addr` in the BA0 window.
    pub(crate) fn read16(&mut self, addr: u32) -> u16 {
        let offset = (addr & 0xff) as usize;
        if offset != STATUS {
            return self.regs[offset & 0x1f];
        }
        let mut value = self.regs[STATUS] & STATUS_READY;
        if self.error {
            value |= STATUS_ERROR;
        }
        if self.executing && self.regs[STATUS] < STATUS_DONE {
            self.regs[STATUS] += 1;
        } else {
            self.executing = false;
        }
        value
    }

    /// 16-bit write of `value` to `addr` in the BA0 window.
    pub(crate) fn write16(&mut self, addr: u32, value: u16) {
        let offset = (addr & 0xff) as usize;
        if offset == STATUS {
            self.regs[STATUS] &= !(STATUS_READY | STATUS_ERROR);
        } else {
            self.regs[offset] = value;
        }
        match offset {
            COMMAND => self.command(),
            POWER => self.error = value == 0,
            _ => {}
        }
    }

    /// A write to the command register: runs it if bit 7 is set.
    fn command(&mut self) {
        let mode = self.regs[MODE];
        if MODE_FAIL.contains(&mode) {
            self.error = true;
            return;
        }
        let command = self.regs[COMMAND];
        if command & COMMAND_START == 0 {
            return;
        }
        let size = usize::from(command & 0xf);
        match mode {
            MODE_WRITE => {
                // The first data word selects the register; PCSX2 stores
                // every following word into that same register.
                self.current_reg = self.regs[DATA] as u8;
                for k in 0..size.saturating_sub(1) {
                    self.dve_regs[usize::from(self.current_reg)] = self.regs[DATA + 2 + k];
                }
            }
            MODE_READ => {
                let value = self.dve_regs[usize::from(self.current_reg)];
                self.regs[DATA..DATA + size].fill(value);
            }
            _ => return,
        }
        self.executing = true;
        self.error = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reg(offset: usize) -> u32 {
        BASE + offset as u32
    }

    #[test]
    fn started_command_becomes_ready_on_the_second_poll() {
        let mut dve = Dve::default();
        dve.write16(reg(STATUS), 0xffff);
        dve.write16(reg(MODE), MODE_WRITE);
        dve.write16(reg(DATA), 0x05);
        dve.write16(reg(DATA + 2), 0x1234);
        dve.write16(reg(COMMAND), COMMAND_START | 2);
        let polls: Vec<u16> = (0..4).map(|_| dve.read16(reg(STATUS))).collect();
        assert_eq!(polls, [0, 0, STATUS_READY, STATUS_READY]);
        assert_eq!(dve.dve_regs[5], 0x1234);
    }

    #[test]
    fn read_command_fills_the_data_registers() {
        let mut dve = Dve::default();
        dve.write16(reg(MODE), MODE_WRITE);
        dve.write16(reg(DATA), 0x07);
        dve.write16(reg(DATA + 2), 0xbeef);
        dve.write16(reg(COMMAND), COMMAND_START | 2);
        dve.write16(reg(MODE), MODE_READ);
        dve.write16(reg(COMMAND), COMMAND_START | 3);
        assert_eq!([0, 1, 2].map(|k| dve.read16(reg(DATA + k))), [0xbeef; 3]);
    }

    #[test]
    fn failing_mode_and_power_off_report_an_error() {
        let mut dve = Dve::default();
        dve.write16(reg(MODE), 0x41);
        dve.write16(reg(COMMAND), COMMAND_START | 1);
        assert_eq!(dve.read16(reg(STATUS)), STATUS_ERROR);

        let mut dve = Dve::default();
        dve.write16(reg(POWER), 0);
        assert_eq!(dve.read16(reg(STATUS)), STATUS_ERROR);
        dve.write16(reg(POWER), 1);
        assert_eq!(dve.read16(reg(STATUS)), 0);
    }

    #[test]
    fn idle_status_stays_clear_and_other_registers_read_back() {
        let mut dve = Dve::default();
        assert_eq!([0; 3].map(|_| dve.read16(reg(STATUS))), [0; 3]);
        assert_eq!(dve.read16(reg(POWER)), 1);
        dve.write16(reg(0x0c), 0x55);
        assert_eq!(dve.read16(reg(0x0c)), 0x55);
    }
}
