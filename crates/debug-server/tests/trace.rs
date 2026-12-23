//! The Trace and Os services (and CDP's Threads) over a real socket, on the test program (a
//! loop counting `t0` up).

mod common;

use std::time::Duration;

use common::{Emulator, MAIN};
use ps2_debug_server::cdp_proto::{self as cdp, threads_client::ThreadsClient};
use ps2_debug_server::proto::{
    self, Empty, os_client::OsClient, trace_client::TraceClient, trace_record::Kind,
};
use tonic::Code;

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap()
}

#[test]
fn traces_record_the_loop_and_stop_by_themselves() {
    let emulator = Emulator::start(false);
    runtime().block_on(async {
        let channel =
            tonic::transport::Endpoint::new(emulator.url()).unwrap().connect().await.unwrap();
        let mut trace = TraceClient::new(channel.clone());

        let start = proto::StartTraceRequest {
            client: 1,
            coverage: true,
            branches: true,
            limit: 4,
            ..Default::default()
        };
        let started = trace.start(start).await.unwrap().into_inner();
        assert!(started.running);
        let early =
            trace.records(proto::TraceRecordsRequest { id: started.id, ..Default::default() });
        assert_eq!(early.await.unwrap_err().code(), Code::FailedPrecondition);
        tokio::time::sleep(Duration::from_millis(100)).await;
        let stopped = trace.stop(proto::TraceRef { id: started.id }).await.unwrap().into_inner();
        assert!(!stopped.running && stopped.instructions > 100 && stopped.dropped > 0);
        assert_eq!((stopped.records, stopped.covered), (4, 3));

        let page = proto::TraceRecordsRequest { id: started.id, ..Default::default() };
        let records = trace.records(page).await.unwrap().into_inner().records;
        let branch = proto::BranchRecord { from: MAIN + 4, to: MAIN, indirect: false };
        for record in &records {
            assert_eq!(record.kind, Some(Kind::Branch(branch)));
        }
        let coverage = proto::CoverageRequest { id: started.id, without: None };
        let coverage = trace.coverage(coverage).await.unwrap().into_inner();
        let range = proto::CoverageRange { start: MAIN & 0x1fff_ffff, length: 12 };
        assert_eq!((coverage.ranges, coverage.instructions), (vec![range], 3));
        assert!(
            trace
                .call_graph(proto::TraceRef { id: started.id })
                .await
                .unwrap()
                .into_inner()
                .edges
                .is_empty()
        );

        // A trace for a field stops by itself (interpreted, a field can take
        // seconds in a debug build).
        let short =
            proto::StartTraceRequest { client: 1, coverage: true, fields: 1, ..Default::default() };
        let short = trace.start(short).await.unwrap().into_inner();
        let mut info = short;
        for _ in 0..3000 {
            info = trace.status(proto::TraceRef { id: short.id }).await.unwrap().into_inner();
            if !info.running {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(!info.running && info.end_field > info.start_field, "{info:?}");
        // Less what the first saw, the second saw nothing new.
        let diff = proto::CoverageRequest { id: short.id, without: Some(started.id) };
        assert!(trace.coverage(diff).await.unwrap().into_inner().ranges.is_empty());

        assert_eq!(trace.list(Empty {}).await.unwrap().into_inner().traces.len(), 2);
        trace.drop(proto::TraceRef { id: started.id }).await.unwrap();
        let gone = trace.status(proto::TraceRef { id: started.id }).await;
        assert_eq!(gone.unwrap_err().code(), Code::NotFound);
    });
}

#[test]
fn os_views_without_a_kernel_are_empty_and_the_stack_has_the_pc() {
    let emulator = Emulator::start(false);
    runtime().block_on(async {
        let mut os = OsClient::connect(emulator.url()).await.unwrap();
        assert!(os.ee_threads(Empty {}).await.unwrap().into_inner().threads.is_empty());
        assert!(os.iop_threads(Empty {}).await.unwrap().into_inner().threads.is_empty());
        assert!(os.iop_modules(Empty {}).await.unwrap().into_inner().modules.is_empty());
        let frames = os
            .stack_walk(proto::StackWalkRequest { thread: None })
            .await
            .unwrap()
            .into_inner()
            .frames;
        assert!(!frames.is_empty());
        assert!((MAIN..MAIN + 12).contains(&frames[0].pc), "{frames:?}");
        let missing = os.stack_walk(proto::StackWalkRequest { thread: Some(3) }).await;
        assert_eq!(missing.unwrap_err().code(), Code::NotFound);
    });
}

#[test]
fn cdp_threads_are_empty_without_a_kernel_and_stacks_start_at_the_pc() {
    let emulator = Emulator::start(false);
    runtime().block_on(async {
        let mut threads = ThreadsClient::connect(emulator.url()).await.unwrap();
        for cpu in ["ee", "iop"] {
            let listed = threads.list(cdp::ListThreadsRequest { cpu: cpu.into() }).await.unwrap();
            assert!(listed.into_inner().threads.is_empty(), "{cpu}: no kernel, no threads");
        }
        let request = |cpu: &str, thread: &str| cdp::CallStackRequest {
            cpu: cpu.into(),
            thread: thread.into(),
        };
        let frames = threads.call_stack(request("ee", "")).await.unwrap().into_inner().frames;
        assert!((MAIN..MAIN + 12).contains(&(frames[0].pc as u32)), "{frames:?}");
        let iop = threads.call_stack(request("iop", "")).await.unwrap().into_inner().frames;
        assert!(!iop.is_empty(), "the IOP as it is now has a frame");
        let missing = threads.call_stack(request("ee", "3")).await.unwrap_err();
        assert_eq!(missing.code(), Code::NotFound);
        let bad = threads.call_stack(request("ee", "main")).await.unwrap_err();
        assert_eq!(bad.code(), Code::InvalidArgument);
        let no_cpu = threads.list(cdp::ListThreadsRequest { cpu: "vu1".into() }).await.unwrap_err();
        assert_eq!(no_cpu.code(), Code::NotFound);
    });
}

#[test]
fn cdp_execution_traces_count_and_can_be_read_while_they_record() {
    use cdp::trace_client::TraceClient;
    let emulator = Emulator::start(false);
    runtime().block_on(async {
        let mut trace = TraceClient::connect(emulator.url()).await.unwrap();
        let start = |ranges: Vec<cdp::AddressRange>, cpus: Vec<String>| cdp::StartTraceRequest {
            kind: cdp::TraceKind::Execution.into(),
            cpus,
            ranges,
            limit: 5,
        };
        let id = trace.start(start(vec![], vec![])).await.unwrap().into_inner().id;
        let coverage = || cdp::CoverageRequest { id: id.clone() };
        let mut early = Vec::new();
        for _ in 0..500 {
            early = trace.coverage(coverage()).await.unwrap().into_inner().entries;
            if early.len() == 3 && early[0].count > 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let main = u64::from(MAIN & 0x1fff_ffff);
        let places: Vec<_> = early.iter().map(|e| (e.cpu.as_str(), e.address)).collect();
        assert_eq!(places, [("ee", main), ("ee", main + 4), ("ee", main + 8)]);
        let stopped = trace.stop(cdp::StopTraceRequest { id: id.clone() }).await.unwrap();
        assert_eq!(stopped.into_inner().records, 5);
        let all = trace.coverage(coverage()).await.unwrap().into_inner().entries;
        assert!(all[0].count >= early[0].count);

        // Only the ranges asked for, and only the EE.
        let only = cdp::AddressRange { space: "ee".into(), address: MAIN.into(), length: 4 };
        let id = trace.start(start(vec![only], vec![])).await.unwrap().into_inner().id;
        tokio::time::sleep(Duration::from_millis(50)).await;
        trace.stop(cdp::StopTraceRequest { id: id.clone() }).await.unwrap();
        let some = trace.coverage(cdp::CoverageRequest { id }).await.unwrap().into_inner().entries;
        assert_eq!(some.iter().map(|e| e.address).collect::<Vec<_>>(), [main]);
        let iop = trace.start(start(vec![], vec!["iop".into()])).await.unwrap_err();
        assert_eq!(iop.code(), Code::Unimplemented);
    });
}
