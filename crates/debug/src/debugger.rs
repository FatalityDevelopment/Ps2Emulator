//! The debugger: runs the system on behalf of clients, stopping where they
//! asked.
//!
//! With nothing armed (no breakpoint, watchpoint or run-to address),
//! [`Debugger::run`] is [`System::run`]: compiled code, full speed. While
//! something is armed it interprets one instruction at a time, checking
//! breakpoints before each, watching its bus accesses while watchpoints
//! exist and recording it for traces, and goes back to full speed when
//! the last is gone.
//!
//! IOP breakpoints and watches go to the system's checked IOP loop
//! ([`ps2_system::iop_debug`]); after each EE instruction the debugger
//! looks whether the IOP stopped there.

use std::collections::{BTreeMap, BTreeSet};

use ps2_ee::EeError;
use ps2_system::{
    System,
    iop_access::{IopAccessLog, IopAccessRange},
    iop_debug::{IopStop, IopWatch, iop_physical},
};

use crate::{
    AccessKind, AddressSpace, Breakpoint, BreakpointSpec, ClientId, Event, EventQueue, PointId,
    Processor, StopReason, WatchHit, WatchSpec, Watchpoint,
    breakpoint::{Action, is_call},
    iop_owner::IopOwners,
    rule::{Rule, Scope},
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

/// A reason to pause, with a note on it (see [`Event::Paused`]).
#[derive(Debug)]
struct Stop {
    reason: StopReason,
    message: String,
}

impl From<StopReason> for Stop {
    fn from(reason: StopReason) -> Self {
        Self { reason, message: String::new() }
    }
}

/// Whether a hit of `id` counts under its rule, with the rule's note.
fn allowed(
    rules: &BTreeMap<PointId, Rule>,
    id: PointId,
    system: &mut System,
    cpu: Processor,
    hit: Option<WatchHit>,
) -> Option<String> {
    match rules.get(&id) {
        Some(rule) => rule.holds(&mut Scope { system, cpu, hit }),
        None => Some(String::new()),
    }
}

/// Counts a watchpoint's hit if its rule lets it, logging it or giving the
/// reason to stop.
fn weigh_hit(
    watch: &mut Watchpoint,
    rules: &BTreeMap<PointId, Rule>,
    events: &mut EventQueue,
    system: &mut System,
    hit: WatchHit,
) -> Option<Stop> {
    let note = allowed(rules, watch.id, system, watch.cpu, Some(hit))?;
    watch.hits = watch.hits.saturating_add(1);
    if rules.get(&watch.id).is_some_and(|r| watch.hits < r.hit_count) {
        return None;
    }
    match hit.action {
        Action::Break => Some(Stop { reason: StopReason::Watchpoint(hit), message: note }),
        Action::Log => {
            let message = logged(rules, watch.id, system, watch.cpu, Some(hit), note);
            events.push(Event::WatchLogged { hit, message });
            None
        }
    }
}

/// What a logged hit of `id` says: its rule's message, after `note`.
fn logged(
    rules: &BTreeMap<PointId, Rule>,
    id: PointId,
    system: &mut System,
    cpu: Processor,
    hit: Option<WatchHit>,
    note: String,
) -> String {
    let message =
        rules.get(&id).map(|r| r.message(&mut Scope { system, cpu, hit })).unwrap_or_default();
    match (note.is_empty(), message.is_empty()) {
        (true, _) => message,
        (_, true) => note,
        _ => format!("{message} ({note})"),
    }
}

/// Debugger state for one emulated system.
#[derive(Debug)]
pub struct Debugger {
    paused: bool,
    breakpoints: BTreeMap<PointId, Breakpoint>,
    /// Conditions and log messages of breakpoints and watchpoints.
    rules: BTreeMap<PointId, Rule>,
    /// Breakpoints by the physical address of their instruction.
    by_address: BTreeMap<u32, Vec<PointId>>,
    /// IOP breakpoints by the physical address of their instruction.
    iop_by_address: BTreeMap<u32, Vec<PointId>>,
    /// IOP watchpoints.
    iop_watches: Vec<Watchpoint>,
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
    /// The IOP's breakpoints or watches changed since they were last given
    /// to the system.
    iop_dirty: bool,
    /// The IOP stopped at a breakpoint or watch this pause reported: any
    /// resume lets it go on.
    iop_stopped: bool,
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
            rules: BTreeMap::new(),
            by_address: BTreeMap::new(),
            iop_by_address: BTreeMap::new(),
            iop_watches: Vec::new(),
            iop_dirty: false,
            iop_stopped: false,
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
            || !self.iop_by_address.is_empty()
            || !self.iop_watches.is_empty()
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

    fn stop(&mut self, system: &System, stop: impl Into<Stop>) {
        self.pause_at(stop.into(), system.ee.pc(), Processor::Ee);
    }

    fn pause_at(&mut self, Stop { reason, message }: Stop, pc: u32, cpu: Processor) {
        self.paused = true;
        self.advance = None;
        self.events.push(Event::Paused { reason, pc, cpu, message });
    }

    /// Pauses for the IOP, stopped at `pc`.
    fn stop_iop(&mut self, stop: Stop, pc: u32) {
        self.iop_stopped = true;
        self.pause_at(stop, pc, Processor::Iop);
    }

    /// Hands the IOP's breakpoints and watches to the system.
    fn sync_iop(&self, system: &mut System) {
        let breakpoints = self
            .iop_by_address
            .iter()
            .filter(|(_, ids)| {
                ids.iter().any(|id| self.breakpoints.get(id).is_some_and(|b| b.enabled))
            })
            .map(|(&key, _)| key)
            .collect();
        let watches = self
            .iop_watches
            .iter()
            .filter(|w| w.enabled)
            .map(|w| IopWatch {
                range: w.bus_range.clone(),
                reads: w.spec.kind != AccessKind::Write,
                writes: w.spec.kind != AccessKind::Read,
            })
            .collect();
        system.set_iop_debug(breakpoints, watches);
    }

    /// Whether the IOP stopped at one of its breakpoints or watches, as a
    /// reason to pause (log actions are recorded and the IOP let go).
    fn check_iop(&mut self, system: &mut System) -> Option<(Stop, u32)> {
        let stop = system.iop_stop()?;
        let reason = match stop {
            IopStop::Breakpoint { pc } => {
                let mut reason = None;
                for id in self.iop_by_address.get(&iop_physical(pc)).cloned().unwrap_or_default() {
                    let Some(breakpoint) = self.breakpoints.get_mut(&id) else { continue };
                    if !breakpoint.enabled {
                        continue;
                    }
                    let cpu = Processor::Iop;
                    let Some(note) = allowed(&self.rules, id, system, cpu, None) else { continue };
                    if !breakpoint.count() {
                        continue;
                    }
                    match breakpoint.spec.action {
                        Action::Break => {
                            reason = reason.or(Some(Stop {
                                reason: StopReason::Breakpoint(id),
                                message: note,
                            }));
                        }
                        Action::Log => {
                            let message = logged(&self.rules, id, system, cpu, None, note);
                            self.events.push(Event::BreakpointLogged { id, pc, cpu, message });
                        }
                    }
                }
                reason.map(|r| (r, pc))
            }
            IopStop::Watch { pc, address, size, write, value } => {
                let mut reason = None;
                let end = address.saturating_add(u32::from(size));
                for watch in self.iop_watches.iter_mut().filter(|w| w.enabled) {
                    let overlaps = address < watch.bus_range.end && watch.bus_range.start < end;
                    let covers = match watch.spec.kind {
                        AccessKind::Read => !write,
                        AccessKind::Write => write,
                        AccessKind::ReadWrite => true,
                    };
                    if !overlaps
                        || !covers
                        || watch.spec.value.is_some_and(|v| v != u128::from(value))
                    {
                        continue;
                    }
                    let hit = WatchHit {
                        id: watch.id,
                        pc,
                        address,
                        cpu: Processor::Iop,
                        size,
                        write,
                        value: u128::from(value),
                        action: watch.spec.action,
                    };
                    let stop = weigh_hit(watch, &self.rules, &mut self.events, system, hit);
                    reason = reason.or(stop);
                }
                reason.map(|r| (r, pc))
            }
        };
        if reason.is_none() {
            // Only logs (or a hit count not reached): the IOP goes on.
            system.resume_iop();
        }
        reason
    }

    /// Runs up to `cycles` EE cycles unless paused, stopping (and pausing)
    /// where clients asked. An emulation error pauses too, and is returned.
    pub fn run(&mut self, system: &mut System, cycles: u64) -> Result<(), EeError> {
        if std::mem::take(&mut self.iop_dirty) {
            self.sync_iop(system);
        }
        if !self.paused && std::mem::take(&mut self.iop_stopped) {
            system.resume_iop();
        }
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
                Ok(None) => {
                    if let Some((reason, pc)) = self.check_iop(system) {
                        self.stop_iop(reason, pc);
                        return Ok(());
                    }
                }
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
    fn check_breakpoints(&mut self, system: &mut System, key: u32) -> Option<Stop> {
        if self.run_to.remove(&key) {
            self.run_to.clear();
            return Some(StopReason::RunTo.into());
        }
        let ids = self.by_address.get(&key)?;
        let mut stop = None;
        for id in ids {
            let breakpoint = self.breakpoints.get_mut(id).expect("indexed breakpoints exist");
            if !breakpoint.applies(system) {
                continue;
            }
            let cpu = Processor::Ee;
            let Some(note) = allowed(&self.rules, *id, system, cpu, None) else { continue };
            if !breakpoint.count() {
                continue;
            }
            match breakpoint.spec.action {
                Action::Break => {
                    stop =
                        stop.or(Some(Stop { reason: StopReason::Breakpoint(*id), message: note }));
                }
                Action::Log => {
                    let message = logged(&self.rules, *id, system, cpu, None, note);
                    let pc = system.ee.pc();
                    self.events.push(Event::BreakpointLogged { id: *id, pc, cpu, message });
                }
            }
        }
        stop
    }

    /// Executes one instruction, watching its accesses if watchpoints
    /// exist. Logged hits become events; the first breaking hit is
    /// returned.
    fn step_one(&mut self, system: &mut System) -> Result<Option<Stop>, EeError> {
        if self.traces.values().any(|(_, t)| t.needs_ee_steps()) {
            return self.step_traced(system);
        }
        if self.watches.is_empty() {
            return system.step().map(|()| None);
        }
        let mut hits = std::mem::take(&mut self.hits);
        let mut observer =
            WatchObserver { watches: &self.watches, pc: system.ee.pc(), hits: &mut hits };
        let result = system.step_observed(&mut observer);
        let stop = self.take_hits(system, &mut hits);
        self.hits = hits;
        result.map(|()| stop)
    }

    /// Weighs watch hits: those that count become events or stop execution;
    /// the first breaking one is returned.
    fn take_hits(&mut self, system: &mut System, hits: &mut Vec<WatchHit>) -> Option<Stop> {
        let mut stop = None;
        for hit in hits.drain(..) {
            let Some(watch) = self.watches.iter_mut().find(|w| w.id == hit.id) else { continue };
            stop = stop.or(weigh_hit(watch, &self.rules, &mut self.events, system, hit));
        }
        stop
    }

    /// [`Debugger::step_one`] with traces armed: each sees the instruction
    /// before it runs, the accesses it logs, and where execution went.
    fn step_traced(&mut self, system: &mut System) -> Result<Option<Stop>, EeError> {
        let pc = system.ee.pc();
        let key = code_key(system, pc);
        for (_, trace) in self.traces.values_mut() {
            trace.before(pc, key);
        }
        let observe =
            !self.watches.is_empty() || self.traces.values().any(|(_, t)| t.watches_accesses());
        if !observe && !self.traces.values().any(|(_, t)| t.follows_flow()) {
            // Only which instructions run: seen before each.
            return system.step().map(|()| None);
        }
        let word = system.ee.debug_read32(&mut system.bus, pc);
        let mut hits = std::mem::take(&mut self.hits);
        let result = if observe {
            let inner = WatchObserver { watches: &self.watches, pc, hits: &mut hits };
            let traces =
                self.traces.values_mut().map(|(_, t)| t).filter(|t| t.watches_accesses()).collect();
            let fetch = system.ee.physical_address(pc);
            let mut observer = TraceObserver { traces, pc, fetch, inner };
            system.step_observed(&mut observer)
        } else {
            system.step()
        };
        let stop = self.take_hits(system, &mut hits);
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
        let mut reason = Stop::from(StopReason::Step);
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
                    reason = StopReason::Error(e).into();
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
        match spec.cpu {
            Processor::Ee => {
                self.by_address.entry(code_key(system, spec.address)).or_default().push(id);
            }
            Processor::Iop => {
                self.iop_by_address.entry(iop_physical(spec.address)).or_default().push(id);
            }
        }
        self.breakpoints.insert(id, Breakpoint { id, owner, spec, hits: 0, enabled: true });
        self.iop_dirty |= spec.cpu == Processor::Iop;
        id
    }

    /// Sets a watchpoint for `owner`.
    pub fn set_watchpoint(
        &mut self,
        system: &System,
        owner: ClientId,
        spec: WatchSpec,
    ) -> Result<PointId, DebugError> {
        if matches!(spec.space, AddressSpace::IopRam | AddressSpace::IopBus) {
            let range =
                iop_range(spec.space, spec.offset, spec.len).ok_or(DebugError::NotWatchable)?;
            let id = self.next_id();
            self.iop_watches.push(Watchpoint {
                id,
                owner,
                spec,
                bus_range: range,
                cpu: Processor::Iop,
                hits: 0,
                enabled: true,
            });
            self.iop_dirty = true;
            return Ok(id);
        }
        let bus_range = space::bus_range(system, spec.space, spec.offset, spec.len)
            .ok_or(DebugError::NotWatchable)?;
        let id = self.next_id();
        self.watches.push(Watchpoint {
            id,
            owner,
            spec,
            bus_range,
            cpu: Processor::Ee,
            hits: 0,
            enabled: true,
        });
        Ok(id)
    }

    /// Gives a breakpoint or watchpoint a condition and a log message (the
    /// default [`Rule`] takes them away). The rule is made for the point's
    /// processor and kind.
    pub fn set_rule(&mut self, id: PointId, rule: Rule) -> Result<(), DebugError> {
        if !self.breakpoints.contains_key(&id) && !self.watchpoints().any(|w| w.id == id) {
            return Err(DebugError::NoSuchPoint(id));
        }
        if rule == Rule::default() {
            self.rules.remove(&id);
        } else {
            self.rules.insert(id, rule);
        }
        Ok(())
    }

    /// A breakpoint's or watchpoint's rule, if it has one.
    pub fn rule(&self, id: PointId) -> Option<&Rule> {
        self.rules.get(&id)
    }

    /// Removes a breakpoint or watchpoint.
    pub fn remove(&mut self, system: &System, id: PointId) -> Result<(), DebugError> {
        self.rules.remove(&id);
        if let Some(breakpoint) = self.breakpoints.remove(&id) {
            let (index, key) = match breakpoint.spec.cpu {
                Processor::Ee => (&mut self.by_address, code_key(system, breakpoint.spec.address)),
                Processor::Iop => {
                    self.iop_dirty = true;
                    (&mut self.iop_by_address, iop_physical(breakpoint.spec.address))
                }
            };
            if let Some(ids) = index.get_mut(&key) {
                ids.retain(|&other| other != id);
                if ids.is_empty() {
                    index.remove(&key);
                }
            }
            return Ok(());
        }
        let before = self.watches.len() + self.iop_watches.len();
        self.watches.retain(|w| w.id != id);
        self.iop_watches.retain(|w| w.id != id);
        if self.watches.len() + self.iop_watches.len() == before {
            return Err(DebugError::NoSuchPoint(id));
        }
        self.iop_dirty = true;
        Ok(())
    }

    /// Enables or disables a breakpoint or watchpoint. Disabled points
    /// still keep execution interpreted; remove them for full speed.
    pub fn set_enabled(&mut self, id: PointId, enabled: bool) -> Result<(), DebugError> {
        if let Some(breakpoint) = self.breakpoints.get_mut(&id) {
            breakpoint.enabled = enabled;
            self.iop_dirty |= breakpoint.spec.cpu == Processor::Iop;
        } else if let Some(watch) = self.iop_watches.iter_mut().find(|w| w.id == id) {
            watch.enabled = enabled;
            self.iop_dirty = true;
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
            .chain(self.watches.iter().chain(&self.iop_watches).map(|w| (w.id, w.owner)))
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

    /// Every watchpoint: the EE's, then the IOP's, each in the order they
    /// were set.
    pub fn watchpoints(&self) -> impl Iterator<Item = &Watchpoint> {
        self.watches.iter().chain(&self.iop_watches)
    }
}

/// An IOP range of `space` as IOP physical addresses.
fn iop_range(space: AddressSpace, offset: u64, len: u64) -> Option<std::ops::Range<u32>> {
    const IOP_RAM: u64 = 2 << 20;
    let end = offset.checked_add(len)?;
    match space {
        AddressSpace::IopRam if len > 0 && end <= IOP_RAM => Some(offset as u32..end as u32),
        AddressSpace::IopBus if len > 0 && end <= 1 << 32 => {
            let start = iop_physical(offset as u32);
            let last = iop_physical((end - 1) as u32);
            (u64::from(last) + 1 - u64::from(start) == len).then_some(start..last + 1)
        }
        _ => None,
    }
}
