//! The six IOP timers.
//!
//! Timers 0–2 (`0x1f80_1100`, 16-bit) and 3–5 (`0x1f80_1480`, 32-bit), each
//! with `COUNT` (+0), `MODE` (+4) and `TARGET` (+8). Counting is lazy (see
//! [`crate::counter`]); targets and overflows are scheduled events.
//!
//! Not modelled yet: gate modes (counters run ungated). The pixel clock is
//! approximated as one tick per 3 IOP cycles, as in PCSX2.

use crate::{
    counter::LazyCounter,
    iop_intc::{IopIntc, IopInterrupt},
    scheduler::{Event, Scheduler},
    system::EE_CYCLES_PER_IOP_CYCLE,
    timers::CYCLES_PER_SCANLINE,
};

/// Number of IOP timers.
pub const COUNT: usize = 6;

const LOW_BASE: u32 = 0x1f80_1100;
const LOW_END: u32 = 0x1f80_1130;
const HIGH_BASE: u32 = 0x1f80_1480;
const HIGH_END: u32 = 0x1f80_14b0;

/// EE cycles per pixel clock tick (3 IOP cycles).
const PIXEL_CLOCK_DIVIDER: u64 = 3 * EE_CYCLES_PER_IOP_CYCLE;

/// `MODE` bits.
mod mode {
    pub(super) const ZERO_RETURN: u32 = 1 << 3;
    pub(super) const TARGET_IRQ: u32 = 1 << 4;
    pub(super) const OVERFLOW_IRQ: u32 = 1 << 5;
    pub(super) const REPEAT_IRQ: u32 = 1 << 6;
    pub(super) const TOGGLE_IRQ: u32 = 1 << 7;
    /// Alternate clock source (pixel clock / hblank).
    pub(super) const EXTERNAL_CLOCK: u32 = 1 << 8;
    /// Timer 2: divide by 8.
    pub(super) const PRESCALE_8: u32 = 1 << 9;
    /// Interrupt request flag, active low: 1 = no request pending. Pulse
    /// mode only dips it briefly; toggle mode flips it on every interrupt.
    pub(super) const IRQ_READY: u32 = 1 << 10;
    pub(super) const TARGET_REACHED: u32 = 1 << 11;
    pub(super) const OVERFLOW_REACHED: u32 = 1 << 12;
    /// Timers 4/5: prescaler select (1, 8, 16, 256).
    pub(super) const PRESCALE_SHIFT: u32 = 13;
    pub(super) const WRITABLE: u32 = 0x63ff;
    pub(super) const STATUS: u32 = IRQ_READY | TARGET_REACHED | OVERFLOW_REACHED;
}

const INTERRUPTS: [IopInterrupt; COUNT] = [
    IopInterrupt::Timer0,
    IopInterrupt::Timer1,
    IopInterrupt::Timer2,
    IopInterrupt::Timer3,
    IopInterrupt::Timer4,
    IopInterrupt::Timer5,
];

#[derive(Debug, Clone, Default)]
struct Timer {
    mode: u32,
    target: u64,
    counter: LazyCounter,
    target_matched: bool,
    /// Repeat/toggle interrupt behaviour latched when the IRQ was re-armed.
    repeat: bool,
    toggle: bool,
}

ps2_state::fields!(Timer { mode, target, counter, target_matched, repeat, toggle });
ps2_state::fields!(IopTimers { timers });

impl Timer {
    /// Overflow point: 16-bit for timers 0–2, 32-bit for 3–5.
    fn limit(n: usize) -> u64 {
        if n < 3 { 0x1_0000 } else { 0x1_0000_0000 }
    }

    fn divider(&self, n: usize) -> u64 {
        let iop_cycles = match n {
            0 if self.mode & mode::EXTERNAL_CLOCK != 0 => return PIXEL_CLOCK_DIVIDER,
            1 | 3 if self.mode & mode::EXTERNAL_CLOCK != 0 => return CYCLES_PER_SCANLINE,
            2 if self.mode & mode::PRESCALE_8 != 0 => 8,
            4 | 5 => [1, 8, 16, 256][((self.mode >> mode::PRESCALE_SHIFT) & 3) as usize],
            _ => 1,
        };
        iop_cycles * EE_CYCLES_PER_IOP_CYCLE
    }

    /// Clears the status flags and re-arms the interrupt.
    fn rearm(&mut self) {
        self.mode = (self.mode & !mode::STATUS) | mode::IRQ_READY;
        self.repeat = self.mode & mode::REPEAT_IRQ != 0;
        self.toggle = self.mode & mode::TOGGLE_IRQ != 0;
    }

