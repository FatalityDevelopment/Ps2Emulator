//! The four EE timers (`0x1000_0000`, one every `0x800`).
//!
//! Counters are evaluated lazily: the count is derived from the elapsed
//! cycles since the last rebase, and the scheduler is told when the next
//! target match or overflow happens. Nothing runs per instruction.
//!
//! Gate modes are not implemented yet (the counter runs ungated).

use crate::{
    intc::{Intc, Interrupt},
    scheduler::{Event, Scheduler},
};

/// Base address of timer 0.
pub const TIMERS_BASE: u32 = 0x1000_0000;
/// End of the timer register block.
pub const TIMERS_END: u32 = 0x1000_2000;

/// EE cycles per bus clock (the bus runs at half the EE clock).
const BUS_DIVIDER: u64 = 2;
/// EE cycles per NTSC scanline (approximate), for the HBLANK clock source.
pub(crate) const CYCLES_PER_SCANLINE: u64 = 18_743;

/// `Tn_MODE` bits.
mod mode {
    pub(super) const CLOCK: u32 = 0b11;
    pub(super) const ZERO_RETURN: u32 = 1 << 6;
    pub(super) const COUNT_ENABLE: u32 = 1 << 7;
    pub(super) const TARGET_IRQ: u32 = 1 << 8;
    pub(super) const OVERFLOW_IRQ: u32 = 1 << 9;
    pub(super) const TARGET_REACHED: u32 = 1 << 10;
    pub(super) const OVERFLOW_REACHED: u32 = 1 << 11;
    pub(super) const FLAGS: u32 = TARGET_REACHED | OVERFLOW_REACHED;
    pub(super) const WRITABLE: u32 = 0x3ff;
}

const INTERRUPTS: [Interrupt; 4] =
    [Interrupt::Timer0, Interrupt::Timer1, Interrupt::Timer2, Interrupt::Timer3];

#[derive(Debug, Clone, Default)]
struct Timer {
    mode: u32,
    target: u32,
    hold: u32,
    /// Count at `base_cycle`.
    base_count: u32,
    base_cycle: u64,
    /// Target already matched since the last wrap (prevents retriggering).
    target_matched: bool,
}

impl Timer {
    fn divider(&self) -> u64 {
        match self.mode & mode::CLOCK {
            0 => BUS_DIVIDER,
            1 => BUS_DIVIDER * 16,
            2 => BUS_DIVIDER * 256,
            _ => CYCLES_PER_SCANLINE,
        }
    }

    fn running(&self) -> bool {
        self.mode & mode::COUNT_ENABLE != 0
    }

    /// Unwrapped count at `now` (may exceed 16 bits before events apply).
    fn count_at(&self, now: u64) -> u64 {
        let elapsed = if self.running() { (now - self.base_cycle) / self.divider() } else { 0 };
        u64::from(self.base_count) + elapsed
    }

    /// Restarts lazy counting from `count` at `now`.
    fn rebase(&mut self, now: u64, count: u32) {
        self.base_count = count & 0xffff;
        self.base_cycle = now;
    }

    /// Cycle at which the next target match or overflow happens.
    fn next_event(&self) -> Option<u64> {
        if !self.running() {
            return None;
        }
        let count = u64::from(self.base_count);
        let target = u64::from(self.target);
        let goal = if !self.target_matched && target >= count { target } else { 0x1_0000 };
        Some(self.base_cycle + (goal - count).max(1) * self.divider())
    }
}

/// The EE timer block.
#[derive(Debug, Clone, Default)]
pub struct Timers {
    timers: [Timer; 4],
}

impl Timers {
    /// Reads a timer register.
    pub(crate) fn read(&self, addr: u32, now: u64) -> u32 {
        let (n, register) = decode(addr);
        let timer = &self.timers[n];
        match register {
            0x00 => (timer.count_at(now) & 0xffff) as u32,
            0x10 => timer.mode,
            0x20 => timer.target,
            0x30 if n < 2 => timer.hold,
            _ => 0,
        }
    }

    /// Writes a timer register and reschedules its next event.
    pub(crate) fn write(&mut self, addr: u32, value: u32, now: u64, scheduler: &mut Scheduler) {
        let (n, register) = decode(addr);
        let timer = &mut self.timers[n];
        let count = timer.count_at(now) as u32;
        match register {
            0x00 => {
                timer.rebase(now, value);
                timer.target_matched = false;
            }
            0x10 => {
                let flags = (timer.mode & mode::FLAGS) & !(value & mode::FLAGS);
                timer.mode = (value & mode::WRITABLE) | flags;
                timer.rebase(now, count);
            }
            0x20 => {
                timer.target = value & 0xffff;
                timer.target_matched = false;
                timer.rebase(now, count);
            }
            0x30 if n < 2 => timer.hold = value & 0xffff,
            _ => return,
        }
        reschedule(n, timer, scheduler);
    }

