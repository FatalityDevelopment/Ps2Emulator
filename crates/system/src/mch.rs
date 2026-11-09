//! Memory controller hub (MCH): the RDRAM initialisation handshake.
//!
//! The BIOS configures the RDRAM devices through `MCH_RICM` (command) and
//! reads results back through `MCH_DRD`. Only the responses the boot ROM
//! checks are modelled: two RDRAM devices are reported, then the
//! enumeration ends.

/// `MCH_RICM` physical address.
pub const MCH_RICM: u32 = 0x1000_f430;
/// `MCH_DRD` physical address.
pub const MCH_DRD: u32 = 0x1000_f440;

const DEVICE_COUNT: u32 = 2;
const BUSY: u32 = 1 << 31;

/// MCH state.
#[derive(Debug, Clone, Default)]
pub struct Mch {
    ricm: u32,
    drd: u32,
    device_id: u32,
}

impl Mch {
    pub(crate) fn read(&mut self, addr: u32) -> Option<u32> {
        match addr {
            MCH_RICM => Some(self.ricm),
            MCH_DRD => Some(self.read_drd()),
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
