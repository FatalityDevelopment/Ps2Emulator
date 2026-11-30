//! The debugger: runs the system on behalf of clients, stopping where they
//! asked.
//!
//! With nothing armed (no breakpoint, watchpoint or run-to address),
//! [`Debugger::run`] is [`System::run`]: compiled code, full speed. While
//! something is armed it interprets one instruction at a time, checking
//! breakpoints before each, watching its bus accesses while watchpoints
//! exist and recording it for traces, and goes back to full speed when
//! the last is gone.

use std::collections::{BTreeMap, BTreeSet};

use ps2_ee::EeError;
use ps2_system::{
    System,
    iop_access::{IopAccessLog, IopAccessRange},
};

use crate::{
    Breakpoint, BreakpointSpec, ClientId, Event, EventQueue, PointId, StopReason, WatchHit,
    WatchSpec, Watchpoint,
    breakpoint::{Action, is_call},
    iop_owner::IopOwners,
    space,
    trace::{Trace, TraceId, TraceObserver, TraceSpec},
    watch::WatchObserver,
};

/// EE return address register.
const RA: usize = 31;

/// Why a debugger request was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DebugError {
    /// The request needs execution paused.
    NotPaused,
    /// No breakpoint or watchpoint has this id.
    NoSuchPoint(PointId),
    /// The range cannot be watched: not contiguous bus memory, or empty.
    NotWatchable,
}

impl std::fmt::Display for DebugError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotPaused => f.write_str("execution is not paused"),
            Self::NoSuchPoint(id) => write!(f, "no breakpoint or watchpoint {}", id.0),
            Self::NotWatchable => f.write_str("the range is not watchable bus memory"),
        }
    }
}

impl std::error::Error for DebugError {}

/// Debugger state for one emulated system.
#[derive(Debug)]
pub struct Debugger {
    paused: bool,
    breakpoints: BTreeMap<PointId, Breakpoint>,
    /// Breakpoints by the physical address of their instruction.
    by_address: BTreeMap<u32, Vec<PointId>>,
    /// One-shot stops (step over/out, run to), by physical address.
    run_to: BTreeSet<u32>,
    watches: Vec<Watchpoint>,
    /// An instruction (physical address) not to stop at, the first one
    /// after resuming, so a breakpoint there does not hit again at once.
    skip: Option<u32>,
    /// Fields left in a frame advance.
    advance: Option<u32>,
    next_id: u32,
    events: EventQueue,
    /// Reused buffer for one instruction's watch hits.
    hits: Vec<WatchHit>,
    /// Armed traces and the clients that own them.
    traces: BTreeMap<TraceId, (ClientId, Trace)>,
    /// Which module IOP trace records ran in, while IOP accesses are traced.
    iop_owners: IopOwners,
}

impl Default for Debugger {
    fn default() -> Self {
        Self::new()
    }
}

/// The key breakpoints are matched by: the physical address of an EE
/// instruction, so every alias matches (the scratchpad keeps its virtual
/// address).
fn code_key(system: &System, vaddr: u32) -> u32 {
    system.ee.physical_address(vaddr).unwrap_or(vaddr)
}

impl Debugger {
    /// A debugger with nothing armed, not paused.
    pub fn new() -> Self {
        Self {
            paused: false,
            breakpoints: BTreeMap::new(),
            by_address: BTreeMap::new(),
            run_to: BTreeSet::new(),
            watches: Vec::new(),
            skip: None,
            advance: None,
            next_id: 1,
            events: EventQueue::default(),
            hits: Vec::new(),
            traces: BTreeMap::new(),
            iop_owners: IopOwners::default(),
        }
    }

    /// Whether execution is paused.
    pub fn paused(&self) -> bool {
        self.paused
    }

    /// Whether anything forces instruction-at-a-time execution.
    pub fn armed(&self) -> bool {
        !self.by_address.is_empty()
            || !self.run_to.is_empty()
            || !self.watches.is_empty()
            || self.traces.values().any(|(_, t)| t.needs_ee_steps())
    }

    /// Arms a trace owned by `owner`.
    pub fn start_trace(&mut self, spec: TraceSpec, owner: ClientId) -> TraceId {
        let id = TraceId(self.next_id);
        self.next_id += 1;
        self.traces.insert(id, (owner, Trace::new(spec)));
        id
    }

    /// An armed trace, as far as it got.
    pub fn trace(&self, id: TraceId) -> Option<&Trace> {
        self.traces.get(&id).map(|(_, t)| t)
    }

