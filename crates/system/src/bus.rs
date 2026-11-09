//! The EE's physical address space.
//!
//! Dispatch order matters for performance: main RAM is checked first since
//! the vast majority of accesses hit it.

use ps2_cdvd::{Cdvd, DateTime, NvmLayout};
use ps2_ee::Bus;
use ps2_gs::{GS_BASE, GS_END, Gif, Gs};
use ps2_sio2::Sio2;
use ps2_spu2::Spu2;

use crate::{
    bios::{BIOS_SIZE, Bios},
    dmac::Dmac,
    gif::{GIF_FIFO, GifRegs},
    gif_dma::GIF_CHANNEL,
    intc::{Intc, Interrupt},
    iop_dma::IopDma,
    iop_intc::IopIntc,
    iop_timers::IopTimers,
    mch::Mch,
    memory::Memory,
    scheduler::Scheduler,
    sif::{self, Sif},
    sif_dma::SifDma,
    timers::{TIMERS_BASE, TIMERS_END, Timers},
    unhandled::UnhandledLog,
};

/// Main RAM size (retail consoles).
pub const RAM_SIZE: usize = 32 * 1024 * 1024;
/// IOP RAM size.
pub const IOP_RAM_SIZE: usize = 2 * 1024 * 1024;
/// IOP scratchpad size.
pub const IOP_SCRATCHPAD_SIZE: usize = 1024;

const IO_BASE: u32 = 0x1000_0000;
const IO_END: u32 = 0x1001_0000;
const IOP_RAM_BASE: u32 = 0x1c00_0000;
pub(crate) const BIOS_BASE: u32 = 0x1fc0_0000;
pub(crate) const BIOS_END: u32 = 0x2000_0000;
/// Debug console output register: each byte written is a character.
const KPUTCHAR: u32 = 0x1000_f180;
/// GIF channel `CHCR` and its start bit.
const GIF_CHCR: u32 = 0x1000_a000;
const GIF_STR: u32 = 1 << 8;

/// The EE system bus: memories and memory-mapped devices.
#[derive(Debug)]
pub struct SystemBus {
    /// Main RAM.
    pub ram: Memory<RAM_SIZE>,
    /// IOP RAM, visible to the EE at `0x1c00_0000`.
    pub iop_ram: Memory<IOP_RAM_SIZE>,
    pub(crate) bios: Memory<BIOS_SIZE>,
    /// Interrupt controller.
    pub intc: Intc,
    /// DMA controller.
    pub dmac: Dmac,
    /// EE timers.
    pub timers: Timers,
    /// EE <-> IOP interface.
    pub sif: Sif,
    /// Graphics Synthesizer.
    pub gs: Gs,
    /// GIF packet unpacker (feeds `gs`).
    pub gif: Gif,
    /// GIF control registers.
    pub gif_regs: GifRegs,
    /// The GIF DMA chain has seen its last tag.
    pub(crate) gif_chain_end: bool,
    /// Pending timed events.
    pub scheduler: Scheduler,
    /// Current EE cycle, updated by [`crate::System`] before each step.
    pub(crate) now: u64,
    mch: Mch,
    pub(crate) console: Vec<u8>,
    unhandled: UnhandledLog,
    /// IOP interrupt controller.
    pub iop_intc: IopIntc,
    /// Set when the IOP interrupt line may have changed.
    pub(crate) iop_lines_dirty: bool,
    /// IOP timers.
    pub iop_timers: IopTimers,
    /// IOP DMA controller.
    pub iop_dma: IopDma,
    /// SIF DMA FIFOs and transfer state.
    pub sif_dma: SifDma,
    /// CDVD drive and MechaCon (IOP side).
    pub cdvd: Cdvd,
    /// SPU2 sound processor (IOP side).
    pub spu2: Spu2,
    /// SIO2 controller/memory card interface (IOP side).
    pub sio2: Sio2,
    /// IOP scratchpad (1 KiB at `0x1f80_0000`).
    pub iop_scratchpad: Memory<IOP_SCRATCHPAD_SIZE>,
    /// IOP cache control register (`0xfffe_0130`).
    pub(crate) iop_cache_control: u32,
    pub(crate) iop_unhandled: UnhandledLog,
}