    /// Handles a scheduled target/overflow event for timer `n` at `at`.
    pub(crate) fn on_event(
        &mut self,
        n: usize,
        at: u64,
        intc: &mut Intc,
        scheduler: &mut Scheduler,
    ) {
        let timer = &mut self.timers[n];
        let count = timer.count_at(at);
        let mut raise = |timer: &mut Timer, enable: u32, flag: u32| {
            if timer.mode & enable != 0 && timer.mode & flag == 0 {
                timer.mode |= flag;
                intc.raise(INTERRUPTS[n]);
            }
        };

        if count > 0xffff {
            raise(timer, mode::OVERFLOW_IRQ, mode::OVERFLOW_REACHED);
            timer.rebase(at, (count - 0x1_0000) as u32);
            timer.target_matched = false;
        } else if count >= u64::from(timer.target) && !timer.target_matched {
            raise(timer, mode::TARGET_IRQ, mode::TARGET_REACHED);
            if timer.mode & mode::ZERO_RETURN != 0 {
                timer.rebase(at, 0);
            } else {
                timer.rebase(at, count as u32);
                timer.target_matched = true;
            }
        } else {
            timer.rebase(at, count as u32);
        }
        reschedule(n, timer, scheduler);
    }
}

fn reschedule(n: usize, timer: &Timer, scheduler: &mut Scheduler) {
    match timer.next_event() {
        Some(at) => scheduler.schedule(Event::Timer(n), at),
        None => scheduler.cancel(Event::Timer(n)),
    }
}

/// Splits an address into (timer index, register offset).
fn decode(addr: u32) -> (usize, u32) {
    (((addr >> 11) & 3) as usize, addr & 0x7f0)
}

#[cfg(test)]
mod tests {
    use super::*;

    const T0_COUNT: u32 = 0x1000_0000;
    const T0_MODE: u32 = 0x1000_0010;
    const T0_COMP: u32 = 0x1000_0020;

    fn fire_due(timers: &mut Timers, intc: &mut Intc, scheduler: &mut Scheduler, now: u64) {
        while let Some((Event::Timer(n), at)) = scheduler.pop_due(now) {
            timers.on_event(n, at, intc, scheduler);
        }
    }

    #[test]
    fn counts_at_bus_clock() {
        let (mut timers, mut scheduler) = (Timers::default(), Scheduler::default());
        timers.write(T0_MODE, mode::COUNT_ENABLE, 0, &mut scheduler);
        assert_eq!(timers.read(T0_COUNT, 200), 100);
    }

    #[test]
    fn target_interrupt_with_zero_return() {
        let (mut timers, mut intc, mut scheduler) =
            (Timers::default(), Intc::default(), Scheduler::default());
        timers.write(T0_COMP, 10, 0, &mut scheduler);
        let m = mode::COUNT_ENABLE | mode::TARGET_IRQ | mode::ZERO_RETURN;
        timers.write(T0_MODE, m, 0, &mut scheduler);
        assert_eq!(scheduler.next_deadline(), 20);

        fire_due(&mut timers, &mut intc, &mut scheduler, 20);
        assert_eq!(intc.stat(), 1 << Interrupt::Timer0 as u32);
        assert_ne!(timers.read(T0_MODE, 20) & mode::TARGET_REACHED, 0);
        assert_eq!(timers.read(T0_COUNT, 24), 2, "restarted from zero");

        // Writing 1 to the flag clears it.
        timers.write(T0_MODE, m | mode::TARGET_REACHED, 24, &mut scheduler);
        assert_eq!(timers.read(T0_MODE, 24) & mode::TARGET_REACHED, 0);
    }

    #[test]
    fn overflow_wraps_and_interrupts() {
        let (mut timers, mut intc, mut scheduler) =
            (Timers::default(), Intc::default(), Scheduler::default());
        timers.write(T0_COUNT, 0xfffe, 0, &mut scheduler);
        timers.write(T0_MODE, mode::COUNT_ENABLE | mode::OVERFLOW_IRQ, 0, &mut scheduler);
        fire_due(&mut timers, &mut intc, &mut scheduler, 4);
        assert_eq!(intc.stat(), 1 << Interrupt::Timer0 as u32);
        assert_eq!(timers.read(T0_COUNT, 4), 0);
    }
}