    /// Handles the IRQ side of a target/overflow, returning whether the
    /// interrupt controller should be signalled.
    fn fire(&mut self, already_flagged: bool) -> bool {
        let mut update = self.repeat;
        let mut raise = false;
        if self.mode & mode::IRQ_READY != 0 {
            raise = self.repeat || !already_flagged;
            update |= self.toggle;
        }
        if update {
            if self.toggle {
                self.mode ^= mode::IRQ_READY;
            } else {
                self.mode &= !mode::IRQ_READY;
            }
        }
        raise
    }

    fn next_event(&self, n: usize) -> Option<u64> {
        let count = self.counter.base();
        let goal =
            if !self.target_matched && self.target >= count { self.target } else { Self::limit(n) };
        self.counter.cycle_of(goal)
    }
}

/// The IOP timer block.
#[derive(Debug, Clone, Default)]
pub struct IopTimers {
    timers: [Timer; COUNT],
}

impl IopTimers {
    /// Maps an address to (timer, register offset).
    pub(crate) fn decode(addr: u32) -> Option<(usize, u32)> {
        let (base, first) = match addr {
            LOW_BASE..LOW_END => (LOW_BASE, 0),
            HIGH_BASE..HIGH_END => (HIGH_BASE, 3),
            _ => return None,
        };
        Some((first + ((addr - base) >> 4) as usize, addr & 0xf))
    }

    /// Reads a register; reading `MODE` clears its flags and re-arms the IRQ.
    pub(crate) fn read(&mut self, n: usize, register: u32, now: u64) -> u32 {
        let value = self.peek(n, register, now);
        if register == 0x4 {
            self.timers[n].rearm();
        }
        value
    }

    /// A register as a read returns it, without re-arming `MODE`.
    pub(crate) fn peek(&self, n: usize, register: u32, now: u64) -> u32 {
        let timer = &self.timers[n];
        match register {
            0x0 => (timer.counter.count_at(now) % Timer::limit(n)) as u32,
            0x4 => timer.mode,
            0x8 => timer.target as u32,
            _ => 0,
        }
    }

    pub(crate) fn write(
        &mut self,
        n: usize,
        register: u32,
        value: u32,
        now: u64,
        scheduler: &mut Scheduler,
    ) {
        let timer = &mut self.timers[n];
        let width = Timer::limit(n) - 1;
        match register {
            0x0 => {
                timer.counter.rebase(now, u64::from(value) & width);
                timer.target_matched = timer.target <= timer.counter.base();
            }
            0x4 => {
                let flags = timer.mode & mode::STATUS;
                let had_irq = flags & (mode::TARGET_REACHED | mode::OVERFLOW_REACHED) != 0
                    && timer.mode & (mode::TARGET_IRQ | mode::OVERFLOW_IRQ) != 0;
                timer.mode = (value & mode::WRITABLE) | flags;
                if !had_irq {
                    timer.rearm();
                }
                // A mode write always restarts the count.
                timer.counter.restart(now, 0, timer.divider(n), true);
                timer.target_matched = false;
            }
            0x8 => {
                let count = timer.counter.count_at(now);
                timer.counter.rebase(now, count);
                timer.target = u64::from(value) & width;
                timer.target_matched = timer.target <= count;
            }
            _ => return,
        }
        schedule(n, timer, scheduler);
    }

    /// Handles a scheduled target/overflow for timer `n` at EE cycle `at`.
    pub(crate) fn on_event(
        &mut self,
        n: usize,
        at: u64,
        intc: &mut IopIntc,
        scheduler: &mut Scheduler,
    ) {
        let timer = &mut self.timers[n];
        let count = timer.counter.count_at(at);
        let limit = Timer::limit(n);

        if count >= limit {
            if timer.mode & mode::OVERFLOW_IRQ != 0
                && timer.fire(timer.mode & mode::OVERFLOW_REACHED != 0)
            {
                intc.raise(INTERRUPTS[n]);
            }
            timer.mode |= mode::OVERFLOW_REACHED;
            timer.counter.rebase(at, count - limit);
            timer.target_matched = false;
        } else if count >= timer.target && !timer.target_matched {
            if timer.mode & mode::TARGET_IRQ != 0
                && timer.fire(timer.mode & mode::TARGET_REACHED != 0)
            {
                intc.raise(INTERRUPTS[n]);
            }
            timer.mode |= mode::TARGET_REACHED;
            if timer.mode & mode::ZERO_RETURN != 0 {
                timer.counter.rebase(at, count - timer.target);
            } else {
                timer.counter.rebase(at, count);
                timer.target_matched = true;
            }
        } else {
            timer.counter.rebase(at, count);
        }
        schedule(n, timer, scheduler);
    }
}

