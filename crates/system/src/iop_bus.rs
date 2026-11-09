//! The IOP's physical address space, as a view over [`SystemBus`].
//!
//! IOP RAM, the boot ROM and the SIF registers are shared with the EE side,
//! so the IOP bus borrows the system bus rather than owning copies.
//!
//! The IOP runs in slices behind the EE, so time-dependent devices (timers)
//! are evaluated at the IOP's own time, carried in [`IopBus::now`].

use ps2_cdvd::{CDVD_BASE, CDVD_END};
use ps2_iop::Bus;

use crate::{
    bus::{BIOS_BASE, BIOS_END, SystemBus},
    iop_intc::{I_CTRL, I_STAT},
    iop_timers::IopTimers,
    sif,
};

/// IOP RAM (2 MiB) is mirrored across the first 8 MiB.
const RAM_WINDOW: u32 = 0x0080_0000;
const SCRATCHPAD_BASE: u32 = 0x1f80_0000;
const SCRATCHPAD_END: u32 = 0x1f80_0400;
/// KSEG2 cache control register.
const CACHE_CONTROL: u32 = 0xfffe_0130;

/// The IOP bus for one instruction.
pub struct IopBus<'a> {
    /// Shared system state.
    pub bus: &'a mut SystemBus,
    /// Current IOP time, in EE cycles.
    pub now: u64,
}

impl IopBus<'_> {
    #[inline(always)]
    fn read<const N: usize>(&mut self, addr: u32) -> [u8; N] {
        if addr < RAM_WINDOW { self.bus.iop_ram.read(addr) } else { self.read_slow(addr) }
    }

    #[inline(always)]
    fn write<const N: usize>(&mut self, addr: u32, bytes: [u8; N]) {
        if addr < RAM_WINDOW {
            self.bus.iop_ram.write(addr, bytes);
        } else {
            self.write_slow(addr, bytes);
        }
    }

    #[inline(never)]
    fn read_slow<const N: usize>(&mut self, addr: u32) -> [u8; N] {
        match addr {
            BIOS_BASE..BIOS_END => self.bus.bios.read(addr - BIOS_BASE),
            SCRATCHPAD_BASE..SCRATCHPAD_END => self.bus.iop_scratchpad.read(addr - SCRATCHPAD_BASE),
            CDVD_BASE..CDVD_END => std::array::from_fn(|k| self.cdvd_read(addr + k as u32)),
            _ => {
                let word = self.io_read32(addr & !3).to_le_bytes();
                let start = (addr & 3) as usize;
                word[start..start + N].try_into().expect("N <= 4")
            }
        }
    }

    #[inline(never)]
    fn write_slow<const N: usize>(&mut self, addr: u32, bytes: [u8; N]) {
        match addr {
            SCRATCHPAD_BASE..SCRATCHPAD_END => {
                self.bus.iop_scratchpad.write(addr - SCRATCHPAD_BASE, bytes);
            }
            // The boot ROM is read-only.
            BIOS_BASE..BIOS_END => {}
            CDVD_BASE..CDVD_END => {
                for (k, byte) in bytes.into_iter().enumerate() {
                    self.cdvd_write(addr + k as u32, byte);
                }
            }
            _ => {
                let mut word = [0u8; 4];
                word[..N].copy_from_slice(&bytes);
                let value = u32::from_le_bytes(word) << ((addr & 3) * 8);
                self.io_write32(addr & !3, value);
            }
        }
    }

    /// CDVD registers are byte-wide and have read side effects (FIFO pops,
    /// clear-on-read), so they are accessed one byte at a time.
    fn cdvd_read(&mut self, addr: u32) -> u8 {
        let bus = &mut *self.bus;
        bus.cdvd.read((addr - CDVD_BASE) as u8).unwrap_or_else(|| {
            bus.iop_unhandled.record(addr, None);
            0
        })
    }

    fn cdvd_write(&mut self, addr: u32, value: u8) {
        let bus = &mut *self.bus;
        match bus.cdvd.write((addr - CDVD_BASE) as u8, value, self.now) {
            Some(true) => {
                bus.iop_intc.raise(crate::iop_intc::IopInterrupt::Cdvd);
                bus.iop_lines_dirty = true;
            }
            Some(false) => {}
            None => bus.iop_unhandled.record(addr, Some(u32::from(value))),
        }
    }

    fn io_read32(&mut self, addr: u32) -> u32 {
        if let Some((n, register)) = IopTimers::decode(addr) {
            return self.bus.iop_timers.read(n, register, self.now);
        }
        let bus = &mut *self.bus;
        let value = match addr {
            I_STAT..=I_CTRL => {
                // Reading I_CTRL clears it.
                bus.iop_lines_dirty = true;
                bus.iop_intc.read(addr)
            }
            sif::IOP_BASE..sif::IOP_END => bus.sif.iop_read(addr),
            CACHE_CONTROL => Some(bus.iop_cache_control),
            _ if is_dma_register(addr) => bus.iop_dma.read(addr),
            _ => None,
        };
        value.unwrap_or_else(|| {
            bus.iop_unhandled.record(addr, None);
            0
        })
    }

    fn io_write32(&mut self, addr: u32, value: u32) {
        if let Some((n, register)) = IopTimers::decode(addr) {
            let bus = &mut *self.bus;
            bus.iop_timers.write(n, register, value, self.now, &mut bus.scheduler);
            return;
        }
        let bus = &mut *self.bus;
        let handled = match addr {
            I_STAT..=I_CTRL => {
                bus.iop_lines_dirty = true;
                bus.iop_intc.write(addr, value)
            }
            sif::IOP_BASE..sif::IOP_END => bus.sif.iop_write(addr, value),
            CACHE_CONTROL => {
                bus.iop_cache_control = value;
                true
            }
            _ if is_dma_register(addr) => {
                bus.iop_lines_dirty = true;
                bus.iop_dma.write(addr, value, &mut bus.iop_intc)
            }
            _ => false,
        };
        if !handled {
            bus.iop_unhandled.record(addr, Some(value));
        }
    }
}

