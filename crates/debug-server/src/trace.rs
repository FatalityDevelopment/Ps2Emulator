//! The Trace and Os services: traces armed in the debugger and kept here
//! once stopped, and the guest kernels' threads, modules and stacks.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, PoisonError, atomic::Ordering};
use std::time::Duration;

use ps2_analysis::{Cpu, address, stack};
use ps2_debug::{
    AccessRange, AddressSpace, ClientId, Record, Trace, TraceId, TraceSpec,
    os::{self, ThreadStatus},
    space,
};
use ps2_system::System;
use tonic::{Request, Response, Status};

use crate::{
    analysis::Built,
    host::Shared,
    proto::{self, Empty, os_server::Os, trace_server::Trace as TraceService},
    service::Service,
};

/// Records one page returns, by default and at most.
const DEFAULT_RECORDS: u32 = 1000;
const MAX_RECORDS: u32 = 100_000;
/// Traces kept once stopped, at most.
const MAX_KEPT: usize = 16;

type Reply<T> = Result<Response<T>, Status>;

/// A stopped trace.
struct Kept {
    trace: Arc<Trace>,
    start_field: u64,
    end_field: u64,
}

/// Traces: the fields running ones started in, and stopped ones.
#[derive(Default)]
pub(crate) struct TraceState {
    running: Mutex<BTreeMap<u32, u64>>,
    kept: Mutex<BTreeMap<u32, Kept>>,
}

