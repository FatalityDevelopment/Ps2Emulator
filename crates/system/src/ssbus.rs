//! IOP bus configuration registers: the SSBUS address/delay registers for
//! each device (`0x1f80_1000..=0x1f80_1020`, `0x1f80_1400..=0x1f80_1420`),
//! the RAM size register (`0x1f80_1060`) and `ICFG` (`0x1f80_1450`).
//!
//! The IOP kernel and drivers program bus timings here; nothing in this
//! emulator depends on them, so they hold what is written (as in PCSX2,
//! `IopHw.h`). `ICFG` bit 3 selects PS1 mode, which is not emulated.

const FIRST_BANK: u32 = 0x1f80_1000;
const SECOND_BANK: u32 = 0x1f80_1400;
/// Registers per SSBUS bank (`..=0x20`).
const BANK_REGISTERS: usize = 9;
const RAM_SIZE: u32 = 0x1f80_1060;
const ICFG: u32 = 0x1f80_1450;

/// SSBUS configuration state.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Ssbus {
    banks: [[u32; BANK_REGISTERS]; 2],
    ram_size: u32,
    icfg: u32,
}

ps2_state::fields!(Ssbus { banks, ram_size, icfg });

impl Ssbus {
    fn register(&mut self, addr: u32) -> Option<&mut u32> {
        let bank = |base: u32| {
            let offset = addr.wrapping_sub(base);
            (offset & 3 == 0 && (offset as usize) < BANK_REGISTERS * 4)
                .then_some(offset as usize / 4)
        };
        if let Some(n) = bank(FIRST_BANK) {
            return Some(&mut self.banks[0][n]);
        }
        if let Some(n) = bank(SECOND_BANK) {
            return Some(&mut self.banks[1][n]);
        }
        match addr {
            RAM_SIZE => Some(&mut self.ram_size),
            ICFG => Some(&mut self.icfg),
            _ => None,
        }
    }

    pub(crate) fn read(&self, addr: u32) -> Option<u32> {
        // `register` hands out `&mut`; the registers are plain values, so a
        // copy reads the same.
        let mut copy = *self;
        copy.register(addr).map(|value| *value)
    }

    pub(crate) fn write(&mut self, addr: u32, value: u32) -> bool {
        self.register(addr).map(|register| *register = value).is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registers_hold_what_is_written() {
        let mut ssbus = Ssbus::default();
        for addr in [0x1f80_1000, 0x1f80_1020, 0x1f80_1414, 0x1f80_1420, RAM_SIZE, ICFG] {
            assert!(ssbus.write(addr, addr ^ 0x5a5a), "{addr:#x}");
            assert_eq!(ssbus.read(addr), Some(addr ^ 0x5a5a));
        }
    }

    #[test]
    fn neighbouring_registers_are_not_claimed() {
        let mut ssbus = Ssbus::default();
        for addr in [0x1f80_1024, 0x1f80_1040, 0x1f80_1070, 0x1f80_1424, 0x1f80_146c] {
            assert_eq!(ssbus.read(addr), None, "{addr:#x}");
            assert!(!ssbus.write(addr, 1));
        }
    }
}
