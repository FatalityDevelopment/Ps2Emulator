//! Top-level machine: owns every component and drives execution.

use ps2_cdvd::DateTime;
use ps2_ee::{Ee, EeError, cop0_reg};
use ps2_gs::VideoTiming;
use ps2_iop::Iop;

use crate::{
    bios::Bios,
    bus::{RAM_SIZE, SystemBus},
    elf::{Elf, ElfError},
    intc::Interrupt,
    iop_bus::IopBus,
    iop_intc::IopInterrupt,
    scheduler::Event,
};

/// EE cycles per IOP cycle (294.912 MHz / 36.864 MHz).
pub const EE_CYCLES_PER_IOP_CYCLE: u64 = 8;
/// How often (in EE cycles) the IOP catches up with the EE. Smaller is
/// tighter EE/IOP synchronisation at a higher scheduling cost.
const IOP_SLICE: u64 = 256;

/// Kernel mode, COP0/1/2 usable, normal exception vectors, interrupts off.
const STATUS_BARE_METAL: u32 = 0x7000_0000;
/// Stack pointer register.
const SP: usize = 29;
/// EE cycles between the INTC requesting INT0 and the EE taking it.
///
/// Software polls `I_STAT` with interrupts enabled, e.g. the OSD browser
/// waits for VBLANK_START in a 7-instruction loop while the kernel's
/// handler acknowledges the same bit. Taken at once, the handler always
/// clears the bit before the loop can read it and the OSD hangs. PCSX2
/// postpones INTC exceptions by 4 cycles and takes them at its next event
/// test (a branch), citing the same pattern in Grandia II. At one cycle per
/// instruction, 8 cycles let a poll loop of up to 8 instructions read the
/// bit once before the exception.
const INT0_DELAY: u64 = 8;

/// A PlayStation 2.
#[derive(Debug)]
pub struct System {
    /// Emotion Engine.
    pub ee: Ee,
    /// I/O processor.
    pub iop: Iop,
    /// EE physical bus and the devices on it.
    pub bus: SystemBus,
    timing: VideoTiming,
    /// INT0 as currently asserted to the EE (lags the INTC; see [`INT0_DELAY`]).
    int0: bool,
}