impl TraceState {
    /// Notes a trace armed in the debugger in field `field`.
    pub(crate) fn started(&self, id: u32, field: u64) {
        lock(&self.running).insert(id, field);
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

fn info(
    id: u32,
    trace: &Trace,
    running: bool,
    start_field: u64,
    end_field: u64,
) -> proto::TraceInfo {
    proto::TraceInfo {
        id,
        running,
        instructions: trace.instructions(),
        records: trace.records().len() as u64,
        dropped: trace.dropped(),
        covered: trace.coverage().count() as u64,
        start_field,
        end_field,
    }
}

pub(crate) fn kept(shared: &Shared, id: u32) -> Result<Arc<Trace>, Status> {
    let kept = lock(&shared.traces.kept);
    match kept.get(&id) {
        Some(k) => Ok(Arc::clone(&k.trace)),
        None if lock(&shared.traces.running).contains_key(&id) => {
            Err(Status::failed_precondition(format!("trace {id} is running: stop it first")))
        }
        None => Err(Status::not_found(format!("no trace {id}"))),
    }
}

fn record_to_wire(trace: &Trace, record: &Record) -> proto::TraceRecord {
    use proto::trace_record::Kind;
    let kind = match *record {
        Record::Call { from, to, sp, args, indirect } => {
            Kind::Call(proto::CallRecord { from, to, sp, args: args.to_vec(), indirect })
        }
        Record::Return { from, to } => Kind::Return(proto::ReturnRecord { from, to }),
        Record::Branch { from, to, indirect } => {
            Kind::Branch(proto::BranchRecord { from, to, indirect })
        }
        Record::Instruction { pc } => Kind::Instruction(pc),
        Record::Access { pc, address, size, write, value } => Kind::Access(proto::AccessRecord {
            pc,
            address,
            size: u32::from(size),
            write,
            value: Some(proto::U128 { lo: value as u64, hi: (value >> 64) as u64 }),
            iop: false,
            module: String::new(),
            module_offset: 0,
        }),
        Record::IopAccess { pc, address, size, write, value, .. } => {
            let (module, module_offset) = trace
                .module_of(record)
                .map_or((String::new(), 0), |(m, offset)| (m.name.clone(), offset));
            Kind::Access(proto::AccessRecord {
                pc,
                address,
                size: u32::from(size),
                write,
                value: Some(proto::U128 { lo: u64::from(value), hi: 0 }),
                iop: true,
                module,
                module_offset,
            })
        }
    };
    proto::TraceRecord { kind: Some(kind) }
}

/// Stops a running trace and keeps it; its indirect calls and jumps go
/// into the index's references.
pub(crate) async fn stop(service: &Service, id: u32) -> Result<proto::TraceInfo, Status> {
    let Some(start_field) = lock(&service.shared.traces.running).get(&id).copied() else {
        let kept = lock(&service.shared.traces.kept);
        return match kept.get(&id) {
            Some(k) => Ok(info(id, &k.trace, false, k.start_field, k.end_field)),
            None => Err(Status::not_found(format!("no trace {id}"))),
        };
    };
    let trace = service
        .host
        .call(move |system, debugger| debugger.stop_trace(system, TraceId(id)))
        .await?
        .ok_or_else(|| Status::not_found(format!("trace {id} has gone (its client left)")))?;
    let end_field = service.shared.fields.load(Ordering::Relaxed).max(start_field + 1);
    service.shared.analysis.observe(trace.records().iter().filter_map(|r| match *r {
        Record::Call { from, to, indirect: true, .. }
        | Record::Branch { from, to, indirect: true } => Some((from, to)),
        _ => None,
    }));
    let reply = info(id, &trace, false, start_field, end_field);
    let mut kept = lock(&service.shared.traces.kept);
    while kept.len() >= MAX_KEPT {
        kept.pop_first();
    }
    kept.insert(id, Kept { trace: Arc::new(trace), start_field, end_field });
    drop(kept);
    // Kept before it stops being running: a status in between finds it.
    lock(&service.shared.traces.running).remove(&id);
    Ok(reply)
}

/// `[address, address + length)` (EE, any alias) as physical bus addresses.
fn physical(
    system: &ps2_system::System,
    filter: &proto::AccessFilter,
) -> Result<AccessRange, Status> {
    let start = system.ee.physical_address(filter.address).ok_or_else(|| {
        Status::invalid_argument("the scratchpad is inside the EE: its accesses are not seen")
    })?;
    let length = filter.length.max(1);
    Ok(AccessRange {
        range: start..start.saturating_add(length),
        reads: filter.reads,
        writes: filter.writes || !filter.reads,
    })
}

/// `[address, address + length)` (IOP, any KSEG alias) as IOP physical
/// addresses.
pub(crate) fn iop_physical(filter: &proto::AccessFilter) -> AccessRange {
    let start = filter.address & 0x1fff_ffff;
    AccessRange {
        range: start..start.saturating_add(filter.length.max(1)),
        reads: filter.reads,
        writes: filter.writes || !filter.reads,
    }
}

#[tonic::async_trait]
impl TraceService for Service {
    async fn start(&self, request: Request<proto::StartTraceRequest>) -> Reply<proto::TraceInfo> {
        let r = request.into_inner();
        let fields = r.fields;
        let started = self
            .host
            .call(move |system, debugger| {
                let accesses = r
                    .accesses
                    .iter()
                    .map(|f| physical(system, f))
                    .collect::<Result<Vec<_>, _>>()?;
                let iop_accesses = r.iop_accesses.iter().map(iop_physical).collect();
                let spec = TraceSpec {
                    coverage: r.coverage,
                    calls: r.calls,
                    branches: r.branches,
                    instructions: r.instructions,
                    accesses,
                    iop_accesses,
                    limit: r.limit as usize,
                    ..TraceSpec::default()
                };
                Ok::<_, Status>(debugger.start_trace(spec, ClientId(r.client)).0)
            })
            .await??;
        let start_field = self.shared.fields.load(Ordering::Relaxed);
        lock(&self.shared.traces.running).insert(started, start_field);
        if fields > 0 {
            let service = self.clone();
            tokio::spawn(async move {
                let until = start_field + u64::from(fields);
                while service.shared.fields.load(Ordering::Relaxed) < until {
                    if !lock(&service.shared.traces.running).contains_key(&started) {
                        return;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                let _ = stop(&service, started).await;
            });
        }
        let empty = Trace::new(TraceSpec::default());
        Ok(Response::new(info(started, &empty, true, start_field, 0)))
    }

    async fn stop(&self, request: Request<proto::TraceRef>) -> Reply<proto::TraceInfo> {
        Ok(Response::new(stop(self, request.into_inner().id).await?))
    }

    async fn status(&self, request: Request<proto::TraceRef>) -> Reply<proto::TraceInfo> {
        let id = request.into_inner().id;
        let running = lock(&self.shared.traces.running).get(&id).copied();
        if let Some(start_field) = running {
            let now = self
                .host
                .call(move |_, debugger| {
                    debugger.trace(TraceId(id)).map(|t| info(id, t, true, start_field, 0))
                })
                .await?;
            // Not in the debugger any more: it has just stopped, and is kept.
            if let Some(now) = now {
                return Ok(Response::new(now));
            }
        }
        let kept = lock(&self.shared.traces.kept);
        let k = kept.get(&id).ok_or_else(|| Status::not_found(format!("no trace {id}")))?;
        Ok(Response::new(info(id, &k.trace, false, k.start_field, k.end_field)))
    }

    async fn list(&self, _: Request<Empty>) -> Reply<proto::TraceList> {
        let running: Vec<(u32, u64)> =
            lock(&self.shared.traces.running).iter().map(|(&id, &f)| (id, f)).collect();
        let mut traces = self
            .host
            .call(move |_, debugger| {
                running
                    .iter()
                    .filter_map(|&(id, f)| {
                        debugger.trace(TraceId(id)).map(|t| info(id, t, true, f, 0))
                    })
                    .collect::<Vec<_>>()
            })
            .await?;
        traces.extend(
            lock(&self.shared.traces.kept)
                .iter()
                .map(|(&id, k)| info(id, &k.trace, false, k.start_field, k.end_field)),
        );
        Ok(Response::new(proto::TraceList { traces }))
    }

    async fn records(
        &self,
        request: Request<proto::TraceRecordsRequest>,
    ) -> Reply<proto::TraceRecordsPage> {
        let r = request.into_inner();
        let trace = kept(&self.shared, r.id)?;
        let limit = if r.limit == 0 { DEFAULT_RECORDS } else { r.limit.min(MAX_RECORDS) };
        let records = trace
            .records()
            .iter()
            .skip(r.from as usize)
            .take(limit as usize)
            .map(|record| record_to_wire(&trace, record))
            .collect();
        Ok(Response::new(proto::TraceRecordsPage { records, total: trace.records().len() as u64 }))
    }

    async fn coverage(
        &self,
        request: Request<proto::CoverageRequest>,
    ) -> Reply<proto::CoverageReply> {
        let r = request.into_inner();
        let trace = kept(&self.shared, r.id)?;
        let without = r.without.map(|w| kept(&self.shared, w)).transpose()?;
        let index = self.shared.analysis.ee_index();
        let reply = tokio::task::spawn_blocking(move || {
            let coverage = trace.coverage();
            let other = without.as_ref().map(|w| w.coverage());
            let ranges = coverage.ranges(other);
            let instructions = ranges.iter().map(|&(_, len)| u64::from(len / 4)).sum();
            let ran = |a: u32| coverage.contains(a) && !other.is_some_and(|o| o.contains(a));
            let functions = index
                .iter()
                .flat_map(|built| built.index.functions())
                .map(|f| f.start)
                .filter(|&start| ran(start))
                .collect();
            proto::CoverageReply {
                ranges: ranges
                    .into_iter()
                    .map(|(start, length)| proto::CoverageRange { start, length })
                    .collect(),
                instructions,
                functions,
            }
        })
        .await
        .map_err(|e| Status::internal(format!("worker: {e}")))?;
        Ok(Response::new(reply))
    }

    async fn call_graph(&self, request: Request<proto::TraceRef>) -> Reply<proto::CallGraphReply> {
        let trace = kept(&self.shared, request.into_inner().id)?;
        let index = self.shared.analysis.ee_index();
        let function = |a: u32| {
            let at = address::normalize(a, false);
            index.as_ref().and_then(|b| b.index.function_at(at)).map_or(at, |f| f.start)
        };
        let mut counts: HashMap<(u32, u32), u32> = HashMap::new();
        for record in trace.records() {
            if let Record::Call { from, to, .. } = *record {
                *counts.entry((function(from), address::normalize(to, false))).or_default() += 1;
            }
        }
        let symbols = self.shared.analysis.symbols();
        let name = |a: u32| symbols.at(a).map(|s| s.name.clone()).unwrap_or_default();
        let mut edges: Vec<proto::CallEdge> = counts
            .into_iter()
            .map(|((caller, callee), count)| proto::CallEdge {
                caller,
                callee,
                count,
                caller_name: name(caller),
                callee_name: name(callee),
            })
            .collect();
        edges.sort_by(|a, b| {
            b.count.cmp(&a.count).then(a.caller.cmp(&b.caller)).then(a.callee.cmp(&b.callee))
        });
        Ok(Response::new(proto::CallGraphReply { edges }))
    }

    async fn drop(&self, request: Request<proto::TraceRef>) -> Reply<Empty> {
        let id = request.into_inner().id;
        if lock(&self.shared.traces.running).contains_key(&id) {
            stop(self, id).await?;
        }
        match lock(&self.shared.traces.kept).remove(&id) {
            Some(_) => Ok(Response::new(Empty {})),
            None => Err(Status::not_found(format!("no trace {id}"))),
        }
    }
}

/// The calls a thread is in, innermost first: `thread` is an id from the
/// CPU's thread list, or none for the CPU as it is now. Function starts
/// come from the CPU's code index, when one is built.
pub(crate) fn walk_stack(
    system: &mut System,
    cpu: Cpu,
    thread: Option<u32>,
    index: Option<&Built>,
) -> Result<Vec<stack::Frame>, Status> {
    let iop = cpu == Cpu::Iop;
    let (pc, ra, sp, entry) = match thread {
        None if iop => (system.iop.pc(), system.iop.gpr(31), system.iop.gpr(29), None),
        None => (system.ee.pc(), system.ee.gpr(31) as u32, system.ee.gpr(29) as u32, None),
        Some(id) => {
            let threads = if iop { os::iop_threads(system) } else { os::ee_threads(system) };
            let t = threads.iter().find(|t| t.id == id).ok_or_else(|| {
                Status::not_found(format!("no {} thread {id}", if iop { "IOP" } else { "EE" }))
            })?;
            (t.pc, t.ra, t.sp, Some(t.entry))
        }
    };
    // Function starts in the same segment as the address asked about.
    let function_start = |a: u32| {
        let at = address::normalize(a, iop);
        let f = index?.index.function_at(at)?;
        Some(a.wrapping_sub(at - f.start))
    };
    // IOP code addresses its 2 MiB of RAM through kseg0 and kseg1 too.
    let (space, mask) =
        if iop { (AddressSpace::IopRam, 0x001f_ffff) } else { (AddressSpace::EeVirtual, u32::MAX) };
    let mut read = |a: u32| {
        let mut word = [0; 4];
        space::read(system, space, u64::from(a & mask), &mut word).ok()?;
        Some(u32::from_le_bytes(word))
    };
    Ok(stack::walk(pc, ra, sp, entry, &function_start, &mut read))
}

fn state_to_wire(status: ThreadStatus) -> proto::ThreadState {
    match status {
        ThreadStatus::Running => proto::ThreadState::ThreadRunning,
        ThreadStatus::Ready => proto::ThreadState::ThreadReady,
        ThreadStatus::Waiting => proto::ThreadState::ThreadWaiting,
        ThreadStatus::Suspended => proto::ThreadState::ThreadSuspended,
        ThreadStatus::WaitingSuspended => proto::ThreadState::ThreadWaitingSuspended,
        ThreadStatus::Dormant => proto::ThreadState::ThreadDormant,
        ThreadStatus::Other(_) => proto::ThreadState::ThreadOther,
    }
}

fn thread_to_wire(t: &os::Thread) -> proto::ThreadInfo {
    proto::ThreadInfo {
        id: t.id,
        state: state_to_wire(t.status).into(),
        pc: t.pc,
        sp: t.sp,
        ra: t.ra,
        entry: t.entry,
        priority: t.priority,
        wait_kind: t.wait_kind,
        wait_id: t.wait_id,
        stack: t.stack,
        stack_size: t.stack_size,
    }
}

#[tonic::async_trait]
impl Os for Service {
    async fn ee_threads(&self, _: Request<Empty>) -> Reply<proto::ThreadList> {
        let threads = self.host.call(|system, _| os::ee_threads(system)).await?;
        Ok(Response::new(proto::ThreadList {
            threads: threads.iter().map(thread_to_wire).collect(),
        }))
    }

    async fn iop_threads(&self, _: Request<Empty>) -> Reply<proto::ThreadList> {
        let threads = self.host.call(|system, _| os::iop_threads(system)).await?;
        Ok(Response::new(proto::ThreadList {
            threads: threads.iter().map(thread_to_wire).collect(),
        }))
    }

    async fn iop_modules(&self, _: Request<Empty>) -> Reply<proto::ModuleList> {
        let modules = self.host.call(|system, _| os::iop_modules(system)).await?;
        let modules = modules
            .into_iter()
            .map(|m| proto::ModuleInfo {
                name: m.name,
                version: u32::from(m.version),
                entry: m.entry,
                gp: m.gp,
                text: m.text,
                text_size: m.text_size,
                data_size: m.data_size,
                bss_size: m.bss_size,
            })
            .collect();
        Ok(Response::new(proto::ModuleList { modules }))
    }

    async fn stack_walk(
        &self,
        request: Request<proto::StackWalkRequest>,
    ) -> Reply<proto::StackWalkReply> {
        let thread = request.into_inner().thread;
        let index = self.shared.analysis.ee_index();
        let frames = self
            .host
            .call(move |system, _| walk_stack(system, Cpu::Ee, thread, index.as_deref()))
            .await??;
        let symbols = self.shared.analysis.symbols();
        let frames = frames
            .into_iter()
            .map(|f| proto::StackFrame {
                pc: f.pc,
                sp: f.sp,
                entry: f.entry,
                stack_size: f.stack_size,
                function: f
                    .entry
                    .and_then(|e| symbols.at(e))
                    .map(|s| s.name.clone())
                    .unwrap_or_default(),
            })
            .collect();
        Ok(Response::new(proto::StackWalkReply { frames }))
    }
}
