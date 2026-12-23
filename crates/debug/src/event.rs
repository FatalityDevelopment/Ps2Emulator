//! What the debugger tells its clients: execution stopping and starting,
//! logged breakpoint and watchpoint hits.

use std::collections::VecDeque;

use ps2_ee::EeError;

use crate::{ClientId, PointId, Processor, WatchHit};

/// Why execution paused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StopReason {
    /// A client asked.
    Requested(ClientId),
    /// A breakpoint fired.
    Breakpoint(PointId),
    /// A watchpoint fired; the accessing instruction has completed.
    Watchpoint(WatchHit),
    /// A step finished.
    Step,
    /// A run-to address (step over, step out, run to) was reached.
    RunTo,
    /// A frame advance ran its fields.
    FrameAdvance,
    /// The emulator stopped with an error.
    Error(EeError),
}

/// Something that happened.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    /// Execution paused at `pc`.
    Paused {
        /// Why.
        reason: StopReason,
        /// The program counter of `cpu`.
        pc: u32,
        /// The processor that stopped (the IOP for its breakpoints and
        /// watches; the EE otherwise).
        cpu: Processor,
        /// Why a condition could not be evaluated; else empty.
        message: String,
    },
    /// Execution resumed.
    Resumed,
    /// A breakpoint with [`crate::Action::Log`] was reached.
    BreakpointLogged {
        /// The breakpoint.
        id: PointId,
        /// The program counter of `cpu`.
        pc: u32,
        /// The processor.
        cpu: Processor,
        /// What its [`crate::Rule`] says (empty without one).
        message: String,
    },
    /// A watchpoint with [`crate::Action::Log`] matched.
    WatchLogged {
        /// The access.
        hit: WatchHit,
        /// What its [`crate::Rule`] says (empty without one).
        message: String,
    },
}

/// An event and its place in the sequence of all events.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Numbered {
    /// Increases by one per event; a gap means events were dropped.
    pub sequence: u64,
    /// The event.
    pub event: Event,
}

/// Events waiting for clients, bounded: when full, the oldest go.
#[derive(Debug)]
pub struct EventQueue {
    events: VecDeque<Numbered>,
    capacity: usize,
    next: u64,
    dropped: u64,
}

impl EventQueue {
    /// A queue holding at most `capacity` events.
    pub fn new(capacity: usize) -> Self {
        Self { events: VecDeque::new(), capacity: capacity.max(1), next: 0, dropped: 0 }
    }

    pub(crate) fn push(&mut self, event: Event) {
        if self.events.len() == self.capacity {
            self.events.pop_front();
            self.dropped += 1;
        }
        self.events.push_back(Numbered { sequence: self.next, event });
        self.next += 1;
    }

    /// Takes every waiting event, oldest first.
    pub fn drain(&mut self) -> impl Iterator<Item = Numbered> + '_ {
        self.events.drain(..)
    }

    /// Events dropped because the queue was full.
    pub fn dropped(&self) -> u64 {
        self.dropped
    }
}

impl Default for EventQueue {
    fn default() -> Self {
        Self::new(4096)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_full_queue_drops_the_oldest() {
        let mut queue = EventQueue::new(2);
        for _ in 0..3 {
            queue.push(Event::Resumed);
        }
        let sequences: Vec<_> = queue.drain().map(|e| e.sequence).collect();
        assert_eq!(sequences, [1, 2]);
        assert_eq!(queue.dropped(), 1);
    }
}