impl SystemBus {
    /// Creates a bus with `bios` mapped at `0x1fc0_0000`. The MechaCon clock
    /// starts at `rtc_start`.
    pub fn new(bios: Bios, rtc_start: DateTime) -> Self {
        let nvm_layout = NvmLayout::for_romver(bios.version());
        Self {
            ram: Memory::new(),
            iop_ram: Memory::new(),
            bios: Memory::from_bytes(bios.into_image()).expect("Bios guarantees BIOS_SIZE"),
            intc: Intc::default(),
            dmac: Dmac::default(),
            timers: Timers::default(),
            sif: Sif::default(),
            gs: Gs::default(),
            gif: Gif::default(),
            gif_regs: GifRegs::default(),
            gif_chain_end: false,
            scheduler: Scheduler::default(),
            now: 0,
            mch: Mch::default(),
            console: Vec::new(),
            unhandled: UnhandledLog::default(),
            iop_intc: IopIntc::default(),
            iop_lines_dirty: true,
            iop_timers: IopTimers::default(),
            iop_dma: IopDma::default(),
            sif_dma: SifDma::default(),
            cdvd: Cdvd::new(nvm_layout, rtc_start),
            spu2: Spu2::new(),
            sio2: Sio2::new(),
            iop_scratchpad: Memory::new(),
            iop_cache_control: 0,
            iop_unhandled: UnhandledLog::default(),
        }
    }

    /// Flags the EE input lines (INT0/INT1/CPCOND0) for re-evaluation: the
    /// scheduler is woken and `System` syncs the lines after its events.
    #[inline]
    pub(crate) fn mark_lines_dirty(&mut self) {
        self.scheduler.wake();
    }

