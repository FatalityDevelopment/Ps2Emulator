//! Lazily evaluated hardware counter, shared by the EE and IOP timers.
//!
//! Instead of ticking every cycle, a counter remembers its value at a base
//! cycle and derives the current value from the elapsed time. Rebasing at
//! the exact cycle of a scheduled event loses no precision; rebasing on a
//! register write drops the partial tick in progress.

/// A counter advancing by one every `divider` EE cycles while running.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LazyCounter {
    base_count: u64,
    base_cycle: u64,
    divider: u64,
    running: bool,
}

impl Default for LazyCounter {
    fn default() -> Self {
        Self { base_count: 0, base_cycle: 0, divider: 1, running: false }
    }
}

ps2_state::fields!(LazyCounter { base_count, base_cycle, divider, running });

impl LazyCounter {
    /// Value at EE cycle `now` (unwrapped; callers apply width and wrap).
    ///
    /// `now` may lie slightly before the base cycle when a lagging
    /// component (the IOP) reads a counter rebased by a later event.
    #[inline]
    pub(crate) fn count_at(&self, now: u64) -> u64 {
        let elapsed =
            if self.running { now.saturating_sub(self.base_cycle) / self.divider } else { 0 };
        self.base_count + elapsed
    }

    /// Restarts counting from `count` at `now` with the given clock.
    pub(crate) fn restart(&mut self, now: u64, count: u64, divider: u64, running: bool) {
        *self = Self { base_count: count, base_cycle: now, divider: divider.max(1), running };
    }

    /// Restarts from `count` at `now`, keeping the current clock.
    pub(crate) fn rebase(&mut self, now: u64, count: u64) {
        self.restart(now, count, self.divider, self.running);
    }

    /// EE cycle at which the counter reaches `count` (at least one tick
    /// ahead), or `None` while stopped.
    pub(crate) fn cycle_of(&self, count: u64) -> Option<u64> {
        let ticks = count.saturating_sub(self.base_count).max(1);
        self.running.then(|| self.base_cycle + ticks * self.divider)
    }

    /// Value at the last rebase.
    pub(crate) fn base(&self) -> u64 {
        self.base_count
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_with_divider_and_predicts_targets() {
        let mut counter = LazyCounter::default();
        counter.restart(100, 5, 4, true);
        assert_eq!(counter.count_at(100), 5);
        assert_eq!(counter.count_at(111), 7);
        assert_eq!(counter.count_at(50), 5, "reads before the base are clamped");
        assert_eq!(counter.cycle_of(10), Some(120));
        counter.restart(0, 0, 4, false);
        assert_eq!(counter.count_at(1000), 0);
        assert_eq!(counter.cycle_of(10), None);
    }
}
