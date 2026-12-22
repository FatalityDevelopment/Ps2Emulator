//! The EE's physical address space.
//!
//! Dispatch order matters for performance: main RAM is checked first since
//! the vast majority of accesses hit it.

use ps2_cdvd::{CDVD_BASE, CDVD_END, Cdvd, DateTime, NvmLayout};
use ps2_dev9::Dev9;
use ps2_ee::Bus;
use ps2_gs::{GS_BASE, GS_END, GifPath, Gs};
use ps2_ipu::{IN_FIFO, IPU_BASE, Ipu, OUT_FIFO};
use ps2_sio2::Sio2;
use ps2_spu2::Spu2;
use ps2_vu::{MICRO_BUDGET, Vif, VifOutput, Vu, Vu1Request, VuMemory, VuOutput, vif_reg};

use crate::graphics::GraphicsPort;

use crate::{
    bios::{BIOS_SIZE, Bios},
    dmac::Dmac,
    dve::{self, Dve},
    gif::{GIF_BASE, GIF_END, GifRegisters, GifWrite},
    intc::{Intc, Interrupt},
    iop_dma::IopDma,
    iop_intc::IopIntc,
    iop_timers::IopTimers,
    mch::Mch,
    memory::Memory,
    ram::{RAM_PAGES, Ram},
    scheduler::Scheduler,
    sif::{self, Sif},
    sif_dma::SifDma,
    sio::Sio,
    ssbus::Ssbus,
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
/// Where the EE sees IOP RAM.
pub const IOP_RAM_BASE: u32 = 0x1c00_0000;
/// Where the boot ROM starts on the EE bus.
pub const BIOS_BASE: u32 = 0x1fc0_0000;
pub(crate) const BIOS_END: u32 = 0x2000_0000;
/// GIF FIFO (PATH3 by direct stores).
const GIF_FIFO: u32 = 0x1000_6000;
/// End of the IPU register window (registers repeat every 0x100).
const IPU_END: u32 = 0x1000_3000;
/// GIF DMA channel and `CHCR.STR`, for `GIF_STAT.P3Q`.
const GIF_CHANNEL: usize = 2;
const DMA_STR: u32 = 1 << 8;
/// VIF0/VIF1 register blocks.
const VIF0_BASE: u32 = 0x1000_3800;
const VIF1_BASE: u32 = 0x1000_3c00;
const VIF_END: u32 = 0x1000_4000;
/// VIF0/VIF1 FIFOs (quadword stores).
const VIF0_FIFO: u32 = 0x1000_4000;
const VIF1_FIFO: u32 = 0x1000_5000;
/// End of the FIFO windows (VIF0, VIF1, GIF, IPU).
const FIFOS_END: u32 = 0x1000_8000;
/// VU memories: VU0 micro, VU0 data (4 KiB each, mirrored over 16 KiB),
/// VU1 micro, VU1 data (16 KiB each).
const VU_BASE: u32 = 0x1100_0000;
const VU_END: u32 = 0x1101_0000;
/// Debug console output register: each byte written is a character.
const KPUTCHAR: u32 = 0x1000_f180;
/// EE cycles after an event batch during which `INTC_STAT` reads are not
/// taken for a spin (PCSX2's value), so the EE always runs a little
/// between batches and a loop sees what the last one changed.
const SPIN_GRACE: u64 = 8;
/// The GS's `CSR`, from [`GS_BASE`].
const GS_CSR: u32 = 0x1000;

/// The EE system bus: memories and memory-mapped devices.
#[derive(Debug)]
pub struct SystemBus {
    /// Main RAM.
    pub ram: Ram,
    /// IOP RAM, visible to the EE at `0x1c00_0000`.
    pub iop_ram: Memory<IOP_RAM_SIZE>,
    pub(crate) bios: Memory<BIOS_SIZE>,
    /// Interrupt controller.
    pub intc: Intc,
    /// DMA controller.
    pub dmac: Dmac,
    /// GIF registers.
    pub gif: GifRegisters,
    /// EE serial port.
    pub sio: Sio,
    /// IOP bus configuration registers.
    pub ssbus: Ssbus,
    /// EE timers.
    pub timers: Timers,
    /// EE <-> IOP interface.
    pub sif: Sif,
    /// VU1, its memory and the GS: worked on inline or on a thread of
    /// their own (see [`crate::graphics`]). [`SystemBus::gs`],
    /// [`SystemBus::vu_memory`] and [`SystemBus::vu`] reach them.
    pub graphics: GraphicsPort,
    /// VU0 memory.
    pub vu0_memory: VuMemory,
    /// Image processing unit (MPEG decoder).
    pub ipu: Ipu,
    /// IPU_TO (channel 4) progress: the current block is the last.
    pub(crate) ipu_to_last_block: Option<bool>,
    /// VIF0 and VIF1.
    pub vif: [Vif; 2],
    /// VU0 (micro mode; VU1 is in `graphics`).
    pub vu0: Vu,
    /// Scratch buffer for VU outputs.
    vu_output: Vec<VuOutput>,
    /// Scratch buffer for VIF outputs.
    vif_output: Vec<VifOutput>,
    /// VIF DMA progress (channels 0 and 1).
    pub(crate) vif_dma: [crate::mfifo::ChainState; 2],
    /// GIF DMA progress (an MFIFO drain can pause).
    pub(crate) gif_dma: crate::mfifo::ChainState,
    /// Pending timed events.
    pub scheduler: Scheduler,
    /// Current EE cycle, updated by [`crate::System`] before each step.
    pub(crate) now: u64,
    /// EE cycle of the last event batch.
    pub(crate) last_events: u64,
    /// Address of the instruction the EE interprets now, if known: not in
    /// a branch delay slot, where the words after it are not what runs
    /// next.
    pub(crate) ee_pc: Option<u32>,
    /// The EE is spinning on `INTC_STAT`: the next event batch moves the
    /// EE clock to the next event (see [`Self::note_intc_poll`]).
    pub(crate) idle: bool,
    pub(crate) mch: Mch,
    pub(crate) console: Vec<u8>,
    /// DVE command interface (the "BA0" window).
    pub dve: Dve,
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
    /// The IOP's device register accesses, recorded while a debugger trace
    /// asks for them (see [`crate::iop_access`]).
    pub iop_access_log: Option<Box<crate::iop_access::IopAccessLog>>,
    /// Text printed by IOP modules (`Kprintf`, stdout writes).
    pub iop_console: crate::iop_console::IopConsole,
    /// DEV9: the expansion-bay network adapter (absent until a network
    /// backend is attached).
    pub dev9: Dev9,
}

impl SystemBus {
    /// The boot ROM image, for debuggers (the ROM is read-only).
    pub fn bios(&self) -> &[u8] {
        self.bios.as_slice()
    }

    /// Creates a bus with `bios` mapped at `0x1fc0_0000`. The MechaCon clock
    /// starts at `rtc_start`.
    pub fn new(bios: Bios, rtc_start: DateTime) -> Self {
        let mut cdvd = Cdvd::new(NvmLayout::for_romver(bios.version()), rtc_start);
        cdvd.nvram.write_defaults(bios.version());
        Self {
            ram: Ram::new(),
            iop_ram: Memory::new(),
            bios: Memory::from_bytes(bios.into_image()).expect("Bios guarantees BIOS_SIZE"),
            intc: Intc::default(),
            dmac: Dmac::default(),
            gif: GifRegisters::default(),
            sio: Sio::default(),
            ssbus: Ssbus::default(),
            timers: Timers::default(),
            sif: Sif::default(),
            graphics: GraphicsPort::default(),
            vu0_memory: VuMemory::vu0(),
            ipu: Ipu::default(),
            ipu_to_last_block: None,
            vif: [Vif::new(0), Vif::new(1)],
            vu0: Vu::default(),
            vu_output: Vec::new(),
            vif_output: Vec::new(),
            vif_dma: Default::default(),
            gif_dma: Default::default(),
            scheduler: Scheduler::default(),
            now: 0,
            last_events: 0,
            ee_pc: None,
            idle: false,
            mch: Mch::default(),
            console: Vec::new(),
            dve: Dve::default(),
            unhandled: UnhandledLog::default(),
            iop_intc: IopIntc::default(),
            iop_lines_dirty: true,
            iop_timers: IopTimers::default(),
            iop_dma: IopDma::default(),
            sif_dma: SifDma::default(),
            cdvd,
            spu2: Spu2::new(),
            sio2: Sio2::new(),
            iop_scratchpad: Memory::new(),
            iop_cache_control: 0,
            iop_unhandled: UnhandledLog::default(),
            iop_access_log: None,
            iop_console: crate::iop_console::IopConsole::default(),
            dev9: Dev9::new(),
        }
    }

    /// Flags the EE input lines (INT0/INT1/CPCOND0) for re-evaluation: the
    /// scheduler is woken and `System` syncs the lines after its events.
    #[inline]
    pub(crate) fn mark_lines_dirty(&mut self) {
        self.scheduler.wake();
    }

    /// The Graphics Synthesizer, with everything sent to it so far done
    /// (this waits for the graphics thread, if there is one).
    pub fn gs(&mut self) -> &mut Gs {
        &mut self.graphics.get().gs
    }

    /// VU `unit`'s memories (for VU1, as [`SystemBus::gs`] waits).
    pub fn vu_memory(&mut self, unit: usize) -> &mut VuMemory {
        if unit == 0 { &mut self.vu0_memory } else { &mut self.graphics.get().vu1_memory }
    }

    /// VU `unit` (for VU1, as [`SystemBus::gs`] waits).
    pub fn vu(&mut self, unit: usize) -> &mut Vu {
        if unit == 0 { &mut self.vu0 } else { &mut self.graphics.get().vu1 }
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
            // The DVE interface only takes 16-bit accesses (as in PCSX2).
            dve::BASE..dve::END if N == 2 => {
                let value = self.dve.read16(addr).to_le_bytes();
                std::array::from_fn(|k| value[k])
            }
            // The EE reaches the CDVD registers too, a byte at a time (PCSX2's
            // `psxHw4Read8`); the OSD polls the disc type there.
            CDVD_BASE..CDVD_END if N == 1 => {
                let byte = self.cdvd.read((addr - CDVD_BASE) as u8).unwrap_or_else(|| {
                    self.unhandled.record(addr, None);
                    0
                });
                [byte; N]
            }
            VU_BASE..VU_END => {
                let (memory, offset) = self.vu_window(addr);
                std::array::from_fn(|k| memory[(offset + k) & (memory.len() - 1)])
            }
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
            dve::BASE..dve::END if N == 2 => {
                self.dve.write16(addr, u16::from_le_bytes(std::array::from_fn(|k| bytes[k])));
            }
            CDVD_BASE..CDVD_END if N == 1 => self.cdvd_write_ee(addr, bytes[0]),
            VU_BASE..VU_END => {
                let (memory, offset) = self.vu_window_mut(addr);
                let mask = memory.len() - 1;
                for (k, byte) in bytes.into_iter().enumerate() {
                    memory[(offset + k) & mask] = byte;
                }
            }
            _ if in_window(addr, IOP_RAM_BASE, IOP_RAM_SIZE) => {
                self.iop_ram.write(addr - IOP_RAM_BASE, bytes);
            }
            // The boot ROM is read-only; unmapped writes are recorded.
            _ => self.unhandled.record(addr, Some(low_word(&bytes))),
        }
    }

    /// An EE write to a CDVD register; commands may interrupt the IOP.
    fn cdvd_write_ee(&mut self, addr: u32, value: u8) {
        match self.cdvd.write((addr - CDVD_BASE) as u8, value, self.now) {
            Some(true) => {
                self.iop_intc.raise(crate::iop_intc::IopInterrupt::Cdvd);
                self.iop_lines_dirty = true;
            }
            Some(false) => {}
            None => self.unhandled.record(addr, Some(u32::from(value))),
        }
    }

    /// The VU memory at `addr` and the offset into it.
    fn vu_window(&mut self, addr: u32) -> (&[u8], usize) {
        let offset = (addr & 0x3fff) as usize;
        let unit = self.vu_memory(((addr >> 15) & 1) as usize);
        let memory = if addr & 0x4000 == 0 { unit.micro() } else { &unit.data };
        (memory, offset)
    }

    /// [`Self::vu_window`] for writing.
    fn vu_window_mut(&mut self, addr: u32) -> (&mut [u8], usize) {
        let offset = (addr & 0x3fff) as usize;
        let unit = self.vu_memory(((addr >> 15) & 1) as usize);
        let memory = if addr & 0x4000 == 0 { unit.micro_mut() } else { &mut unit.data };
        (memory, offset)
    }

    /// Feeds words to VIF `unit` and carries out what it asks for.
    pub(crate) fn write_vif(&mut self, unit: usize, words: &[u32], from_dma: bool) {
        let mut output = std::mem::take(&mut self.vif_output);
        if unit == 0 {
            self.vif[0].write(words, &mut self.vu0_memory, &mut output, from_dma);
        } else {
            self.vif[1].write(words, &mut self.graphics.vu1_writes(), &mut output, from_dma);
        }
        self.apply_vif_output(unit, &mut output);
        self.vif_output = output;
    }

    fn apply_vif_output(&mut self, unit: usize, output: &mut Vec<VifOutput>) {
        for item in output.drain(..) {
            match item {
                VifOutput::Gif(qword) => self.graphics.write_gif(GifPath::Path2, qword),
                VifOutput::Interrupt => {
                    let line = if unit == 0 { Interrupt::Vif0 } else { Interrupt::Vif1 };
                    self.intc.raise(line);
                }
                VifOutput::Microprogram(pc) => self.run_microprogram(unit, pc),
                // Unmasking lets a waiting GIF DMA run at the next event batch.
                VifOutput::MaskPath3(_) => {}
            }
        }
        if self.graphics.take_gs_interrupt() {
            self.intc.raise(Interrupt::Gs);
        }
        self.mark_lines_dirty();
    }

    /// Starts a microprogram on VU `unit` with VIF `unit`'s `TOP`/`ITOP`.
    /// VUs run ahead of the EE, as PCSX2's instant VU1 does: VU0's runs to
    /// its end here, VU1's where [`crate::graphics`] works.
    fn run_microprogram(&mut self, unit: usize, pc: Option<u32>) {
        let vif = &self.vif[unit];
        let (top, itop) = (vif.read(vif_reg::TOP), vif.read(vif_reg::ITOP));
        if unit == 1 {
            self.graphics.start_microprogram(pc, top, itop);
            return;
        }
        let core = &mut self.vu0;
        core.top = top;
        core.itop = itop;
        core.start(pc);
        let mut output = std::mem::take(&mut self.vu_output);
        let mut budget = MICRO_BUDGET;
        // VU0 has no XGKICK.
        while self.vu0.running() && budget > 0 {
            budget -= self.vu0.run_kicking(&mut self.vu0_memory, budget, &mut output, |_, _| {});
        }
        self.vu_output = output;
    }

    /// An EE read of `INTC_STAT`. Games wait for vertical blank and other
    /// interrupts by reading it in a tight loop, which on a real console
    /// costs nothing but here costs most of the host time in menus. Like
    /// PCSX2's INTC spin detection (`IntCHackCheck`), a read more than
    /// [`SPIN_GRACE`] cycles after the last event batch asks for the EE
    /// clock to move on to the next event. Devices change state only in
    /// event batches, so the loop would read the same value until then;
    /// skipping saves running its iterations.
    fn note_intc_poll(&mut self) {
        if self.now.saturating_sub(self.last_events) > SPIN_GRACE {
            self.idle = true;
            self.scheduler.wake();
        }
    }

    fn vif_register_write(&mut self, unit: usize, offset: u32, value: u32) {
        let mut output = std::mem::take(&mut self.vif_output);
        if unit == 0 {
            self.vif[0].write_register(offset, value, &mut self.vu0_memory, &mut output);
        } else {
            self.vif[1].write_register(offset, value, &mut self.graphics.vu1_writes(), &mut output);
        }
        self.apply_vif_output(unit, &mut output);
        self.vif_output = output;
    }

    /// Raises the IPU interrupt if a command finished; IPU activity may
    /// also let its DMA channels continue.
    pub(crate) fn sync_ipu(&mut self) {
        if self.ipu.take_interrupt() {
            self.intc.raise(Interrupt::Ipu);
        }
        self.mark_lines_dirty();
    }

    /// MMIO reads are performed per 32-bit register; quadword reads of the
    /// IPU output FIFO take one quadword.
    fn io_read<const N: usize>(&mut self, addr: u32) -> [u8; N] {
        let mut out = [0u8; N];
        // With its FIFO reversed, VIF1 hands out GS local→host data.
        if N == 16 && addr & !0xf == VIF1_FIFO {
            let qword = if self.vif[1].fifo_reversed() { self.gs().read_download() } else { 0 };
            out.copy_from_slice(&qword.to_le_bytes()[..N]);
            return out;
        }
        if N == 16 && addr & !0xf == OUT_FIFO {
            let qword = self.ipu.pop_output().unwrap_or(0);
            out.copy_from_slice(&qword.to_le_bytes()[..N]);
            self.sync_ipu();
            return out;
        }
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
    /// shifted into position with zeroes elsewhere. Quadword stores to the
    /// GIF FIFO go straight to the GS.
    fn io_write<const N: usize>(&mut self, addr: u32, bytes: [u8; N]) {
        if N == 16 && matches!(addr & !0xf, GIF_FIFO | VIF0_FIFO | VIF1_FIFO | IN_FIFO) {
            let qword = u128::from_le_bytes(bytes[..16].try_into().expect("N == 16"));
            match addr & !0xf {
                IN_FIFO => {
                    // A full FIFO would stall the store; here it is dropped.
                    if self.ipu.input_space() {
                        self.ipu.push_input(qword);
                    }
                    self.sync_ipu();
                }
                GIF_FIFO => {
                    self.graphics.write_gif(GifPath::Path3, qword);
                    if self.graphics.take_gs_interrupt() {
                        self.intc.raise(Interrupt::Gs);
                    }
                    self.mark_lines_dirty();
                }
                fifo => {
                    let words: [u32; 4] = std::array::from_fn(|k| (qword >> (32 * k)) as u32);
                    self.write_vif(usize::from(fifo == VIF1_FIFO), &words, false);
                }
            }
            return;
        }
        if N >= 4 {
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
            crate::intc::I_STAT => {
                self.note_intc_poll();
                self.intc.read(addr)
            }
            crate::mch::MCH_DRD => self.mch.read(addr),
            _ => self.io_peek32(addr),
        };
        value.unwrap_or_else(|| {
            self.unhandled.record(addr, None);
            0
        })
    }

    /// A 32-bit device register as a read returns it, without the read's
    /// side effects (`None`: unhandled, or a register a read changes).
    fn io_peek32(&mut self, addr: u32) -> Option<u32> {
        match addr {
            TIMERS_BASE..TIMERS_END => Some(self.timers.read(addr, self.now)),
            IPU_BASE..IPU_END => {
                let value = self.ipu.read(addr & 0xf0);
                Some(if addr & 4 != 0 { (value >> 32) as u32 } else { value as u32 })
            }
            GIF_BASE..GIF_END => {
                let gif_dma = self.dmac.channels[GIF_CHANNEL].chcr & DMA_STR != 0;
                let m3p = self.vif[1].path3_masked();
                let held = m3p || self.gif.path3_held();
                self.gif.read(addr - GIF_BASE, m3p, gif_dma && held)
            }
            VIF0_BASE..VIF_END => {
                let unit = usize::from(addr >= VIF1_BASE);
                let mut value = self.vif[unit].read(addr & 0x3ff);
                if unit == 1 && addr & 0x3ff == 0 && self.vif[1].fifo_reversed() {
                    // STAT.FQC counts GS data waiting to be read.
                    let fqc = self.gs().download_qwords().min(16);
                    value = (value & !(0x1f << 24)) | (fqc << 24);
                }
                Some(value)
            }
            crate::mch::MCH_DRD => None,
            _ => self
                .intc
                .read(addr)
                .or_else(|| self.dmac.read(addr))
                .or_else(|| self.sif.read(addr))
                .or_else(|| self.mch.peek(addr))
                .or_else(|| self.sio.read(addr)),
        }
    }

    /// The EE device register at physical `addr` as a debugger sees it:
    /// its value, read without side effects. 64 bits for the GS's
    /// privileged registers and the IPU's `CMD` and `TOP`, else 32.
    /// `None` for memory, FIFOs, and registers a read changes.
    /// Takes `&mut self` because the GS may be working elsewhere (a
    /// thread) and is asked to finish first.
    pub fn peek_io(&mut self, addr: u32) -> Option<u64> {
        match addr {
            GS_BASE..GS_END => Some(self.gs().read64(addr - GS_BASE)),
            IPU_BASE..IPU_END if addr & 0xf == 0 => Some(self.ipu.read(addr & 0xf0)),
            VIF0_FIFO..FIFOS_END => None,
            IO_BASE..IO_END => self.io_peek32(addr).map(u64::from),
            _ => None,
        }
    }

    /// A byte of the EE device register holding physical `addr`, as
    /// [`SystemBus::peek_io`] reads it.
    pub fn peek_io_byte(&mut self, addr: u32) -> Option<u8> {
        let width = if (GS_BASE..GS_END).contains(&addr) { 8 } else { 4 };
        let base = addr & !(width - 1);
        Some((self.peek_io(base)? >> (8 * (addr - base))) as u8)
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
            GIF_BASE..GIF_END => match self.gif.write(addr - GIF_BASE, value) {
                GifWrite::Done => true,
                GifWrite::Reset => {
                    self.graphics.reset_gif();
                    true
                }
                GifWrite::Unhandled => false,
            },
            VIF0_BASE..VIF_END => {
                self.vif_register_write(usize::from(addr >= VIF1_BASE), addr & 0x3ff, value);
                true
            }
            IPU_BASE..IPU_END => {
                // Only the low words are writable (CMD and CTRL).
                if addr & 0xc == 0 {
                    self.ipu.write(addr & 0xf0, value);
                    self.sync_ipu();
                }
                true
            }
            _ => {
                if addr == sif::CTRL && value & sif::CTRL_IOP_INTERRUPT != 0 {
                    self.iop_intc.raise(crate::iop_intc::IopInterrupt::Sbus);
                    self.iop_lines_dirty = true;
                }
                self.intc.write(addr, value)
                    || self.dmac.write(addr, value)
                    || self.sif.write(addr, value)
                    || self.mch.write(addr, value)
                    || self.sio.write(addr, value)
            }
        };
        if !handled {
            self.unhandled.record(addr, Some(value));
        }
    }

    /// Whether the EE's current instruction is an `LD` whose value it cuts
    /// down to `CSR.FIELD` at once:
    ///
    /// ```text
    /// ld    v0, 0(v1)
    /// dsrl  v0, v0, 13
    /// andi  v0, v0, 1
    /// ```
    ///
    /// Sony's `sceGsSyncV` does, once a frame. The event bits of `CSR` need
    /// everything queued for VU1 and the GS to finish first, which would
    /// hold the EE back for most of a frame only to drop them.
    #[cold]
    fn only_field_is_used(&self) -> bool {
        const FIELD_SHIFT: u32 = 13;
        let Some(pc) = self.ee_pc else { return false };
        let ram = self.ram.as_slice();
        let word = |n: u32| {
            let at = (pc & 0x1fff_ffff) as usize + 4 * n as usize;
            ram.get(at..at + 4).map(|bytes| u32::from_le_bytes(bytes.try_into().expect("4 bytes")))
        };
        let (Some(load), Some(shift), Some(mask)) = (word(0), word(1), word(2)) else {
            return false;
        };
        let register = load >> 16 & 0x1f;
        load >> 26 == 0x37
            && register != 0
            // DSRL register, register, 13
            && shift == register << 16 | register << 11 | FIELD_SHIFT << 6 | 0x3a
            // ANDI register, register, 1
            && mask == 0x0c << 26 | register << 21 | register << 16 | 1
    }

    /// GS privileged registers are 64-bit; narrower accesses use halves.
    fn gs_read<const N: usize>(&mut self, addr: u32) -> [u8; N] {
        let offset = addr - GS_BASE;
        let mut out = [0u8; N];
        if N == 8 && offset == GS_CSR && self.only_field_is_used() {
            out.copy_from_slice(&self.graphics.csr_without_events().to_le_bytes());
            return out;
        }
        match N {
            8 | 16 => {
                for (k, chunk) in out.chunks_exact_mut(8).enumerate() {
                    chunk.copy_from_slice(&self.gs().read64(offset + 8 * k as u32).to_le_bytes());
                }
            }
            _ => {
                let word = self.gs().read32(offset & !3).to_le_bytes();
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
                    self.graphics.gs_write64(offset + 8 * k as u32, value);
                }
            }
            _ => self.graphics.gs_write32(offset & !3, low_word(&bytes) << ((offset & 3) * 8)),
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

    fn ram(&mut self) -> Option<&mut [u8]> {
        Some(self.ram.untracked())
    }

    /// Main RAM (its code lines watched by [`Ram`]) and the BIOS ROM
    /// (never written) hold compilable code.
    #[inline]
    fn code_page(&self, addr: u32) -> Option<usize> {
        const PAGE: usize = ps2_ee::CODE_PAGE_SIZE;
        if (addr as usize) < RAM_SIZE {
            Some(addr as usize / PAGE)
        } else if (BIOS_BASE..BIOS_END).contains(&addr) {
            Some(RAM_PAGES + (addr - BIOS_BASE) as usize / PAGE)
        } else {
            None
        }
    }

    fn watch_code_line(&mut self, line: usize) {
        if line < RAM_SIZE / ps2_ee::CODE_LINE_SIZE {
            self.ram.watch(line);
        }
    }

    #[inline]
    fn take_written_code_line(&mut self) -> Option<usize> {
        self.ram.take_written()
    }

    fn vu0(&mut self) -> Option<(&mut Vu, &mut VuMemory)> {
        Some((&mut self.vu0, &mut self.vu0_memory))
    }

    fn vu1_request(&mut self, request: Vu1Request) {
        match request {
            Vu1Request::Start(pc) => self.run_microprogram(1, Some(pc)),
            Vu1Request::Reset => self.graphics.reset_vu1(),
        }
    }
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
        // Between the VIF0 and VIF1 FIFOs: nothing is mapped.
        assert_eq!(bus.read32(0x1000_4800), 0);
        bus.write32(0x1000_4800, 7);
        let access = bus.unhandled().entries()[&0x1000_4800];
        assert_eq!((access.reads, access.writes, access.last_write), (1, 1, 7));
    }

    #[test]
    fn peeks_registers_without_side_effects() {
        let mut bus = bus();
        bus.write32(0x1000_e000, 1); // D_CTRL.DMAE
        bus.write32(0x1000_a010, 0x0012_3450); // D2_MADR
        bus.write64(GS_BASE + 0x00e0, 0x00_40_80_c0); // GS_BGCOLOR
        assert_eq!(bus.peek_io(0x1000_e000), Some(1));
        assert_eq!(bus.peek_io(0x1000_a010), Some(0x0012_3450));
        assert_eq!(bus.peek_io(GS_BASE + 0x00e0), Some(0x00_40_80_c0));
        assert_eq!(bus.peek_io(0x1000_6000), None, "FIFOs are not peeked");
        assert_eq!(bus.peek_io(crate::mch::MCH_DRD), None, "reading DRD changes it");
        assert_eq!(bus.peek_io(0x1000_4800), None);
        assert!(bus.unhandled().entries().is_empty(), "peeks are not recorded");
        for addr in [0x1000_e000, 0x1000_a010, crate::intc::I_STAT, 0x1000_3020] {
            assert_eq!(bus.peek_io(addr), Some(u64::from(bus.read32(addr))), "{addr:#x}");
        }
    }
}
