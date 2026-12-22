//! Event scheduler driving everything that is not the EE instruction stream.
//!
//! Time is measured in EE cycles. Each event kind has at most one pending
//! deadline, so the scheduler is a tiny fixed array: scheduling is O(1),
//! finding the next deadline is a scan over a handful of slots, and the hot
//! loop only compares the current cycle with a cached `next` value.

/// Things that happen at a point in time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event {
    /// EE timer `n` reaches its target or overflows.
    Timer(usize),
    /// The GS enters vertical blank.
    VblankStart,
    /// The GS leaves vertical blank.
    VblankEnd,
    /// The IOP catches up with the EE.
    IopSync,
    /// IOP timer `n` reaches its target or overflows.
    IopTimer(usize),
    /// The DMA transfer of SPU2 core `n` completes.
    Spu2Dma(usize),
    /// A pending INTC request reaches the EE's INT0 line.
    Int0,
}

impl Event {
    const SPU2_DMA: usize = 7 + crate::iop_timers::COUNT;
    const INT0: usize = Self::SPU2_DMA + 2;
    const COUNT: usize = Self::INT0 + 1;

    fn slot(self) -> usize {
        match self {
            Self::Timer(n) => n,
            Self::VblankStart => 4,
            Self::VblankEnd => 5,
            Self::IopSync => 6,
            Self::IopTimer(n) => 7 + n,
            Self::Spu2Dma(n) => Self::SPU2_DMA + n,
            Self::Int0 => Self::INT0,
        }
    }

    fn from_slot(slot: usize) -> Self {
        match slot {
            0..=3 => Self::Timer(slot),
            4 => Self::VblankStart,
            5 => Self::VblankEnd,
            6 => Self::IopSync,
            Self::INT0 => Self::Int0,
            n if n >= Self::SPU2_DMA => Self::Spu2Dma(n - Self::SPU2_DMA),
            n => Self::IopTimer(n - 7),
        }
    }
}

/// Pending event deadlines.
#[derive(Debug, Clone)]
pub struct Scheduler {
    deadlines: [u64; Event::COUNT],
    next: u64,
}

impl Default for Scheduler {
    fn default() -> Self {
        Self { deadlines: [u64::MAX; Event::COUNT], next: u64::MAX }
    }
}

ps2_state::fields!(Scheduler { deadlines, next });

impl Scheduler {
    /// Schedules (or reschedules) `event` at absolute cycle `at`.
    pub fn schedule(&mut self, event: Event, at: u64) {
        let before = std::mem::replace(&mut self.deadlines[event.slot()], at);
        if self.next != 0 && before > self.next {
            // Another event is the earliest one so far.
            self.next = self.next.min(at);
        } else {
            self.recompute();
        }
    }

    /// Cancels `event` if pending.
    pub fn cancel(&mut self, event: Event) {
        self.deadlines[event.slot()] = u64::MAX;
        self.recompute();
    }

    /// Whether `event` has a pending deadline.
    pub fn is_scheduled(&self, event: Event) -> bool {
        self.deadlines[event.slot()] != u64::MAX
    }

    /// Cycle of the earliest pending event (`u64::MAX` if none).
    #[inline]
    pub fn next_deadline(&self) -> u64 {
        self.next
    }

    /// Cycle of the earliest pending event, even while woken early
    /// (`u64::MAX` if none).
    pub fn earliest(&self) -> u64 {
        self.deadlines.iter().copied().min().unwrap_or(u64::MAX)
    }

    /// Makes the next deadline check succeed immediately, so the owner
    /// runs its event handling (e.g. to propagate a changed signal) without
    /// adding a separate per-step check.
    #[inline]
    pub fn wake(&mut self) {
        self.next = 0;
    }

    /// Removes and returns the earliest event due at or before `now`.
    pub fn pop_due(&mut self, now: u64) -> Option<(Event, u64)> {
        if self.next > now {
            return None;
        }
        let (slot, &at) = self.deadlines.iter().enumerate().min_by_key(|&(_, at)| *at)?;
        if at > now {
            // Woken early: nothing is actually due yet.
            self.next = at;
            return None;
        }
        self.deadlines[slot] = u64::MAX;
        self.recompute();
        Some((Event::from_slot(slot), at))
    }

    fn recompute(&mut self) {
        self.next = self.deadlines.iter().copied().min().unwrap_or(u64::MAX);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pops_events_in_deadline_order() {
        let mut scheduler = Scheduler::default();
        scheduler.schedule(Event::VblankStart, 100);
        scheduler.schedule(Event::Timer(1), 50);
        scheduler.schedule(Event::VblankEnd, 75);
        assert_eq!(scheduler.next_deadline(), 50);
        assert_eq!(scheduler.pop_due(60), Some((Event::Timer(1), 50)));
        assert_eq!(scheduler.pop_due(60), None);
        assert_eq!(scheduler.pop_due(200), Some((Event::VblankEnd, 75)));
        assert_eq!(scheduler.pop_due(200), Some((Event::VblankStart, 100)));
        assert_eq!(scheduler.next_deadline(), u64::MAX);
    }

    #[test]
    fn every_slot_round_trips() {
        for slot in 0..Event::COUNT {
            assert_eq!(Event::from_slot(slot).slot(), slot);
        }
    }

    #[test]
    fn wake_forces_a_check_without_popping_future_events() {
        let mut scheduler = Scheduler::default();
        scheduler.schedule(Event::VblankStart, 100);
        scheduler.wake();
        assert_eq!(scheduler.next_deadline(), 0);
        assert_eq!(scheduler.pop_due(10), None);
        assert_eq!(scheduler.next_deadline(), 100);
    }

    #[test]
    fn rescheduling_replaces_the_deadline() {
        let mut scheduler = Scheduler::default();
        scheduler.schedule(Event::Timer(0), 10);
        scheduler.schedule(Event::Timer(0), 30);
        assert_eq!(scheduler.next_deadline(), 30);
        scheduler.cancel(Event::Timer(0));
        assert_eq!(scheduler.next_deadline(), u64::MAX);
    }
}
