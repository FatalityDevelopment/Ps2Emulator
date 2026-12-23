//! CDP's Trace service. Access traces ("every instruction that touches the
//! CDVD S-command registers"): the EE's loads and stores to ranges of its
//! space, and the IOP's to device registers in ranges of its space.
//! Execution traces: which of the EE's instructions run, and how often,
//! which can be read while they record.
//!
//! Traces are the engine's, shared with `ps2debug`'s Trace service (its
//! List shows them too). An execution trace or an EE range makes the EE run an instruction at a
//! time while the trace runs; IOP ranges are recorded by the bus at full
//! speed. Records are read once the trace is stopped.

use std::sync::atomic::Ordering;

use ps2_debug::{AccessRange, ClientId, Record, Trace as EngineTrace, TraceId, TraceSpec};
use tonic::{Request, Response, Status};

use super::{
    Cdp, Reply, Streamed,
    describe::{EE, IOP},
    modules::module_id,
};
use crate::{
    cdp_proto::{
        self as cdp, AccessRecord, Address, CoverageEntry, CoverageReply, CoverageRequest,
        StartTraceReply, StartTraceRequest, StopTraceReply, StopTraceRequest, TraceKind,
        TraceRecordsRequest, Value, trace_server::Trace,
    },
    trace,
};

/// Records one `Records` call streams when it names no limit.
const DEFAULT_RECORDS: u64 = 100_000;

/// Which CPU's accesses a range of a space selects, and the range in the
/// addresses the engine records: EE physical for "ee" (any KSEG alias) and
/// "ee-ram", IOP physical for "iop".
fn access_range(range: &cdp::AddressRange) -> Result<(&'static str, AccessRange), Status> {
    let length = u32::try_from(range.length.max(1))
        .map_err(|_| Status::invalid_argument("a traced range is at most 4 GiB"))?;
    let start = u32::try_from(range.address)
        .map_err(|_| Status::invalid_argument("a traced range starts below 4 GiB"))?;
    let (cpu, start) = match range.space.as_str() {
        "ee" => (EE, start & 0x1fff_ffff),
        "ee-ram" => (EE, start),
        "iop" => (IOP, start & 0x1fff_ffff),
        "iop-ram" => {
            return Err(Status::invalid_argument(
                "IOP traces record device registers only: give a range of the \"iop\" space",
            ));
        }
        other => {
            return Err(Status::invalid_argument(format!(
                "accesses to \"{other}\" cannot be traced: use \"ee\", \"ee-ram\" or \"iop\""
            )));
        }
    };
    Ok((cpu, AccessRange { range: start..start.saturating_add(length), reads: true, writes: true }))
}

/// What an access trace records.
fn accesses(r: &StartTraceRequest) -> Result<TraceSpec, Status> {
    if r.ranges.is_empty() {
        return Err(Status::invalid_argument("an access trace needs ranges"));
    }
    let mut spec =
        TraceSpec { limit: usize::try_from(r.limit).unwrap_or(usize::MAX), ..TraceSpec::default() };
    for range in &r.ranges {
        let (cpu, range) = access_range(range)?;
        if !r.cpus.is_empty() && !r.cpus.iter().any(|c| c == cpu) {
            continue;
        }
        if cpu == IOP { &mut spec.iop_accesses } else { &mut spec.accesses }.push(range);
    }
    if spec.accesses.is_empty() && spec.iop_accesses.is_empty() {
        return Err(Status::invalid_argument("no range is on the CPUs asked for"));
    }
    Ok(spec)
}

/// What an execution trace of the EE records, in `ranges` of its code.
fn execution(ranges: &[cdp::AddressRange], limit: u64) -> Result<TraceSpec, Status> {
    let code = ranges.iter().map(|range| match range.space.as_str() {
        "" | "ee" | "ee-ram" => {
            let ee = cdp::AddressRange { space: "ee".into(), ..range.clone() };
            access_range(&ee).map(|(_, r)| r.range)
        }
        other => Err(Status::invalid_argument(format!(
            "code in \"{other}\" cannot be traced: use \"ee\" or \"ee-ram\""
        ))),
    });
    Ok(TraceSpec {
        counts: true,
        instructions: true,
        code: code.collect::<Result<_, _>>()?,
        limit: usize::try_from(limit).unwrap_or(usize::MAX),
        ..TraceSpec::default()
    })
}

/// A record as CDP sends it; `None` for records of other trace kinds.
fn record_to_wire(trace: &EngineTrace, index: u64, record: &Record) -> Option<cdp::TraceRecord> {
    if let Record::Instruction { pc } = *record {
        return Some(cdp::TraceRecord {
            index,
            cpu: EE.into(),
            pc: pc.into(),
            ..Default::default()
        });
    }
    let (cpu, pc, address, size, write, value) = match *record {
        Record::Access { pc, address, size, write, value } => (EE, pc, address, size, write, value),
        Record::IopAccess { pc, address, size, write, value, .. } => {
            (IOP, pc, address, size, write, u128::from(value))
        }
        _ => return None,
    };
    let (module, module_offset) = trace
        .module_of(record)
        .map_or((String::new(), 0), |(m, offset)| (module_id(&m.name, m.text), offset.into()));
    Some(cdp::TraceRecord {
        index,
        frame: 0,
        cpu: cpu.into(),
        pc: pc.into(),
        access: Some(AccessRecord {
            address: Some(Address { space: cpu.into(), address: address.into() }),
            length: size.into(),
            write,
            value: Some(Value {
                bytes: value.to_le_bytes()[..usize::from(size)].to_vec(),
                u64: Some(value as u64),
            }),
        }),
        module,
        module_offset,
    })
}