fn schedule(n: usize, timer: &Timer, scheduler: &mut Scheduler) {
    match timer.next_event(n) {
        Some(at) => scheduler.schedule(Event::IopTimer(n), at),
        None => scheduler.cancel(Event::IopTimer(n)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TIMER0: usize = 0;
    const TIMER3: usize = 3;
    const IOP_CYCLE: u64 = EE_CYCLES_PER_IOP_CYCLE;

    struct Rig {
        timers: IopTimers,
        intc: IopIntc,
        scheduler: Scheduler,
    }

    impl Rig {
        fn new() -> Self {
            Self {
                timers: IopTimers::default(),
                intc: IopIntc::default(),
                scheduler: Scheduler::default(),
            }
        }

        fn write(&mut self, n: usize, register: u32, value: u32, now: u64) {
            self.timers.write(n, register, value, now, &mut self.scheduler);
        }

        fn run_until(&mut self, now: u64) {
            while let Some((Event::IopTimer(n), at)) = self.scheduler.pop_due(now) {
                self.timers.on_event(n, at, &mut self.intc, &mut self.scheduler);
            }
        }
    }

    #[test]
    fn decodes_both_register_banks() {
        assert_eq!(IopTimers::decode(0x1f80_1124), Some((2, 4)));
        assert_eq!(IopTimers::decode(0x1f80_14a8), Some((5, 8)));
        assert_eq!(IopTimers::decode(0x1f80_1130), None);
    }

    #[test]
    fn mode_write_restarts_and_arms_irq() {
        let mut rig = Rig::new();
        rig.write(TIMER0, 0x4, 0, 0);
        assert_eq!(rig.timers.read(TIMER0, 0x0, 10 * IOP_CYCLE), 10);
        assert_ne!(rig.timers.read(TIMER0, 0x4, 0) & mode::IRQ_READY, 0);
    }

    #[test]
    fn one_shot_target_interrupt_with_zero_return() {
        let mut rig = Rig::new();
        rig.write(TIMER3, 0x8, 100, 0);
        rig.write(TIMER3, 0x4, mode::TARGET_IRQ | mode::ZERO_RETURN, 0);
        rig.run_until(100 * IOP_CYCLE);
        assert_eq!(rig.intc.stat(), 1 << IopInterrupt::Timer3 as u32);
        assert_eq!(rig.timers.read(TIMER3, 0x0, 105 * IOP_CYCLE), 5, "restarted at target");

        // One-shot: the latched target flag blocks further interrupts.
        rig.intc.write(crate::iop_intc::I_STAT, 0);
        rig.run_until(200 * IOP_CYCLE);
        assert_eq!(rig.intc.stat(), 0);

        // Reading MODE reports and clears the flags, re-arming the IRQ. In
        // pulse mode the request bit only dips briefly, so it reads as 1.
        let mode = rig.timers.read(TIMER3, 0x4, 200 * IOP_CYCLE);
        assert_ne!(mode & mode::TARGET_REACHED, 0);
        assert_ne!(mode & mode::IRQ_READY, 0);
        rig.run_until(300 * IOP_CYCLE);
        assert_eq!(rig.intc.stat(), 1 << IopInterrupt::Timer3 as u32);
    }

    #[test]
    fn toggle_mode_flips_the_request_bit() {
        let mut rig = Rig::new();
        let m = mode::TARGET_IRQ | mode::ZERO_RETURN | mode::REPEAT_IRQ | mode::TOGGLE_IRQ;
        rig.write(TIMER3, 0x8, 10, 0);
        rig.write(TIMER3, 0x4, m, 0);
        rig.run_until(10 * IOP_CYCLE);
        assert_eq!(rig.timers.timers[TIMER3].mode & mode::IRQ_READY, 0);
        rig.run_until(20 * IOP_CYCLE);
        assert_ne!(rig.timers.timers[TIMER3].mode & mode::IRQ_READY, 0);
        assert_eq!(rig.intc.stat(), 1 << IopInterrupt::Timer3 as u32);
    }

    #[test]
    fn sixteen_bit_overflow_with_repeat() {
        let mut rig = Rig::new();
        rig.write(TIMER0, 0x4, mode::OVERFLOW_IRQ | mode::REPEAT_IRQ, 0);
        rig.write(TIMER0, 0x8, 0xffff, 0);
        rig.write(TIMER0, 0x0, 0xfffe, 0);
        rig.run_until(2 * IOP_CYCLE);
        assert_eq!(rig.intc.stat(), 1 << IopInterrupt::Timer0 as u32);
        assert_eq!(rig.timers.read(TIMER0, 0x0, 3 * IOP_CYCLE), 1);
    }

    #[test]
    fn prescalers_slow_the_count() {
        let mut rig = Rig::new();
        rig.write(5, 0x4, 3 << mode::PRESCALE_SHIFT, 0);
        assert_eq!(rig.timers.read(5, 0x0, 512 * IOP_CYCLE), 2);
        rig.write(2, 0x4, mode::PRESCALE_8, 0);
        assert_eq!(rig.timers.read(2, 0x0, 64 * IOP_CYCLE), 8);
    }
}
