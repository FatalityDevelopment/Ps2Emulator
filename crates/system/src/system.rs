//! Top-level machine: owns every component and drives execution.

use ps2_cdvd::DateTime;
use ps2_ee::{Ee, EeError, Recompiler, cop0_reg};
use ps2_gs::VideoTiming;
use ps2_iop::Iop;

use crate::{
    bios::Bios,
    bus::{RAM_SIZE, SystemBus},
    elf::{Elf, ElfError},
    intc::Interrupt,
    iop_bus::IopBus,
    iop_intc::IopInterrupt,
    observe::{AccessObserver, Observed},
    scheduler::Event,
};

/// EE cycles per IOP cycle (294.912 MHz / 36.864 MHz).
pub const EE_CYCLES_PER_IOP_CYCLE: u64 = 8;
/// How often (in EE cycles) the IOP catches up with the EE. Smaller is
/// tighter EE/IOP synchronisation at a higher scheduling cost.
pub(crate) const IOP_SLICE: u64 = 256;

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
/// Longest idle loop body (in instructions, branch and delay slot
/// excluded) that [`System::in_idle_loop`] recognises; PCSX2 uses 10.
const IDLE_LOOP_MAX: u32 = 10;
/// Longest loop (in instructions) [`System::poll_loop_length`] recognises.
const POLL_LOOP_MAX: u32 = 16;
/// `BEQ zero, zero, offset` (`B offset`), offset in the low 16 bits.
const BRANCH_ALWAYS: u32 = 0x1000_0000;

/// Where the EE stood when an event batch had skipped a wait on
/// `INTC_STAT`.
#[derive(Debug, Default)]
pub(crate) struct Spin {
    /// Cycle the batch ended at.
    at: u64,
    pc: u32,
    /// [`Ee::registers`].
    registers: Vec<u64>,
}

