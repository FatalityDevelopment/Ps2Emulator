//! The IOP's physical address space, as a view over [`SystemBus`].
//!
//! IOP RAM, the boot ROM and the SIF registers are shared with the EE side,
//! so the IOP bus borrows the system bus rather than owning copies.
//!
//! The IOP runs in slices behind the EE, so time-dependent devices (timers)
//! are evaluated at the IOP's own time, carried in [`IopBus::now`].

use ps2_cdvd::{CDVD_BASE, CDVD_END};
use ps2_dev9::{DEV9_BASE, DEV9_END, DEV9_R_REV};
use ps2_iop::Bus;
use ps2_sio2::{SIO2_BASE, SIO2_END};
use ps2_spu2::{SPU2_BASE, SPU2_END};

use crate::{
    bus::{BIOS_BASE, BIOS_END, SystemBus},
    iop_access::IopAccess,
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
/// The word holding `DEV9_R_REV`.
const DEV9_REV_WORD: u32 = DEV9_R_REV & !3;

/// The IOP bus for one instruction.
pub struct IopBus<'a> {
    /// Shared system state.
    pub bus: &'a mut SystemBus,
    /// Current IOP time, in EE cycles.
    pub now: u64,
    /// The instruction running, for the access log.
    pub pc: u32,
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
        let bytes = match addr {
            BIOS_BASE..BIOS_END => return self.bus.bios.read(addr - BIOS_BASE),
            SCRATCHPAD_BASE..SCRATCHPAD_END => {
                return self.bus.iop_scratchpad.read(addr - SCRATCHPAD_BASE);
            }
            CDVD_BASE..CDVD_END => std::array::from_fn(|k| self.cdvd_read(addr + k as u32)),
            SPU2_BASE..SPU2_END => self.spu2_read(addr),
            DEV9_BASE..DEV9_END => {
                self.bus.dev9.read(addr, N).to_le_bytes()[..N].try_into().expect("N <= 4")
            }
            _ => {
                let word = self.io_read32(addr & !3).to_le_bytes();
                let start = (addr & 3) as usize;
                word[start..start + N].try_into().expect("N <= 4")
            }
        };
        if self.bus.iop_access_log.is_some() {
            self.log(addr, bytes, false);
        }
        bytes
    }

    /// Records a device register access in the access log.
    #[cold]
    fn log<const N: usize>(&mut self, address: u32, bytes: [u8; N], write: bool) {
        let mut word = [0u8; 4];
        word[..N].copy_from_slice(&bytes);
        let pc = self.pc & 0x1fff_fffc;
        let code = if pc < RAM_WINDOW { u32::from_le_bytes(self.bus.iop_ram.read(pc)) } else { 0 };
        let access = IopAccess {
            pc: self.pc,
            address,
            size: N as u8,
            write,
            value: u32::from_le_bytes(word),
            code,
        };
        if let Some(log) = self.bus.iop_access_log.as_deref_mut() {
            log.record(access);
        }
    }

    #[inline(never)]
    fn write_slow<const N: usize>(&mut self, addr: u32, bytes: [u8; N]) {
        match addr {
            SCRATCHPAD_BASE..SCRATCHPAD_END => {
                return self.bus.iop_scratchpad.write(addr - SCRATCHPAD_BASE, bytes);
            }
            // The boot ROM is read-only.
            BIOS_BASE..BIOS_END => return,
            CDVD_BASE..CDVD_END => {
                for (k, byte) in bytes.into_iter().enumerate() {
                    self.cdvd_write(addr + k as u32, byte);
                }
            }
            SPU2_BASE..SPU2_END => self.spu2_write(addr, bytes),
            DEV9_BASE..DEV9_END => {
                let mut word = [0u8; 4];
                word[..N].copy_from_slice(&bytes);
                self.bus.dev9.write(addr, u32::from_le_bytes(word), N);
            }
            _ => {
                let mut word = [0u8; 4];
                word[..N].copy_from_slice(&bytes);
                let shift = (addr & 3) * 8;
                let mut value = u32::from_le_bytes(word) << shift;
                // Drivers write halves of DMA address and count registers on
                // their own (libsd sets the SPU2 block size and block count
                // with two 16-bit writes to `BCR`); the rest of the register
                // keeps its value, as in PCSX2's `psxHu(addr) = val`.
                if N < 4 && crate::iop_dma::keeps_unwritten_bytes(addr) {
                    let written = (u32::MAX >> (32 - 8 * N as u32)) << shift;
                    let old = self.bus.iop_dma.read(addr & !3).unwrap_or(0);
                    value |= old & !written;
                }
                self.io_write32(addr & !3, value);
            }
        }
        if self.bus.iop_access_log.is_some() {
            self.log(addr, bytes, true);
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

    /// SPU2 registers are 16-bit: wider accesses cover consecutive
    /// registers, narrower ones a byte of one register.
    fn spu2_read<const N: usize>(&mut self, addr: u32) -> [u8; N] {
        let mut out = [0u8; N];
        let first = addr & !1;
        for (k, chunk) in out.chunks_mut(2).enumerate() {
            let register = self.bus.spu2.read((first - SPU2_BASE) as u16 + 2 * k as u16);
            let bytes = register.to_le_bytes();
            let skip = if N == 1 { (addr & 1) as usize } else { 0 };
            chunk.copy_from_slice(&bytes[skip..skip + chunk.len()]);
        }
        out
    }

    fn spu2_write<const N: usize>(&mut self, addr: u32, bytes: [u8; N]) {
        let first = addr & !1;
        for (k, chunk) in bytes.chunks(2).enumerate() {
            let value = match *chunk {
                [lo, hi] => u16::from_le_bytes([lo, hi]),
                // Byte writes land in the addressed half of the register.
                [byte] => u16::from(byte) << ((addr & 1) * 8),
                _ => unreachable!("chunks of at most 2"),
            };
            self.bus.spu2.write((first - SPU2_BASE) as u16 + 2 * k as u16, value);
        }
        // Data-port writes can hit IRQA.
        if self.bus.spu2.take_interrupt() {
            self.bus.iop_intc.raise(crate::iop_intc::IopInterrupt::Spu2);
            self.bus.iop_lines_dirty = true;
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
            // DEV9_R_REV is the upper half of this word.
            DEV9_REV_WORD if bus.dev9.enabled() => Some(bus.dev9.read(DEV9_R_REV, 2) << 16),
            _ if is_dma_register(addr) => bus.iop_dma.read(addr),
            SIO2_BASE..SIO2_END => bus.sio2.read(addr - SIO2_BASE),
            _ => bus.ssbus.read(addr),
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
            SIO2_BASE..SIO2_END => match bus.sio2.write(addr - SIO2_BASE, value) {
                Some(raise) => {
                    if raise {
                        bus.iop_intc.raise(crate::iop_intc::IopInterrupt::Sio2);
                        bus.iop_lines_dirty = true;
                    }
                    true
                }
                None => false,
            },
            _ => bus.ssbus.write(addr, value),
        };
        if !handled {
            bus.iop_unhandled.record(addr, Some(value));
        }
    }
}

/// IOP DMA register banks (`0x1f80_1080..0x1f80_1100`, `0x1f80_1500..0x1f80_1580`).
impl SystemBus {
    /// A byte of the IOP device register holding IOP physical `addr`, as a
    /// read at IOP time `now` (in EE cycles) would return it, without the
    /// read's side effects. `None` for memory, DEV9, a SPU2 core's `DATA`
    /// port and unhandled addresses.
    pub fn peek_iop_io_byte(&self, addr: u32, now: u64) -> Option<u8> {
        match addr {
            CDVD_BASE..CDVD_END => self.cdvd.peek((addr - CDVD_BASE) as u8),
            SPU2_BASE..SPU2_END => {
                let half = self.spu2.peek((addr & !1) as u16)?;
                Some((half >> ((addr & 1) * 8)) as u8)
            }
            DEV9_BASE..DEV9_END | BIOS_BASE..BIOS_END | SCRATCHPAD_BASE..SCRATCHPAD_END => None,
            _ if addr < RAM_WINDOW => None,
            _ => Some((self.peek_iop_io32(addr & !3, now)? >> ((addr & 3) * 8)) as u8),
        }
    }

    /// A 32-bit IOP device register, as [`SystemBus::peek_iop_io_byte`].
    fn peek_iop_io32(&self, addr: u32, now: u64) -> Option<u32> {
        if let Some((n, register)) = IopTimers::decode(addr) {
            return Some(self.iop_timers.peek(n, register, now));
        }
        match addr {
            I_STAT..=I_CTRL => self.iop_intc.peek(addr),
            sif::IOP_BASE..sif::IOP_END => self.sif.iop_read(addr),
            CACHE_CONTROL => Some(self.iop_cache_control),
            _ if is_dma_register(addr) => self.iop_dma.read(addr),
            SIO2_BASE..SIO2_END => self.sio2.peek(addr - SIO2_BASE),
            _ => self.ssbus.read(addr),
        }
    }
}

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

    #[cold]
    fn import_call(&mut self, stub: u32, index: u16, gpr: &[u32; 32]) {
        let bus = &mut *self.bus;
        bus.iop_console.import_call(&bus.iop_ram, stub, index, gpr);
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
        let mut iop = IopBus { bus: &mut system_bus, now: 0, pc: 0 };
        iop.write32(0x0020_0010, 0x1234); // mirror of 0x10
        assert_eq!(iop.read32(BIOS_BASE), 0xcafe_f00d);
        iop.write32(sif::IOP_BASE + 0x30, 0x1_0000); // SMFLG
        assert_eq!(system_bus.iop_ram.read::<4>(0x10), 0x1234u32.to_le_bytes());
        assert_eq!(system_bus.sif.smflg, 0x1_0000);
        assert_eq!(ps2_ee::Bus::read32(&mut system_bus, 0x1c00_0010), 0x1234);
    }

    #[test]
    fn the_access_log_sees_device_registers_only() {
        use crate::iop_access::{IopAccessLog, IopAccessRange};
        let mut system_bus = bus();
        system_bus.iop_access_log = Some(Box::new(IopAccessLog::new(vec![IopAccessRange {
            range: 0..u32::MAX,
            reads: true,
            writes: true,
        }])));
        // The instruction making them (`sb`), at the pc through KSEG0.
        system_bus.iop_ram.write(0x0009_1234, 0xa102_2016u32.to_le_bytes());
        let mut iop = IopBus { bus: &mut system_bus, now: 0, pc: 0x8009_1234 };
        iop.write8(CDVD_BASE + 0x17, 0x00);
        iop.write8(CDVD_BASE + 0x16, 0x03);
        let first = iop.read8(CDVD_BASE + 0x18);
        // Not devices: RAM, the boot ROM, the scratchpad.
        iop.write32(0x100, 1);
        let _ = iop.read32(BIOS_BASE);
        iop.write32(SCRATCHPAD_BASE, 2);
        let (records, dropped) = system_bus.iop_access_log.as_mut().unwrap().take();
        let seen: Vec<_> =
            records.iter().map(|a| (a.pc, a.address, a.size, a.write, a.value)).collect();
        assert_eq!(
            seen,
            [
                (0x8009_1234, CDVD_BASE + 0x17, 1, true, 0x00),
                (0x8009_1234, CDVD_BASE + 0x16, 1, true, 0x03),
                (0x8009_1234, CDVD_BASE + 0x18, 1, false, u32::from(first)),
            ]
        );
        assert!(records.iter().all(|a| a.code == 0xa102_2016), "the instruction, as it ran");
        assert_eq!(dropped, 0);
    }

    #[test]
    fn cdvd_byte_registers_keep_their_side_effects() {
        let mut system_bus = bus();
        let mut iop = IopBus { bus: &mut system_bus, now: 0, pc: 0 };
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
    fn dma_count_halves_are_written_separately() {
        let mut system_bus = bus();
        let mut iop = IopBus { bus: &mut system_bus, now: 0, pc: 0 };
        // libsd: block size, then block count, of SPU2 core 0's channel.
        iop.write16(0x1f80_10c4, 0x0010);
        iop.write16(0x1f80_10c6, 0x00c0);
        assert_eq!(iop.read32(0x1f80_10c4), 0x00c0_0010);
        iop.write16(0x1f80_10c4, 0x0020);
        assert_eq!(iop.read32(0x1f80_10c4), 0x00c0_0020);
        iop.write32(0x1f80_10c0, 0x0012_3456);
        iop.write8(0x1f80_10c1, 0xab);
        assert_eq!(iop.read32(0x1f80_10c0), 0x0012_ab56, "MADR bytes too");
        // CHCR is written whole: a narrow write does not keep a start bit.
        iop.write32(0x1f80_10c8, 0x0100_0201);
        iop.write16(0x1f80_10c8, 0x0200);
        assert_eq!(iop.read32(0x1f80_10c8), 0x0200);
    }

    #[test]
    fn spu2_registers_are_16_bit() {
        let mut system_bus = bus();
        let mut iop = IopBus { bus: &mut system_bus, now: 0, pc: 0 };
        iop.write32(SPU2_BASE + 0x760, 0x2222_1111); // MVOLL, MVOLR
        assert_eq!(iop.read16(SPU2_BASE + 0x760), 0x1111);
        assert_eq!(iop.read16(SPU2_BASE + 0x762), 0x2222);
        assert_eq!(iop.read8(SPU2_BASE + 0x763), 0x22);
        assert_eq!(iop.read16(SPU2_BASE + 0x198), 0xff0, "MMIX reset value");
    }

    #[test]
    fn spu2_data_port_write_at_irqa_raises_its_interrupt() {
        let mut system_bus = bus();
        let mut iop = IopBus { bus: &mut system_bus, now: 0, pc: 0 };
        iop.write16(SPU2_BASE + 0x19a, 1 << 6); // ATTR: IRQ enable
        iop.write32(SPU2_BASE + 0x19c, 0x0040_0000); // IRQA = 0x40
        iop.write32(SPU2_BASE + 0x1a8, 0x0040_0000); // TSA = 0x40
        iop.write16(SPU2_BASE + 0x1ac, 0x1234);
        let spu2_bit = 1 << crate::iop_intc::IopInterrupt::Spu2 as u32;
        assert_eq!(system_bus.iop_intc.stat() & spu2_bit, spu2_bit);
        assert_eq!(system_bus.spu2.sound_ram()[0x40], 0x1234);
    }

    #[test]
    fn sio2_transfer_raises_its_interrupt() {
        let mut system_bus = bus();
        let mut iop = IopBus { bus: &mut system_bus, now: 0, pc: 0 };
        iop.write32(SIO2_BASE, 2 << 8); // SEND3[0]: port 0, 2 bytes
        iop.write8(SIO2_BASE + 0x60, 0x01);
        iop.write8(SIO2_BASE + 0x60, 0x42);
        iop.write32(SIO2_BASE + 0x68, 1); // CTRL: start
        assert_eq!((iop.read8(SIO2_BASE + 0x64), iop.read8(SIO2_BASE + 0x64)), (0xff, 0xff));
        let sio2_bit = 1 << crate::iop_intc::IopInterrupt::Sio2 as u32;
        assert_eq!(system_bus.iop_intc.stat() & sio2_bit, sio2_bit);
    }

    #[test]
    fn records_unknown_registers_separately() {
        let mut system_bus = bus();
        let mut iop = IopBus { bus: &mut system_bus, now: 0, pc: 0 };
        assert_eq!(iop.read32(0x1f80_1460), 0); // not modelled
        iop.write16(0x1f80_1454, 7);
        assert!(system_bus.unhandled().is_empty());
        assert_eq!(system_bus.iop_unhandled().entries().len(), 2);
    }
}