    /// Disarms a trace and hands over what it recorded, with the IOP
    /// accesses the bus logged since the last run.
    pub fn stop_trace(&mut self, system: &mut System, id: TraceId) -> Option<Trace> {
        self.take_iop_log(system);
        let (_, mut trace) = self.traces.remove(&id)?;
        let owners = &self.iop_owners;
        trace.confirm_modules(|m, pc, code| owners.confirms(&m.name, m.text, pc, code));
        Some(trace)
    }

    /// Armed traces' ids.
    pub fn traces(&self) -> impl Iterator<Item = TraceId> + '_ {
        self.traces.keys().copied()
    }

    /// Events waiting for clients.
    pub fn events(&mut self) -> &mut EventQueue {
        &mut self.events
    }

    /// Pauses execution at the current instruction.
    pub fn pause(&mut self, system: &System, client: ClientId) {
        if !self.paused {
            self.stop(system, StopReason::Requested(client));
        }
    }

    /// Resumes execution. A breakpoint on the current instruction does not
    /// hit until it is reached again.
    pub fn resume(&mut self, system: &System) {
        if self.paused {
            self.skip = Some(code_key(system, system.ee.pc()));
            self.paused = false;
            self.events.push(Event::Resumed);
        }
    }

    fn stop(&mut self, system: &System, reason: StopReason) {
        self.paused = true;
        self.advance = None;
        self.events.push(Event::Paused { reason, pc: system.ee.pc() });
    }

    /// Runs up to `cycles` EE cycles unless paused, stopping (and pausing)
    /// where clients asked. An emulation error pauses too, and is returned.
    pub fn run(&mut self, system: &mut System, cycles: u64) -> Result<(), EeError> {
        self.arm_iop_log(system);
        let result = self.run_armed(system, cycles);
        self.take_iop_log(system);
        result
    }

    /// Has the bus log the IOP accesses the traces ask for (and nothing
    /// when none do).
    fn arm_iop_log(&mut self, system: &mut System) {
        let ranges: Vec<IopAccessRange> = self
            .traces
            .values()
            .flat_map(|(_, t)| &t.spec().iop_accesses)
            .map(|a| IopAccessRange { range: a.range.clone(), reads: a.reads, writes: a.writes })
            .collect();
        let current = system.bus.iop_access_log.as_deref().map(IopAccessLog::ranges);
        if current.unwrap_or_default() == ranges.as_slice() {
            return;
        }
        // Ranges changed: what the old log holds goes to the traces first.
        self.take_iop_log(system);
        if ranges.is_empty() {
            self.iop_owners = IopOwners::default();
        }
        system.bus.iop_access_log =
            (!ranges.is_empty()).then(|| Box::new(IopAccessLog::new(ranges)));
    }

    /// Gives the traces what the bus logged since last time.
    fn take_iop_log(&mut self, system: &mut System) {
        let Some(log) = system.bus.iop_access_log.as_deref_mut() else { return };
        let (accesses, lost) = log.take();
        self.iop_owners.tick(system);
        if accesses.is_empty() && lost == 0 {
            return;
        }
        let owners = self.iop_owners.owners(system, accesses.iter().map(|a| a.pc));
        let list = self.iop_owners.list();
        let owners: Vec<_> = owners.iter().map(|o| o.map(|i| &list[i])).collect();
        for (_, trace) in self.traces.values_mut() {
            trace.iop_accesses(&accesses, lost, &owners);
        }
    }

    fn run_armed(&mut self, system: &mut System, cycles: u64) -> Result<(), EeError> {
        if self.paused {
            return Ok(());
        }
        if !self.armed() {
            self.skip = None;
            return system
                .run(cycles)
                .inspect_err(|e| self.stop(system, StopReason::Error(e.clone())));
        }
        let end = system.ee.cycles().saturating_add(cycles);
        while system.ee.cycles() < end {
            let key = code_key(system, system.ee.pc());
            if self.skip.take() != Some(key)
                && let Some(reason) = self.check_breakpoints(system, key)
            {
                self.stop(system, reason);
                return Ok(());
            }
            match self.step_one(system) {
                Ok(None) => {}
                Ok(Some(reason)) => {
                    self.stop(system, reason);
                    return Ok(());
                }
                Err(e) => {
                    self.stop(system, StopReason::Error(e.clone()));
                    return Err(e);
                }
            }
        }
        Ok(())
    }

    /// Whether execution stops before the instruction at physical `key`;
    /// logs breakpoints with [`Action::Log`] on the way.
    fn check_breakpoints(&mut self, system: &mut System, key: u32) -> Option<StopReason> {
        if self.run_to.remove(&key) {
            self.run_to.clear();
            return Some(StopReason::RunTo);
        }
        let ids = self.by_address.get(&key)?;
        let mut stop = None;
        for id in ids {
            let breakpoint = self.breakpoints.get_mut(id).expect("indexed breakpoints exist");
            if !breakpoint.visit(system) {
                continue;
            }
            match breakpoint.spec.action {
                Action::Break => stop = stop.or(Some(StopReason::Breakpoint(*id))),
                Action::Log => {
                    self.events.push(Event::BreakpointLogged { id: *id, pc: system.ee.pc() });
                }
            }
        }
        stop
    }

    /// Executes one instruction, watching its accesses if watchpoints
    /// exist. Logged hits become events; the first breaking hit is
    /// returned.
    fn step_one(&mut self, system: &mut System) -> Result<Option<StopReason>, EeError> {
        if self.traces.values().any(|(_, t)| t.needs_ee_steps()) {
            return self.step_traced(system);
        }
        if self.watches.is_empty() {
            return system.step().map(|()| None);
        }
        let mut hits = std::mem::take(&mut self.hits);
        let mut observer =
            WatchObserver { watches: &mut self.watches, pc: system.ee.pc(), hits: &mut hits };
        let result = system.step_observed(&mut observer);
        let stop = self.take_hits(&mut hits);
        self.hits = hits;
        result.map(|()| stop)
    }

    /// Turns watch hits into events; the first breaking one is returned.
    fn take_hits(&mut self, hits: &mut Vec<WatchHit>) -> Option<StopReason> {
        let mut stop = None;
        for hit in hits.drain(..) {
            match hit.action {
                Action::Break => stop = stop.or(Some(StopReason::Watchpoint(hit))),
                Action::Log => self.events.push(Event::WatchLogged(hit)),
            }
        }
        stop
    }

    /// [`Debugger::step_one`] with traces armed: each sees the instruction
    /// before it runs, the accesses it logs, and where execution went.
    fn step_traced(&mut self, system: &mut System) -> Result<Option<StopReason>, EeError> {
        let pc = system.ee.pc();
        let key = code_key(system, pc);
        let word = system.ee.debug_read32(&mut system.bus, pc);
        for (_, trace) in self.traces.values_mut() {
            trace.before(pc, key);
        }
        let observe =
            !self.watches.is_empty() || self.traces.values().any(|(_, t)| t.watches_accesses());
        let mut hits = std::mem::take(&mut self.hits);
        let result = if observe {
            let inner = WatchObserver { watches: &mut self.watches, pc, hits: &mut hits };
            let traces =
                self.traces.values_mut().map(|(_, t)| t).filter(|t| t.watches_accesses()).collect();
            let fetch = system.ee.physical_address(pc);
            let mut observer = TraceObserver { traces, pc, fetch, inner };
            system.step_observed(&mut observer)
        } else {
            system.step()
        };
        let stop = self.take_hits(&mut hits);
        self.hits = hits;
        let (taken, now) = (system.ee.in_branch_delay(), system.ee.pc());
        for (_, trace) in self.traces.values_mut() {
            trace.after(pc, word, taken, now, |r| system.ee.gpr(r) as u32);
        }
        result.map(|()| stop)
    }

    /// Executes one instruction (and its delay slot, if it is a branch)
    /// and stays paused.
    pub fn step_into(&mut self, system: &mut System) -> Result<(), DebugError> {
        if !self.paused {
            return Err(DebugError::NotPaused);
        }
        let mut reason = StopReason::Step;
        for first in [true, false] {
            if !first && !system.ee.in_branch_delay() {
                break;
            }
            match self.step_one(system) {
                Ok(None) => {}
                Ok(Some(hit)) => {
                    reason = hit;
                    break;
                }
                Err(e) => {
                    reason = StopReason::Error(e);
                    break;
                }
            }
        }
        self.stop(system, reason);
        Ok(())
    }

    /// Steps over a call (runs until the instruction after its delay slot)
    /// or, on any other instruction, steps into it.
    pub fn step_over(&mut self, system: &mut System) -> Result<(), DebugError> {
        if !self.paused {
            return Err(DebugError::NotPaused);
        }
        let pc = system.ee.pc();
        if is_call(system.ee.debug_read32(&mut system.bus, pc)) {
            self.run_to(system, pc.wrapping_add(8));
            Ok(())
        } else {
            self.step_into(system)
        }
    }

    /// Runs until the current function returns to `$ra`. Right in leaf
    /// functions and wherever `$ra` still holds the return address.
    pub fn step_out(&mut self, system: &mut System) -> Result<(), DebugError> {
        if !self.paused {
            return Err(DebugError::NotPaused);
        }
        self.run_to(system, system.ee.gpr(RA) as u32);
        Ok(())
    }

    /// Resumes until EE virtual `address` is reached (or something else
    /// stops execution first).
    pub fn run_to(&mut self, system: &System, address: u32) {
        self.run_to.insert(code_key(system, address));
        self.resume(system);
    }

    /// Resumes for `fields` fields, then pauses (see
    /// [`Debugger::field_done`]).
    pub fn frame_advance(&mut self, system: &System, fields: u32) {
        self.resume(system);
        self.advance = Some(fields.max(1));
    }

    /// Called by the frontend after each emulated field: counts down a
    /// frame advance.
    pub fn field_done(&mut self, system: &System) {
        match self.advance {
            Some(left) if left <= 1 => self.stop(system, StopReason::FrameAdvance),
            Some(left) => self.advance = Some(left - 1),
            None => {}
        }
    }

    fn next_id(&mut self) -> PointId {
        let id = PointId(self.next_id);
        self.next_id = self.next_id.wrapping_add(1).max(1);
        id
    }

    /// Sets a breakpoint for `owner`.
    pub fn set_breakpoint(
        &mut self,
        system: &System,
        owner: ClientId,
        spec: BreakpointSpec,
    ) -> PointId {
        let id = self.next_id();
        self.by_address.entry(code_key(system, spec.address)).or_default().push(id);
        self.breakpoints.insert(id, Breakpoint { id, owner, spec, hits: 0, enabled: true });
        id
    }

    /// Sets a watchpoint for `owner`.
    pub fn set_watchpoint(
        &mut self,
        system: &System,
        owner: ClientId,
        spec: WatchSpec,
    ) -> Result<PointId, DebugError> {
        let bus_range = space::bus_range(system, spec.space, spec.offset, spec.len)
            .ok_or(DebugError::NotWatchable)?;
        let id = self.next_id();
        self.watches.push(Watchpoint { id, owner, spec, bus_range, hits: 0, enabled: true });
        Ok(id)
    }

    /// Removes a breakpoint or watchpoint.
    pub fn remove(&mut self, system: &System, id: PointId) -> Result<(), DebugError> {
        if let Some(breakpoint) = self.breakpoints.remove(&id) {
            let key = code_key(system, breakpoint.spec.address);
            if let Some(ids) = self.by_address.get_mut(&key) {
                ids.retain(|&other| other != id);
                if ids.is_empty() {
                    self.by_address.remove(&key);
                }
            }
            return Ok(());
        }
        let before = self.watches.len();
        self.watches.retain(|w| w.id != id);
        if self.watches.len() == before {
            return Err(DebugError::NoSuchPoint(id));
        }
        Ok(())
    }

    /// Enables or disables a breakpoint or watchpoint. Disabled points
    /// still keep execution interpreted; remove them for full speed.
    pub fn set_enabled(&mut self, id: PointId, enabled: bool) -> Result<(), DebugError> {
        if let Some(breakpoint) = self.breakpoints.get_mut(&id) {
            breakpoint.enabled = enabled;
        } else if let Some(watch) = self.watches.iter_mut().find(|w| w.id == id) {
            watch.enabled = enabled;
        } else {
            return Err(DebugError::NoSuchPoint(id));
        }
        Ok(())
    }

    /// Removes every breakpoint and watchpoint `owner` set (a client
    /// disconnected).
    pub fn remove_owned(&mut self, system: &System, owner: ClientId) {
        let owned: Vec<PointId> = self
            .breakpoints
            .values()
            .map(|b| (b.id, b.owner))
            .chain(self.watches.iter().map(|w| (w.id, w.owner)))
            .filter(|&(_, o)| o == owner)
            .map(|(id, _)| id)
            .collect();
        for id in owned {
            self.remove(system, id).expect("listed points exist");
        }
        self.traces.retain(|_, (o, _)| *o != owner);
    }

    /// Every breakpoint, by id.
    pub fn breakpoints(&self) -> impl Iterator<Item = &Breakpoint> {
        self.breakpoints.values()
    }

    /// Every watchpoint, in the order they were set.
    pub fn watchpoints(&self) -> impl Iterator<Item = &Watchpoint> {
        self.watches.iter()
    }
}