/// IOP DMA register banks (`0x1f80_1080..0x1f80_1100`, `0x1f80_1500..0x1f80_1580`).
fn is_dma_register(addr: u32) -> bool {
    matches!(addr, 0x1f80_1080..0x1f80_1100 | 0x1f80_1500..0x1f80_1580)
}

impl Bus for IopBus<'_> {
    #[inline]
    fn read8(&mut self, addr: u32) -> u8 {
        u8::from_le_bytes(self.read(addr))
    }

    #[inline]
    fn read16(&mut self, addr: u32) -> u16 {
        u16::from_le_bytes(self.read(addr))
    }

    #[inline]
    fn read32(&mut self, addr: u32) -> u32 {
        u32::from_le_bytes(self.read(addr))
    }

    #[inline]
    fn write8(&mut self, addr: u32, value: u8) {
        self.write(addr, value.to_le_bytes());
    }

    #[inline]
    fn write16(&mut self, addr: u32, value: u16) {
        self.write(addr, value.to_le_bytes());
    }

    #[inline]
    fn write32(&mut self, addr: u32, value: u32) {
        self.write(addr, value.to_le_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{BIOS_SIZE, Bios};

    fn bus() -> SystemBus {
        let mut image = vec![0; BIOS_SIZE];
        image[..4].copy_from_slice(&0xcafe_f00du32.to_le_bytes());
        SystemBus::new(Bios::new(image).unwrap(), crate::DEFAULT_RTC)
    }

    #[test]
    fn shares_ram_bios_and_sif_with_the_ee() {
        let mut system_bus = bus();
        let mut iop = IopBus { bus: &mut system_bus, now: 0 };
        iop.write32(0x0020_0010, 0x1234); // mirror of 0x10
        assert_eq!(iop.read32(BIOS_BASE), 0xcafe_f00d);
        iop.write32(sif::IOP_BASE + 0x30, 0x1_0000); // SMFLG
        assert_eq!(system_bus.iop_ram.read::<4>(0x10), 0x1234u32.to_le_bytes());
        assert_eq!(system_bus.sif.smflg, 0x1_0000);
        assert_eq!(ps2_ee::Bus::read32(&mut system_bus, 0x1c00_0010), 0x1234);
    }

    #[test]
    fn cdvd_byte_registers_keep_their_side_effects() {
        let mut system_bus = bus();
        let mut iop = IopBus { bus: &mut system_bus, now: 0 };
        // S-command 0x03/0x00: MechaCon version, read back byte by byte.
        iop.write8(CDVD_BASE + 0x17, 0x00);
        iop.write8(CDVD_BASE + 0x16, 0x03);
        let version: Vec<u8> = (0..4).map(|_| iop.read8(CDVD_BASE + 0x18)).collect();
        assert_eq!(version, [0x03, 0x06, 0x02, 0x00]);
        assert_eq!(iop.read8(CDVD_BASE + 0x17) & 0x40, 0x40, "result FIFO drained");

        // An N-command raises the IOP CDVD interrupt.
        iop.write8(CDVD_BASE + 0x04, 0x00);
        let cdvd_bit = 1 << crate::iop_intc::IopInterrupt::Cdvd as u32;
        assert_eq!(system_bus.iop_intc.stat() & cdvd_bit, cdvd_bit);
    }

    #[test]
    fn records_unknown_registers_separately() {
        let mut system_bus = bus();
        let mut iop = IopBus { bus: &mut system_bus, now: 0 };
        assert_eq!(iop.read32(0x1f90_0000), 0); // SPU2 (not emulated yet)
        iop.write16(0x1f90_0008, 7);
        assert!(system_bus.unhandled().is_empty());
        assert_eq!(system_bus.iop_unhandled().entries().len(), 2);
    }
}