/// A PlayStation 2.
#[derive(Debug)]
pub struct System {
    /// Emotion Engine.
    pub ee: Ee,
    /// I/O processor.
    pub iop: Iop,
    /// EE physical bus and the devices on it.
    pub bus: SystemBus,
    pub(crate) timing: VideoTiming,
    /// INT0 as currently asserted to the EE (lags the INTC; see [`INT0_DELAY`]).
    pub(crate) int0: bool,
    /// EE code compiled to native code, used by [`System::run`].
    pub(crate) recompiler: Recompiler,
    /// The EE's last wait on `INTC_STAT` ([`System::spin_period`]).
    pub(crate) spin: Spin,
    /// IOP breakpoints and watches; while set the IOP runs checked
    /// ([`crate::iop_debug`]).
    pub(crate) iop_debug: Option<Box<crate::iop_debug::IopDebug>>,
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
        Self {
            ee: Ee::new(),
            iop: Iop::new(),
            bus,
            timing,
            int0: false,
            recompiler: Recompiler::new(),
            spin: Spin::default(),
            iop_debug: None,
        }
    }

    /// Executes one EE instruction, first delivering any due events and
    /// pending input-line changes (both signalled through the scheduler).
    #[inline]
    pub fn step(&mut self) -> Result<(), EeError> {
        let mut now = self.ee.cycles();
        if now >= self.bus.scheduler.next_deadline() {
            now = self.run_events(now);
        }
        self.note_position(now);
        match self.ee.step(&mut self.bus) {
            Err(error) => self.on_ee_error(error),
            ok => ok,
        }
    }

    /// Like [`System::step`], reporting the instruction's bus accesses to
    /// `observer` (debugger watchpoints). A separate path: `step` and
    /// [`System::run`] are unaffected.
    pub fn step_observed<O: AccessObserver>(&mut self, observer: &mut O) -> Result<(), EeError> {
        let mut now = self.ee.cycles();
        if now >= self.bus.scheduler.next_deadline() {
            now = self.run_events(now);
        }
        self.note_position(now);
        match self.ee.step(&mut Observed { bus: &mut self.bus, observer }) {
            Err(error) => self.on_ee_error(error),
            ok => ok,
        }
    }

    /// Tells the bus when and where the EE's next instruction runs.
    #[inline(always)]
    fn note_position(&mut self, now: u64) {
        self.bus.now = now;
        self.bus.ee_pc = (!self.ee.in_branch_delay()).then_some(self.ee.pc());
    }

    /// Display timing: field and vertical blank lengths in EE cycles.
    pub fn timing(&self) -> VideoTiming {
        self.timing
    }

    /// Runs for `count` EE cycles (fewer instructions when idle loops are
    /// skipped), stopping at the first error.
    ///
    /// Unlike [`System::step`], this runs EE code compiled to native code
    /// where it can (see [`System::set_recompiler`]), with the same result.
    pub fn run(&mut self, count: u64) -> Result<(), EeError> {
        let end = self.ee.cycles().saturating_add(count);
        loop {
            let ran = if self.recompiler.is_enabled() {
                self.run_compiled(end)
            } else {
                self.run_interpreted(end)
            };
            // A syscall the host asked to see (fast boot) is handled, then
            // the run goes on.
            match ran {
                Err(error) => self.on_ee_error(error)?,
                Ok(()) => return Ok(()),
            }
        }
    }

    /// [`System::run`] until cycle `end`, an instruction at a time.
    #[inline(never)]
    fn run_interpreted(&mut self, end: u64) -> Result<(), EeError> {
        while self.ee.cycles() < end {
            self.step()?;
        }
        Ok(())
    }

    /// [`System::run`] until cycle `end`, running compiled blocks where
    /// they fit before the next deadline.
    #[inline(never)]
    fn run_compiled(&mut self, end: u64) -> Result<(), EeError> {
        while self.ee.cycles() < end {
            let mut now = self.ee.cycles();
            if now >= self.bus.scheduler.next_deadline() {
                now = self.run_events_until(now, end);
            }
            self.note_position(now);
            let stop = end.min(self.bus.scheduler.next_deadline());
            self.ee.step_compiled(&mut self.bus, &mut self.recompiler, stop)?;
        }
        Ok(())
    }

    /// Turns the EE recompiler on (the default, where the host supports
    /// it) or off. Off, [`System::run`] interprets every instruction.
    pub fn set_recompiler(&mut self, enabled: bool) {
        self.recompiler = if enabled { Recompiler::new() } else { Recompiler::disabled() };
    }

    /// The EE recompiler, for statistics.
    pub fn recompiler(&self) -> &Recompiler {
        &self.recompiler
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
    /// the last batch (a `CHCR` start wakes the scheduler). An EE spinning
    /// on `INTC_STAT` first skips ahead to the next event. Returns the
    /// (possibly later) current cycle.
    #[cold]
    fn run_events(&mut self, now: u64) -> u64 {
        let now = if std::mem::take(&mut self.bus.idle) || self.in_idle_loop() {
            self.ee.skip_to(self.bus.scheduler.earliest());
            self.ee.cycles()
        } else {
            now
        };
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
                self.run_spu2(at);
                self.run_dev9();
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
                    if bus.graphics.vblank_start() {
                        bus.intc.raise(Interrupt::Gs);
                    }
                    bus.scheduler.schedule(Event::VblankEnd, at + self.timing.vblank_cycles);
                }
                Event::VblankEnd => {
                    bus.intc.raise(Interrupt::VblankEnd);
                    bus.iop_intc.raise(IopInterrupt::VblankEnd);
                    bus.iop_lines_dirty = true;
                    bus.graphics.vblank_end();
                    let visible = self.timing.field_cycles - self.timing.vblank_cycles;
                    bus.scheduler.schedule(Event::VblankStart, at + visible);
                }
            }
        }
        self.sync_lines(now);
        self.bus.last_events = now;
        now
    }

    /// [`System::run_events`], going straight on to the next batch while
    /// the EE only waits on `INTC_STAT`, before cycle `end`.
    ///
    /// Between two batches such a wait runs its loop a few times
    /// ([`Spin`]) and reads the same value: when a batch changed nothing
    /// the loop can see, the EE would be back in the same state, asking for
    /// the next batch, [`System::spin_period`] cycles later. Only the clock
    /// has to move, so the result is exactly that of running the loop.
    #[cold]
    fn run_events_until(&mut self, now: u64, end: u64) -> u64 {
        if !self.bus.idle {
            return self.run_events(now);
        }
        let period = self.spin_period(now);
        let stat = self.bus.intc.stat();
        let mut at = self.run_events(now);
        if let Some(period) = period {
            loop {
                let poll = at + period;
                let undisturbed = self.bus.intc.stat() == stat
                    && !self.int0
                    && poll < end
                    && poll <= self.bus.scheduler.next_deadline()
                    && poll < self.ee.next_event();
                if !undisturbed {
                    break;
                }
                self.bus.idle = true;
                self.bus.scheduler.wake();
                at = self.run_events(poll);
            }
        }
        self.spin.at = at;
        self.spin.pc = self.ee.pc();
        self.spin.registers.clear();
        self.spin.registers.extend_from_slice(self.ee.registers());
        at
    }

    /// The EE asked to skip a wait on `INTC_STAT` at `now`: how many cycles
    /// after the last batch, if all it did since then was to go round a
    /// loop that reads `INTC_STAT` and touches nothing else, ending with
    /// the registers it began with.
    fn spin_period(&self, now: u64) -> Option<u64> {
        let spin = &self.spin;
        let period = now.checked_sub(spin.at)?;
        let same = spin.at == self.bus.last_events
            && spin.pc == self.ee.pc()
            && !self.ee.in_branch_delay()
            && spin.registers == self.ee.registers();
        let length = u64::from(if same { self.poll_loop_length()? } else { return None });
        (period % length == 0 && period <= 3 * length).then_some(period)
    }

    /// The length of the loop around the EE's `pc` if it is a short run of
    /// integer arithmetic and one word load, closed by a conditional
    /// branch.
    fn poll_loop_length(&self) -> Option<u32> {
        let pc = self.ee.pc() & 0x1fff_ffff;
        let ram = self.bus.ram.as_slice();
        let word = |addr: u32| {
            let at = addr as usize;
            ram.get(at..at + 4).map(|bytes| u32::from_le_bytes(bytes.try_into().expect("4 bytes")))
        };
        // `BEQ` or `BNE`.
        let is_branch = |op: u32| matches!(op >> 26, 4 | 5);
        let branch = (pc..).step_by(4).take(POLL_LOOP_MAX as usize);
        let branch = branch.into_iter().find(|&at| word(at).is_some_and(is_branch))?;
        let back = -(i32::from(word(branch)? as u16 as i16) + 1);
        let back = u32::try_from(back).ok().filter(|&back| back < POLL_LOOP_MAX)?;
        let start = branch.checked_sub(4 * back)?;
        if start > pc {
            return None;
        }
        let mut loads = 0;
        for at in (start..=branch + 4).step_by(4).filter(|&at| at != branch) {
            let op = word(at)?;
            match op >> 26 {
                // Shifts, conditional moves, `SYNC`, `MFHI`/`MFLO`, and the
                // arithmetic that cannot trap.
                0x00 => match op & 0x3f {
                    0x00 | 0x02..=0x04 | 0x06 | 0x07 | 0x0a | 0x0b | 0x0f | 0x10 | 0x12 => {}
                    0x21 | 0x23..=0x27 | 0x2a | 0x2b | 0x2d | 0x2f => {}
                    _ => return None,
                },
                // `ADDIU` to `LUI`, `DADDIU`.
                0x09..=0x0f | 0x19 => {}
                0x23 => loads += 1,
                _ => return None,
            }
        }
        (loads == 1).then_some(back + 2)
    }

    /// Whether the EE is in a loop of `NOP`s closed by an unconditional
    /// branch, such as the kernel's idle thread (`0x81fc0`), which only an
    /// interrupt can leave. Like PCSX2's wait loop detection, time in it
    /// can be skipped up to the next event. Checked once per event batch:
    /// the first batch in the loop sees it and the rest skip.
    fn in_idle_loop(&self) -> bool {
        // In a delay slot the words after `pc` are not what runs next.
        if self.ee.in_branch_delay() {
            return false;
        }
        let pc = self.ee.pc() & 0x1fff_ffff;
        let ram = self.bus.ram.as_slice();
        let word = |addr: u32| {
            let at = addr as usize;
            ram.get(at..at + 4).map(|bytes| u32::from_le_bytes(bytes.try_into().expect("4 bytes")))
        };
        for n in 0..=IDLE_LOOP_MAX {
            let at = pc + 4 * n;
            match word(at) {
                Some(0) => continue,
                Some(op) if op & 0xffff_0000 == BRANCH_ALWAYS && word(at + 4) == Some(0) => {
                    // The loop runs from the target to the branch, all NOPs
                    // (those before `pc` too).
                    let back = (i32::from(op as u16 as i16) + 1) * -4;
                    let target = at.wrapping_sub(back as u32);
                    let body = at.wrapping_sub(target) / 4;
                    return back >= 0
                        && body <= IDLE_LOOP_MAX
                        && target <= pc
                        && (target..pc).step_by(4).all(|addr| word(addr) == Some(0));
                }
                _ => return false,
            }
        }
        false
    }

    /// Runs the IOP until it has caught up with EE cycle `now`.
    fn run_iop(&mut self, now: u64) {
        let target = now / EE_CYCLES_PER_IOP_CYCLE;
        if self.iop_debug.is_some() {
            return self.run_iop_debug(target);
        }
        // In the kernel's idle loop the IOP spins until an interrupt; its
        // line only changes through its own bus accesses (none there) or
        // events between these batches, so the batch can be skipped.
        let mut idle = true;
        while self.iop.cycles() < target {
            if self.bus.iop_lines_dirty {
                self.iop.set_interrupt(self.bus.iop_intc.pending());
                self.bus.iop_lines_dirty = false;
            }
            let now = self.iop.cycles() * EE_CYCLES_PER_IOP_CYCLE;
            let mut bus = IopBus { bus: &mut self.bus, now, pc: self.iop.pc() };
            if std::mem::take(&mut idle) {
                let left = target - self.iop.cycles();
                if self.iop.skip_idle(&mut bus, left) != 0 {
                    continue;
                }
            }
            self.iop.step(&mut bus);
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::BIOS_SIZE;

    fn system_running(code: &[u32], pc: u32) -> System {
        let mut system = System::new(Bios::new(vec![0; BIOS_SIZE]).unwrap());
        for (n, &word) in code.iter().enumerate() {
            let at = 0x1000 + 4 * n;
            system.bus.ram.as_mut_slice()[at..at + 4].copy_from_slice(&word.to_le_bytes());
        }
        system.ee.set_pc(0x8000_1000 + 4 * pc);
        system
    }

    /// A program that waits for `INTC_STAT` bit 2 (VBLANK_START) as games
    /// do, counts it in `s0`, clears it and waits again.
    const WAIT_FOR_VBLANK: [u32; 12] = [
        0x3c03_1000, // lui   v1, 0x1000
        0x3463_f000, // ori   v1, v1, 0xf000
        0x2404_0004, // addiu a0, zero, 4
        0x8c62_0000, // lw    v0, 0(v1)
        0x3042_0004, // andi  v0, v0, 4
        0,
        0,
        0x1040_fffb, // beq   v0, zero, the lw
        0,
        0x2610_0001, // addiu s0, s0, 1
        0x1000_fff8, // b     the lw
        0xac64_0000, // sw    a0, 0(v1)
    ];

    #[test]
    fn a_wait_for_vblank_ends_as_if_its_loop_had_run() {
        let field = VideoTiming::NTSC.field_cycles;
        let mut counting = WAIT_FOR_VBLANK;
        counting[5] = 0x2631_0001; // ADDIU s1, s1, 1: the loop does work
        for program in [WAIT_FOR_VBLANK, counting] {
            let mut fast = system_running(&program, 0);
            let mut slow = system_running(&program, 0);
            // `step` never goes on to a second batch by itself.
            slow.set_recompiler(false);
            for part in [1_000, field / 3 + 5, 777, 2 * field + 1, 12_345] {
                fast.run(part).unwrap();
                slow.run(part).unwrap();
                assert_eq!(fast.ee.cycles(), slow.ee.cycles());
                assert_eq!(fast.ee.pc(), slow.ee.pc());
                assert_eq!(fast.ee.registers(), slow.ee.registers());
                assert_eq!(fast.iop.cycles(), slow.iop.cycles());
                assert_eq!(fast.bus.last_events, slow.bus.last_events);
            }
            assert_eq!(fast.ee.gpr(16), 2, "vertical blanks seen");
        }
    }

    #[test]
    fn a_read_of_only_the_field_does_not_wait_for_the_gs() {
        // As sceGsSyncV: LUI v1, 0x1200; ORI v1, v1, 0x1000; LD v0, 0(v1);
        // DSRL v0, v0, 13; ANDI v0, v0, 1.
        let sync = [0x3c03_1200, 0x3463_1000, 0xdc62_0000, 0x0002_137a, 0x3042_0001, 0];
        let mut other_bit = sync;
        other_bit[3] = 0x0002_107a; // DSRL v0, v0, 1: FINISH
        let mut kept = sync;
        kept[3] = 0x0002_237a; // DSRL a0, v0, 13: v0 stays
        for (program, waits) in [(sync, false), (other_bit, true), (kept, true)] {
            for field in 0..2 {
                let mut system = system_running(&program, 0);
                system.bus.graphics.set_threaded(true);
                if field == 1 {
                    system.bus.graphics.vblank_end();
                }
                // Something for the worker, which then holds the GS.
                system.bus.graphics.start_microprogram(Some(0), 0, 0);
                assert!(!system.bus.graphics.is_home());
                system.run(5).unwrap();
                assert_eq!(system.bus.graphics.is_home(), waits, "{program:x?}");
                if !waits {
                    assert_eq!(system.ee.gpr(2), field, "the field shown");
                }
            }
        }
    }

    #[test]
    fn a_poll_loop_holds_one_load_and_no_store() {
        assert_eq!(system_running(&WAIT_FOR_VBLANK, 4).poll_loop_length(), Some(6));
        for (at, op) in [
            (5, 0xac62_0000), // SW
            (5, 0x8c62_0000), // a second LW
            (6, 0x0000_000c), // SYSCALL
            (8, 0xac62_0000), // SW in the delay slot
        ] {
            let mut program = WAIT_FOR_VBLANK;
            program[at] = op;
            assert_eq!(system_running(&program, 4).poll_loop_length(), None, "{op:#010x}");
        }
    }

    #[test]
    fn recognises_loops_only_an_interrupt_can_leave() {
        // The kernel's idle thread: six NOPs, `B` back to the first, NOP.
        let kernel = [0, 0, 0, 0, 0, 0, BRANCH_ALWAYS | 0xfff9, 0];
        assert!(system_running(&kernel, 0).in_idle_loop());
        assert!(system_running(&kernel, 4).in_idle_loop(), "from inside the body");
        assert!(system_running(&[BRANCH_ALWAYS | 0xffff, 0], 0).in_idle_loop(), "B to itself");

        let mut counting = kernel;
        counting[2] = 0x2508_0001; // ADDIU t0, t0, 1
        assert!(!system_running(&counting, 3).in_idle_loop(), "the body does work");
        let mut conditional = kernel;
        conditional[6] = 0x1100_fff9; // BEQ t0, zero
        assert!(!system_running(&conditional, 0).in_idle_loop(), "the branch can fall through");
        let mut slot = kernel;
        slot[7] = 0x2508_0001;
        assert!(!system_running(&slot, 0).in_idle_loop(), "the delay slot does work");
        assert!(!system_running(&[BRANCH_ALWAYS | 0x0002, 0, 0, 0], 0).in_idle_loop(), "forward");
    }
}