    /// Takes the bytes written to the debug console since the last call.
    pub fn take_console_output(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.console)
    }

    /// Unhandled EE-side MMIO/unmapped accesses.
    pub fn unhandled(&self) -> &UnhandledLog {
        &self.unhandled
    }

    /// Unhandled IOP-side MMIO/unmapped accesses.
    pub fn iop_unhandled(&self) -> &UnhandledLog {
        &self.iop_unhandled
    }

    /// Main RAM fast path; everything else goes through [`Self::read_slow`].
    #[inline(always)]
    fn read<const N: usize>(&mut self, addr: u32) -> [u8; N] {
        if (addr as usize) < RAM_SIZE { self.ram.read(addr) } else { self.read_slow(addr) }
    }

    /// Main RAM fast path; everything else goes through [`Self::write_slow`].
    #[inline(always)]
    fn write<const N: usize>(&mut self, addr: u32, bytes: [u8; N]) {
        if (addr as usize) < RAM_SIZE {
            self.ram.write(addr, bytes);
        } else {
            self.write_slow(addr, bytes);
        }
    }

    #[inline(never)]
    fn read_slow<const N: usize>(&mut self, addr: u32) -> [u8; N] {
        match addr {
            BIOS_BASE..BIOS_END => self.bios.read(addr - BIOS_BASE),
            IO_BASE..IO_END => self.io_read(addr),
            GS_BASE..GS_END => self.gs_read(addr),
            _ if in_window(addr, IOP_RAM_BASE, IOP_RAM_SIZE) => {
                self.iop_ram.read(addr - IOP_RAM_BASE)
            }
            _ => {
                self.unhandled.record(addr, None);
                [0; N]
            }
        }
    }

    #[inline(never)]
    fn write_slow<const N: usize>(&mut self, addr: u32, bytes: [u8; N]) {
        match addr {
            IO_BASE..IO_END => self.io_write(addr, bytes),
            GS_BASE..GS_END => self.gs_write(addr, bytes),
            _ if in_window(addr, IOP_RAM_BASE, IOP_RAM_SIZE) => {
                self.iop_ram.write(addr - IOP_RAM_BASE, bytes);
            }
            // The boot ROM is read-only; unmapped writes are recorded.
            _ => self.unhandled.record(addr, Some(low_word(&bytes))),
        }
    }

    /// MMIO reads are performed per 32-bit register.
    fn io_read<const N: usize>(&mut self, addr: u32) -> [u8; N] {
        let mut out = [0u8; N];
        if N >= 4 {
            for (k, chunk) in out.chunks_exact_mut(4).enumerate() {
                chunk.copy_from_slice(&self.io_read32(addr + 4 * k as u32).to_le_bytes());
            }
        } else {
            let word = self.io_read32(addr & !3).to_le_bytes();
            let offset = (addr & 3) as usize;
            out.copy_from_slice(&word[offset..offset + N]);
        }
        out
    }

    /// MMIO writes are performed per 32-bit register; narrow writes are
    /// shifted into position with zeroes elsewhere.
    fn io_write<const N: usize>(&mut self, addr: u32, bytes: [u8; N]) {
        if addr & !0xf == GIF_FIFO {
            self.gif_fifo_write(addr, bytes);
        } else if N >= 4 {
            for (k, chunk) in bytes.chunks_exact(4).enumerate() {
                let value = u32::from_le_bytes(chunk.try_into().unwrap());
                self.io_write32(addr + 4 * k as u32, value);
            }
        } else {
            let shift = (addr & 3) * 8;
            self.io_write32(addr & !3, low_word(&bytes) << shift);
        }
    }

    fn io_read32(&mut self, addr: u32) -> u32 {
        let value = match addr {
            TIMERS_BASE..TIMERS_END => Some(self.timers.read(addr, self.now)),
            _ => self
                .intc
                .read(addr)
                .or_else(|| self.gif_regs.read(addr, &self.gif))
                .or_else(|| self.dmac.read(addr))
                .or_else(|| self.sif.read(addr))
                .or_else(|| self.mch.read(addr)),
        };
        value.unwrap_or_else(|| {
            self.unhandled.record(addr, None);
            0
        })
    }

    fn io_write32(&mut self, addr: u32, value: u32) {
        self.mark_lines_dirty();
        let handled = match addr {
            KPUTCHAR => {
                self.console.push(value as u8);
                true
            }
            TIMERS_BASE..TIMERS_END => {
                self.timers.write(addr, value, self.now, &mut self.scheduler);
                true
            }
            _ => {
                if addr == sif::CTRL && value & sif::CTRL_IOP_INTERRUPT != 0 {
                    self.iop_intc.raise(crate::iop_intc::IopInterrupt::Sbus);
                    self.iop_lines_dirty = true;
                }
                if let Some(reset) = self.gif_regs.write(addr, value) {
                    if reset {
                        self.gif = Gif::default();
                    }
                    self.schedule_gif_dma();
                    true
                } else if self.dmac.write(addr, value) {
                    if addr == GIF_CHCR && value & GIF_STR != 0 {
                        self.gif_chain_end = false;
                    }
                    self.schedule_gif_dma();
                    true
                } else {
                    self.intc.write(addr, value)
                        || self.sif.write(addr, value)
                        || self.mch.write(addr, value)
                }
            }
        };
        if !handled {
            self.unhandled.record(addr, Some(value));
        }
    }

    /// Lets a started GIF channel run at the next event check (it may have
    /// just been started, enabled or unmasked).
    fn schedule_gif_dma(&mut self) {
        if self.dmac.channels[GIF_CHANNEL].chcr & GIF_STR != 0 {
            self.scheduler.schedule(crate::scheduler::Event::GifDma, self.now);
        }
    }

    /// PATH3 FIFO: only whole-quadword writes carry GIF data.
    fn gif_fifo_write<const N: usize>(&mut self, addr: u32, bytes: [u8; N]) {
        let Ok(qword) = <[u8; 16]>::try_from(&bytes[..]) else {
            self.unhandled.record(addr, Some(low_word(&bytes)));
            return;
        };
        if self.gif.write(&mut self.gs, u128::from_le_bytes(qword)) {
            self.intc.raise(Interrupt::Gs);
            self.mark_lines_dirty();
        }
    }

    /// GS privileged registers are 64-bit; narrower accesses use halves.
    fn gs_read<const N: usize>(&mut self, addr: u32) -> [u8; N] {
        let offset = addr - GS_BASE;
        let mut out = [0u8; N];
        match N {
            8 | 16 => {
                for (k, chunk) in out.chunks_exact_mut(8).enumerate() {
                    chunk.copy_from_slice(&self.gs.read64(offset + 8 * k as u32).to_le_bytes());
                }
            }
            _ => {
                let word = self.gs.read32(offset & !3).to_le_bytes();
                let start = (offset & 3) as usize;
                out.copy_from_slice(&word[start..start + N]);
            }
        }
        out
    }

    fn gs_write<const N: usize>(&mut self, addr: u32, bytes: [u8; N]) {
        let offset = addr - GS_BASE;
        match N {
            8 | 16 => {
                for (k, chunk) in bytes.chunks_exact(8).enumerate() {
                    let value = u64::from_le_bytes(chunk.try_into().unwrap());
                    self.gs.write64(offset + 8 * k as u32, value);
                }
            }
            _ => self.gs.write32(offset & !3, low_word(&bytes) << ((offset & 3) * 8)),
        }
    }
}