fn trace_id(id: &str) -> Result<u32, Status> {
    id.parse().map_err(|_| Status::not_found(format!("no trace \"{id}\"")))
}

#[tonic::async_trait]
impl Trace for Cdp {
    async fn start(&self, request: Request<StartTraceRequest>) -> Reply<StartTraceReply> {
        let r = request.into_inner();
        let spec = match r.kind() {
            TraceKind::Access => accesses(&r)?,
            TraceKind::Execution | TraceKind::Unspecified => {
                if !r.cpus.is_empty() && !r.cpus.iter().any(|c| c == EE) {
                    return Err(Status::unimplemented("execution traces are of the EE's code"));
                }
                execution(&r.ranges, r.limit)?
            }
        };
        let id =
            self.0.host.call(move |_, debugger| debugger.start_trace(spec, ClientId(0)).0).await?;
        self.0.shared.traces.started(id, self.0.shared.fields.load(Ordering::Relaxed));
        Ok(Response::new(StartTraceReply { id: id.to_string() }))
    }

    async fn stop(&self, request: Request<StopTraceRequest>) -> Reply<StopTraceReply> {
        let info = trace::stop(&self.0, trace_id(&request.into_inner().id)?).await?;
        Ok(Response::new(StopTraceReply { records: info.records }))
    }

    type RecordsStream = Streamed<cdp::TraceRecord>;

    async fn records(&self, request: Request<TraceRecordsRequest>) -> Reply<Self::RecordsStream> {
        let r = request.into_inner();
        let trace = trace::kept(&self.0.shared, trace_id(&r.id)?)?;
        let limit = if r.limit == 0 { DEFAULT_RECORDS } else { r.limit };
        let records: Vec<_> = (r.offset..)
            .zip(trace.records().iter().skip(usize::try_from(r.offset).unwrap_or(usize::MAX)))
            .take(usize::try_from(limit).unwrap_or(usize::MAX))
            .filter_map(|(index, record)| record_to_wire(&trace, index, record))
            .map(Ok)
            .collect();
        Ok(Response::new(Box::pin(tokio_stream::iter(records))))
    }

    /// The counts so far of a trace that is recording, or all of a stopped
    /// one's.
    async fn coverage(&self, request: Request<CoverageRequest>) -> Reply<CoverageReply> {
        let id = trace_id(&request.into_inner().id)?;
        let running =
            self.0.host.call(move |_, d| d.trace(TraceId(id)).map(|t| t.counts().clone())).await?;
        let counts = match running {
            Some(counts) => counts,
            None => trace::kept(&self.0.shared, id)?.counts().clone(),
        };
        let entries = counts.iter().map(|(address, count)| CoverageEntry {
            cpu: EE.into(),
            address: address.into(),
            count,
        });
        Ok(Response::new(CoverageReply { entries: entries.collect() }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges_choose_the_cpu_and_physical_addresses() {
        let range = |space: &str, address: u64| cdp::AddressRange {
            space: space.into(),
            address,
            length: 3,
        };
        let (cpu, r) = access_range(&range("iop", 0xbf40_2016)).unwrap();
        assert_eq!((cpu, r.range), (IOP, 0x1f40_2016..0x1f40_2019));
        let (cpu, r) = access_range(&range("ee", 0xb000_8000)).unwrap();
        assert_eq!((cpu, r.range), (EE, 0x1000_8000..0x1000_8003));
        assert!(access_range(&range("iop-ram", 0)).is_err(), "IOP RAM is not traced");
        assert!(access_range(&range("gs-vram", 0)).is_err());
    }

    #[test]
    fn records_carry_their_cpu_and_value_bytes() {
        let iop = Record::IopAccess {
            pc: 0x100c,
            address: 0x1f40_2016,
            size: 1,
            write: true,
            value: 3,
            code: 0,
            module: None,
        };
        let trace = EngineTrace::new(TraceSpec::default());
        let wire = record_to_wire(&trace, 7, &iop).unwrap();
        assert_eq!((wire.module.as_str(), wire.module_offset), ("", 0), "outside every module");
        let access = wire.access.unwrap();
        assert_eq!((wire.index, wire.cpu.as_str(), wire.pc), (7, IOP, 0x100c));
        assert_eq!(access.address.unwrap().address, 0x1f40_2016);
        assert_eq!((access.length, access.write, access.value.unwrap().bytes), (1, true, vec![3]));
        let ran = record_to_wire(&trace, 0, &Record::Instruction { pc: 0x100 }).unwrap();
        assert_eq!((ran.pc, ran.access), (0x100, None));
        assert!(record_to_wire(&trace, 0, &Record::Return { from: 0, to: 4 }).is_none());
    }
}
