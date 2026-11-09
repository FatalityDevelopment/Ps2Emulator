//! Top-level machine: owns every component and drives execution.

use ps2_ee::{Ee, EeError, cop0_reg};
use ps2_gs::VideoTiming;

use crate::{
    bios::Bios,
    bus::{RAM_SIZE, SystemBus},
    elf::{Elf, ElfError},
    intc::Interrupt,
    scheduler::Event,
};

/// Kernel mode, COP0/1/2 usable, normal exception vectors, interrupts off.
const STATUS_BARE_METAL: u32 = 0x7000_0000;
/// Stack pointer register.
const SP: usize = 29;

/// A PlayStation 2.
#[derive(Debug)]
pub struct System {
    /// Emotion Engine.
    pub ee: Ee,
    /// EE physical bus and the devices on it.
    pub bus: SystemBus,
    timing: VideoTiming,
}

impl System {
    /// Powers on an NTSC console with `bios`; execution starts at the reset
    /// vector.
    pub fn new(bios: Bios) -> Self {
        let timing = VideoTiming::NTSC;
        let mut bus = SystemBus::new(bios);
        bus.scheduler.schedule(Event::VblankStart, timing.field_cycles - timing.vblank_cycles);
        Self { ee: Ee::new(), bus, timing }
    }

    /// Executes one EE instruction, first delivering any due events.
    #[inline]
    pub fn step(&mut self) -> Result<(), EeError> {
        let now = self.ee.cycles();
        if now >= self.bus.scheduler.next_deadline() {
            self.run_events(now);
        }
        if self.bus.lines_dirty {
            self.sync_lines();
        }
        self.bus.now = now;
        self.ee.step(&mut self.bus)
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

    /// Delivers every event due at `now`.
    #[cold]
    fn run_events(&mut self, now: u64) {
        let bus = &mut self.bus;
        while let Some((event, at)) = bus.scheduler.pop_due(now) {
            match event {
                Event::Timer(n) => bus.timers.on_event(n, at, &mut bus.intc, &mut bus.scheduler),
                Event::VblankStart => {
                    bus.intc.raise(Interrupt::VblankStart);
                    if bus.gs.vblank_start() {
                        bus.intc.raise(Interrupt::Gs);
                    }
                    bus.scheduler.schedule(Event::VblankEnd, at + self.timing.vblank_cycles);
                }
                Event::VblankEnd => {
                    bus.intc.raise(Interrupt::VblankEnd);
                    bus.gs.vblank_end();
                    let visible = self.timing.field_cycles - self.timing.vblank_cycles;
                    bus.scheduler.schedule(Event::VblankStart, at + visible);
                }
            }
        }
        bus.lines_dirty = true;
    }

    /// Propagates device outputs to the EE's input lines.
    #[cold]
    fn sync_lines(&mut self) {
        let bus = &mut self.bus;
        self.ee.set_int0(bus.intc.pending());
        self.ee.set_int1(bus.dmac.int1());
        self.ee.set_cpcond0(bus.dmac.cpcond0());
        bus.lines_dirty = false;
    }
}