#[inline]
fn in_window(addr: u32, base: u32, size: usize) -> bool {
    addr.wrapping_sub(base) < size as u32
}

fn low_word(bytes: &[u8]) -> u32 {
    let mut word = [0u8; 4];
    let len = bytes.len().min(4);
    word[..len].copy_from_slice(&bytes[..len]);
    u32::from_le_bytes(word)
}

const _: () = assert!((BIOS_END - BIOS_BASE) as usize == BIOS_SIZE);

macro_rules! bus_access {
    ($read:ident, $write:ident, $ty:ty) => {
        #[inline]
        fn $read(&mut self, addr: u32) -> $ty {
            <$ty>::from_le_bytes(self.read(addr))
        }

        #[inline]
        fn $write(&mut self, addr: u32, value: $ty) {
            self.write(addr, value.to_le_bytes());
        }
    };
}

impl Bus for SystemBus {
    bus_access!(read8, write8, u8);
    bus_access!(read16, write16, u16);
    bus_access!(read32, write32, u32);
    bus_access!(read64, write64, u64);
    bus_access!(read128, write128, u128);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::intc::{I_MASK, I_STAT, Interrupt};

    fn bus() -> SystemBus {
        let mut image = vec![0; BIOS_SIZE];
        image[..4].copy_from_slice(&0x1234_5678u32.to_le_bytes());
        SystemBus::new(Bios::new(image).unwrap(), crate::DEFAULT_RTC)
    }

    #[test]
    fn maps_ram_bios_and_iop_ram() {
        let mut bus = bus();
        bus.write32(0x10, 0xaabb_ccdd);
        assert_eq!(bus.read8(0x10), 0xdd);
        assert_eq!(bus.read32(BIOS_BASE), 0x1234_5678);
        bus.write32(BIOS_BASE, 0);
        assert_eq!(bus.read32(BIOS_BASE), 0x1234_5678, "ROM is read-only");
        bus.write16(IOP_RAM_BASE + 2, 0xbeef);
        assert_eq!(bus.iop_ram.read::<2>(2), 0xbeefu16.to_le_bytes());
    }

    #[test]
    fn routes_intc_registers() {
        let mut bus = bus();
        bus.intc.raise(Interrupt::Timer0);
        bus.write32(I_MASK, 1 << 9);
        assert!(bus.intc.pending());
        assert_eq!(bus.read32(I_STAT), 1 << 9);
        bus.write32(I_STAT, 1 << 9);
        assert!(!bus.intc.pending());
    }

    #[test]
    fn collects_console_output_and_unhandled_accesses() {
        let mut bus = bus();
        for byte in b"hi" {
            bus.write8(KPUTCHAR, *byte);
        }
        assert_eq!(bus.take_console_output(), b"hi");
        assert_eq!(bus.read32(0x1000_2000), 0);
        bus.write32(0x1000_2000, 7);
        let access = bus.unhandled().entries()[&0x1000_2000];
        assert_eq!((access.reads, access.writes, access.last_write), (1, 1, 7));
    }
}
