//! Memory controller hub (MCH): the RDRAM initialisation handshake.
//!
//! The BIOS configures the RDRAM devices through `MCH_RICM` (command) and
//! reads results back through `MCH_DRD`. Only the responses the boot ROM
//! checks are modelled: two RDRAM devices are reported, then the
//! enumeration ends.
//!
//! The rest of the MCH page (`0x1000_f400..0x1000_f500`) holds what is
//! written, except `0x1000_f410`, which reads 0 (as in PCSX2).

/// `MCH_RICM` physical address.
pub const MCH_RICM: u32 = 0x1000_f430;
/// `MCH_DRD` physical address.
pub const MCH_DRD: u32 = 0x1000_f440;

const PAGE_BASE: u32 = 0x1000_f400;
const PAGE_END: u32 = 0x1000_f500;
/// Reads as 0 whatever was written (PCSX2 `HwRead.cpp`).
const READS_ZERO: u32 = 0x1000_f410;

const DEVICE_COUNT: u32 = 2;
const BUSY: u32 = 1 << 31;

/// MCH state.
#[derive(Debug, Clone, Default)]
pub struct Mch {
    ricm: u32,
    drd: u32,
    device_id: u32,
    /// Other registers of the page, one per quadword.
    other: [u32; 16],
}

ps2_state::fields!(Mch { ricm, drd, device_id, other });

impl Mch {
    pub(crate) fn read(&mut self, addr: u32) -> Option<u32> {
        if addr == MCH_DRD { Some(self.read_drd()) } else { self.peek(addr) }
    }

    /// A register as a read returns it, for registers a read does not
    /// change (all but `MCH_DRD`).
    pub(crate) fn peek(&self, addr: u32) -> Option<u32> {
        match addr {
            MCH_RICM => Some(self.ricm),
            READS_ZERO => Some(0),
            PAGE_BASE..PAGE_END if addr & 0xf == 0 => Some(self.other[page_index(addr)]),
            _ => None,
        }
    }

    pub(crate) fn write(&mut self, addr: u32, value: u32) -> bool {
        match addr {
            MCH_RICM => {
                let (register, command) = ((value >> 16) & 0xfff, (value >> 6) & 0xf);
                let broadcast = self.drd & (1 << 7) == 0;
                if register == 0x21 && command == 0x1 && broadcast {
                    self.device_id = 0;
                }
                self.ricm = value & !BUSY;
            }
            MCH_DRD => self.drd = value,
            PAGE_BASE..PAGE_END if addr & 0xf == 0 => self.other[page_index(addr)] = value,
            _ => return false,
        }
        true
    }

    fn read_drd(&mut self) -> u32 {
        let (register, command) = ((self.ricm >> 16) & 0xfff, (self.ricm >> 6) & 0xf);
        if command != 0 {
            return 0;
        }
        match register {
            0x21 if self.device_id < DEVICE_COUNT => {
                self.device_id += 1;
                0x1f
            }
            0x23 => 0x0d0d,
            0x24 => 0x0090,
            0x40 => self.ricm & 0x1f,
            _ => 0,
        }
    }
}

fn page_index(addr: u32) -> usize {
    ((addr - PAGE_BASE) >> 4) as usize
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn other_page_registers_hold_values_except_f410() {
        let mut mch = Mch::default();
        assert!(mch.write(0x1000_f400, 4));
        assert!(mch.write(READS_ZERO, 0x207_f08f));
        assert_eq!(mch.read(0x1000_f400), Some(4));
        assert_eq!(mch.read(READS_ZERO), Some(0));
        assert_eq!(mch.read(0x1000_f404), None);
        assert_eq!(mch.read(PAGE_END), None);
    }
}