impl System {
    /// Powers on an NTSC console with `bios`; execution starts at the reset
    /// vector. The MechaCon clock starts at the host's current UTC time.
    pub fn new(bios: Bios) -> Self {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64);
        Self::with_rtc(bios, DateTime::from_unix(now))
    }

    /// Like [`System::new`], with an explicit MechaCon clock start time
    /// (deterministic runs, tests).
    ///
    /// A DualShock 2 is plugged into controller port 1 (SIO2 port 0), as on
    /// a typical console; drive it through `bus.sio2.pad_mut(0)`.
    pub fn with_rtc(bios: Bios, rtc_start: DateTime) -> Self {
        let timing = VideoTiming::NTSC;
        let mut bus = SystemBus::new(bios, rtc_start);
        bus.sio2.connect_pad(0);
        bus.mark_lines_dirty();
        bus.scheduler.schedule(Event::VblankStart, timing.field_cycles - timing.vblank_cycles);
        bus.scheduler.schedule(Event::IopSync, IOP_SLICE);
        Self { ee: Ee::new(), iop: Iop::new(), bus, timing, int0: false }
    }

    /// Executes one EE instruction, first delivering any due events and
    /// pending input-line changes (both signalled through the scheduler).
    #[inline]
    pub fn step(&mut self) -> Result<(), EeError> {
        let now = self.ee.cycles();
        if now >= self.bus.scheduler.next_deadline() {
            self.run_events(now);
        }
        self.bus.now = now;
        self.ee.step(&mut self.bus)
    }

    /// Display timing: field and vertical blank lengths in EE cycles.
    pub fn timing(&self) -> VideoTiming {
        self.timing
    }

    /// Executes up to `count` EE instructions, stopping at the first error.
    pub fn run(&mut self, count: u64) -> Result<(), EeError> {
        for _ in 0..count {
            self.step()?;
        }
        Ok(())
    }

    /// Loads an executable into main RAM and jumps to its entry point.
    ///
    /// This is a *bare-metal* start: the BIOS kernel is not set up, so
    /// programs relying on syscalls need a booted BIOS first. The stack
    /// pointer is set to the top of RAM.
    pub fn load_elf(&mut self, file: &[u8]) -> Result<u32, ElfError> {
        let elf = Elf::parse(file)?;
        for segment in &elf.segments {
            let start = (segment.vaddr & 0x1fff_ffff) as usize;
            let end = start + segment.mem_size.max(segment.data.len() as u32) as usize;
            if end > RAM_SIZE {
                return Err(ElfError::SegmentOutOfRange {
                    vaddr: segment.vaddr,
                    size: segment.mem_size,
                });
            }
            let ram = self.bus.ram.as_mut_slice();
            ram[start..start + segment.data.len()].copy_from_slice(segment.data);
            ram[start + segment.data.len()..end].fill(0);
        }
        self.ee.cop0_mut().write(cop0_reg::STATUS, STATUS_BARE_METAL);
        self.ee.set_gpr(SP, (RAM_SIZE - 16) as u128);
        self.ee.set_pc(elf.entry);
        Ok(elf.entry)
    }

    /// Delivers every event due at `now`, then runs EE DMA started since
    /// the last batch (a `CHCR` start wakes the scheduler).
    #[cold]
    fn run_events(&mut self, now: u64) {
        // VIF first: it may mask PATH3 or feed PATH2 ahead of the GIF DMA.
        self.run_spr_dma();
        self.run_ipu_dma();
        self.run_vif_dma();
        self.run_gif_dma();
        while let Some((event, at)) = self.bus.scheduler.pop_due(now) {
            if event == Event::IopSync {
                self.run_iop(at);
                self.run_sif_dma();
                self.run_sio2_dma();
                self.run_cdvd_dma(at);
                self.run_spu2_dma(at);
                self.bus.scheduler.schedule(Event::IopSync, at + IOP_SLICE);
                continue;
            }
            if event == Event::Int0 {
                // The request may have been withdrawn while it was in flight.
                self.int0 = self.bus.intc.pending();
                self.ee.set_int0(self.int0);
                continue;
            }
            let bus = &mut self.bus;
            match event {
                Event::Timer(n) => bus.timers.on_event(n, at, &mut bus.intc, &mut bus.scheduler),
                Event::IopSync | Event::Int0 => unreachable!("handled above"),
                Event::IopTimer(n) => {
                    bus.iop_timers.on_event(n, at, &mut bus.iop_intc, &mut bus.scheduler);
                    bus.iop_lines_dirty = true;
                }
                Event::Spu2Dma(core) => self.complete_spu2_dma(core),
                Event::VblankStart => {
                    bus.intc.raise(Interrupt::VblankStart);
                    bus.iop_intc.raise(IopInterrupt::VblankStart);
                    bus.iop_lines_dirty = true;
                    if bus.gs.vblank_start() {
                        bus.intc.raise(Interrupt::Gs);
                    }
                    bus.scheduler.schedule(Event::VblankEnd, at + self.timing.vblank_cycles);
                }
                Event::VblankEnd => {
                    bus.intc.raise(Interrupt::VblankEnd);
                    bus.iop_intc.raise(IopInterrupt::VblankEnd);
                    bus.iop_lines_dirty = true;
                    bus.gs.vblank_end();
                    let visible = self.timing.field_cycles - self.timing.vblank_cycles;
                    bus.scheduler.schedule(Event::VblankStart, at + visible);
                }
            }
        }
        self.sync_lines(now);
    }

    /// Runs the IOP until it has caught up with EE cycle `now`.
    fn run_iop(&mut self, now: u64) {
        let target = now / EE_CYCLES_PER_IOP_CYCLE;
        while self.iop.cycles() < target {
            if self.bus.iop_lines_dirty {
                self.iop.set_interrupt(self.bus.iop_intc.pending());
                self.bus.iop_lines_dirty = false;
            }
            let now = self.iop.cycles() * EE_CYCLES_PER_IOP_CYCLE;
            self.iop.step(&mut IopBus { bus: &mut self.bus, now });
        }
    }

    /// Propagates device outputs to the EE's input lines. Runs after every
    /// event batch, which also covers MMIO writes (they wake the scheduler).
    fn sync_lines(&mut self, now: u64) {
        let bus = &mut self.bus;
        // INT0 rises INT0_DELAY cycles after the INTC asks for it and falls
        // as soon as the request is gone.
        if !bus.intc.pending() {
            self.int0 = false;
            self.ee.set_int0(false);
            if bus.scheduler.is_scheduled(Event::Int0) {
                bus.scheduler.cancel(Event::Int0);
            }
        } else if !self.int0 && !bus.scheduler.is_scheduled(Event::Int0) {
            bus.scheduler.schedule(Event::Int0, now + INT0_DELAY);
        }
        self.ee.set_int1(bus.dmac.int1());
        self.ee.set_cpcond0(bus.dmac.cpcond0());
    }
}
