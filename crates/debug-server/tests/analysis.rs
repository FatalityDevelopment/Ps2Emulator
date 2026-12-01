//! The Symbols and Index services, and the annotations they give
//! disassembly, over a real socket.

mod common;

use common::{Emulator, MAIN};
use std::time::Duration;

use ps2_debug_server::cdp_proto::{self as cdp, code_client::CodeClient as CdpCodeClient};
use ps2_debug_server::proto::{
    self, AddressSpace, HintLevel, IndexRegion, RefKind, SymbolKind,
    breakpoints_client::BreakpointsClient, code_client::CodeClient, event,
    index_client::IndexClient, load_elf_request::File, memory_client::MemoryClient,
    session_client::SessionClient, symbols_client::SymbolsClient,
};
use tokio_stream::StreamExt;
use tonic::Code;

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap()
}

/// Where the test writes a call to the program's loop.
const CALLER: u32 = 0x0002_0000;

fn jal(target: u32) -> u32 {
    (0x03 << 26) | ((target >> 2) & 0x03ff_ffff)
}

#[test]
fn symbols_name_addresses_and_annotate_disassembly() {
    let emulator = Emulator::start(false);
    runtime().block_on(async {
        let mut symbols = SymbolsClient::connect(emulator.url()).await.unwrap();
        let mut code = CodeClient::connect(emulator.url()).await.unwrap();

        let main_loop = proto::SymbolInfo {
            address: MAIN,
            name: "main_loop".into(),
            size: 12,
            kind: SymbolKind::SymbolFunction.into(),
            source: String::new(),
        };
        let set = proto::SetSymbolsRequest {
            source: "labels".into(),
            replace: true,
            symbols: vec![main_loop],
        };
        assert_eq!(symbols.set(set).await.unwrap().into_inner().total, 1);
        let elf = proto::SetSymbolsRequest { source: "elf".into(), ..Default::default() };
        assert_eq!(symbols.set(elf).await.unwrap_err().code(), Code::InvalidArgument);

        let lookup = proto::LookupRequest {
            addresses: vec![0x0001_0004, 0x0001_0010],
            names: vec!["main_loop".into()],
        };
        let found = symbols.lookup(lookup).await.unwrap().into_inner();
        let hit = found.symbols[0].symbol.as_ref().unwrap();
        assert_eq!(
            (hit.address, hit.name.as_str(), found.symbols[0].offset),
            (0x0001_0000, "main_loop", 4)
        );
        assert!(found.symbols[1].symbol.is_none(), "past its size");
        assert_eq!(found.names[0].addresses, [0x0001_0000]);

        let request = proto::DisassembleRequest { address: MAIN, count: 2, ..Default::default() };
        let lines = code.disassemble(request).await.unwrap().into_inner().lines;
        assert_eq!(lines[0].label, "main_loop");
        assert_eq!(lines[1].target_label, "main_loop", "the branch back names its target");

        let page = symbols
            .list(proto::ListSymbolsRequest { contains: "LOOP".into(), ..Default::default() });
        assert_eq!(page.await.unwrap().into_inner().symbols.len(), 1);

        let remove = proto::RemoveSymbolsRequest { source: "labels".into(), addresses: vec![] };
        assert_eq!(
            symbols.remove(remove).await.unwrap().into_inner(),
            proto::SymbolCount { changed: 1, total: 0 }
        );

        let garbage = proto::LoadElfRequest { file: Some(File::Data(b"not an elf".to_vec())) };
        assert_eq!(symbols.load_elf(garbage).await.unwrap_err().code(), Code::InvalidArgument);
        let missing = proto::LoadElfRequest { file: Some(File::Path("no/such/file.elf".into())) };
        assert_eq!(symbols.load_elf(missing).await.unwrap_err().code(), Code::NotFound);
    });
}

#[test]
fn the_index_finds_references_and_functions() {
    let emulator = Emulator::start(false);
    runtime().block_on(async {
        let mut memory = MemoryClient::connect(emulator.url()).await.unwrap();
        let mut index = IndexClient::connect(emulator.url()).await.unwrap();
        let mut code = CodeClient::connect(emulator.url()).await.unwrap();

        let words: Vec<u8> = [jal(MAIN), 0].iter().flat_map(|w: &u32| w.to_le_bytes()).collect();
        let write = proto::WriteRequest {
            space: AddressSpace::EeRam.into(),
            offset: u64::from(CALLER),
            data: words,
        };
        memory.write(write).await.unwrap();

        let functions = proto::FunctionsRequest {
            region: IndexRegion::IndexEeRam.into(),
            ..Default::default()
        };
        assert_eq!(
            index.functions(functions).await.unwrap_err().code(),
            Code::FailedPrecondition,
            "not built yet"
        );

        let build = proto::BuildIndexRequest { region: IndexRegion::IndexEeRam.into(), wait: true };
        let info = index.build(build).await.unwrap().into_inner();
        assert!(info.ready && !info.building, "{info:?}");
        assert_eq!((info.base, info.size), (0, 32 << 20));

        // The loop's branch back and the call both refer to it.
        let refs = index.refs_to(proto::RefsToRequest { address: MAIN, ..Default::default() });
        let refs = refs.await.unwrap().into_inner();
        assert_eq!(refs.target, 0x0001_0000);
        let froms: Vec<_> = refs.refs.iter().map(|r| (r.from, r.kind)).collect();
        assert_eq!(
            froms,
            [(0x0001_0004, RefKind::RefJump as i32), (CALLER, RefKind::RefCall as i32)]
        );
        assert!(refs.refs[1].text.starts_with("jal"), "{}", refs.refs[1].text);
        let calls = proto::RefsToRequest {
            address: MAIN,
            kinds: vec![RefKind::RefCall.into()],
            ..Default::default()
        };
        assert_eq!(index.refs_to(calls).await.unwrap().into_inner().total, 1);

        let holding = proto::FunctionsRequest {
            region: IndexRegion::IndexEeRam.into(),
            containing: Some(0x8001_0004),
            ..Default::default()
        };
        let found = index.functions(holding).await.unwrap().into_inner().functions;
        assert_eq!((found[0].start, found[0].callers), (0x0001_0000, 1));

        let request = proto::DisassembleRequest { address: MAIN, count: 1, ..Default::default() };
        let line = code.disassemble(request).await.unwrap().into_inner().lines.remove(0);
        assert_eq!((line.code_refs, line.data_refs, line.function_start), (2, 0, true));

        // An IOP index does not take small (EE) addresses for its own.
        let iop = proto::BuildIndexRequest { region: IndexRegion::IndexIopRam.into(), wait: true };
        assert_eq!(index.build(iop).await.unwrap().into_inner().base, 0x1c00_0000);
        let refs = index.refs_to(proto::RefsToRequest { address: MAIN, ..Default::default() });
        assert_eq!(refs.await.unwrap().into_inner().total, 2);
        let status = index.status(proto::IndexStatusRequest {}).await.unwrap().into_inner();
        assert!(status.regions.iter().all(|r| r.ready));
    });
}

fn lui(rt: u32, imm: u32) -> u32 {
    (0x0f << 26) | (rt << 16) | imm
}

fn addiu(rt: u32, rs: u32, imm: u32) -> u32 {
    (0x09 << 26) | (rs << 21) | (rt << 16) | imm
}

#[test]
fn disassembly_hints_come_from_simulating_the_code() {
    let emulator = Emulator::start(false);
    runtime().block_on(async {
        let channel =
            tonic::transport::Endpoint::new(emulator.url()).unwrap().connect().await.unwrap();
        let code = CodeClient::new(channel.clone());
        let mut session = SessionClient::new(channel.clone());
        let mut points = BreakpointsClient::new(channel.clone());
        let hints = |request: proto::DisassembleRequest| {
            let mut code = code.clone();
            async move {
                let lines = code.disassemble(request).await.unwrap().into_inner().lines;
                lines.into_iter().map(|l| l.hint).collect::<Vec<_>>()
            }
        };
        let program = proto::DisassembleRequest {
            address: MAIN,
            count: 2,
            hints: HintLevel::HintsFull.into(),
            ..Default::default()
        };

        let none = proto::DisassembleRequest { hints: 0, ..program.clone() };
        assert_eq!(hints(none).await, ["", ""], "hints only when asked");
        assert_eq!(
            hints(program.clone()).await,
            ["", "→ 0x80010000"],
            "running: t0 is not known, nor which way the branch goes"
        );
        let mut cdp_code = CdpCodeClient::new(channel.clone());
        let request = cdp::DisassembleRequest {
            cpu: "ee".into(),
            address: Some(cdp::Address { space: "ee".into(), address: MAIN.into() }),
            count: 2,
            hints: cdp::HintLevel::Full.into(),
            ..Default::default()
        };
        let lines = cdp_code.disassemble(request).await.unwrap().into_inner().instructions;
        assert_eq!(
            lines.iter().map(|l| l.hint.as_str()).collect::<Vec<_>>(),
            ["", "→ 0x80010000"],
            "CDP gives the same hints"
        );
        let given = proto::DisassembleRequest {
            address: CALLER,
            words: vec![lui(4, 0x30), addiu(4, 4, 0x1234)],
            hints: HintLevel::HintsFull.into(),
            ..Default::default()
        };
        assert_eq!(hints(given).await, ["a0 = 0x00300000", "a0 = 0x00301234"]);

        let mut events = session.events(proto::EventsRequest {}).await.unwrap().into_inner();
        let breakpoint =
            proto::SetBreakpointRequest { client: 1, address: MAIN, ..Default::default() };
        points.set_breakpoint(breakpoint).await.unwrap();
        loop {
            let event = tokio::time::timeout(Duration::from_secs(10), events.next())
                .await
                .expect("a pause within 10 s")
                .unwrap()
                .unwrap();
            if matches!(event.kind, Some(event::Kind::Paused(_))) {
                break;
            }
        }
        let paused = hints(program).await;
        assert!(paused[0].starts_with("t0 = 0x"), "the paused CPU's t0: {paused:?}");
        assert_eq!(paused[1], "→ 0x80010000 [TAKEN] [loop]");
    });
}

#[test]
fn cdp_code_search_finds_text_regexes_and_branches_to_targets() {
    let emulator = Emulator::start(false);
    runtime().block_on(async {
        let mut code = CdpCodeClient::connect(emulator.url()).await.unwrap();
        // The program: addiu t0, t0, 1; a branch back to MAIN; nop.
        let request =
            |pattern: &str, regex: bool, targets: Vec<cdp::AddressRange>| cdp::CodeSearchRequest {
                cpu: "ee".into(),
                range: Some(cdp::AddressRange {
                    space: "ee".into(),
                    address: MAIN.into(),
                    length: 12,
                }),
                pattern: pattern.into(),
                regex,
                targets,
                limit: 0,
            };
        let found = |reply: cdp::CodeSearchReply| reply.addresses;
        let main = u64::from(MAIN);
        let text = code.search(request("ADDIU t0", false, vec![])).await.unwrap().into_inner();
        assert_eq!(found(text), [main]);
        let re = code.search(request("^8001000[48] ", true, vec![])).await.unwrap().into_inner();
        assert_eq!(found(re), [main + 4, main + 8]);
        let to_main = cdp::AddressRange { space: "ee".into(), address: main, length: 4 };
        let branch = code.search(request("", false, vec![to_main])).await.unwrap().into_inner();
        assert_eq!(found(branch), [main + 4], "the loop branches back to MAIN");

        let bad = code.search(request("(", true, vec![])).await.unwrap_err();
        assert_eq!(bad.code(), Code::InvalidArgument);
        let mut huge = request("nop", false, vec![]);
        huge.range.as_mut().unwrap().length = 1 << 30;
        assert_eq!(code.search(huge).await.unwrap_err().code(), Code::InvalidArgument);
    });
}

#[test]
fn cdp_snapshots_keep_an_addresss_history_and_diff() {
    use ps2_debug_server::cdp_proto::{
        memory_client::MemoryClient, snapshots_client::SnapshotsClient,
    };
    let emulator = Emulator::start(false);
    runtime().block_on(async {
        let channel =
            tonic::transport::Endpoint::new(emulator.url()).unwrap().connect().await.unwrap();
        let mut snapshots = SnapshotsClient::new(channel.clone());
        let mut memory = MemoryClient::new(channel);
        let at = 0x0030_0000u64;
        let write = |value: u32| cdp::WriteMemoryRequest {
            address: Some(cdp::Address { space: "ee-ram".into(), address: at }),
            data: value.to_le_bytes().to_vec(),
        };
        memory.write(write(0x1111_1111)).await.unwrap();
        let take = |name: &str| cdp::TakeSnapshotRequest { ranges: vec![], name: name.into() };
        let first = snapshots.take(take("before")).await.unwrap().into_inner();
        memory.write(write(0x2222_2222)).await.unwrap();
        let second = snapshots.take(take("after")).await.unwrap().into_inner();
        assert!(first.taken_ms > 0 && second.bytes == 0x0200_0000, "{second:?}");

        // The address as the EE sees it through kseg0 reaches the same RAM.
        let range = cdp::AddressRange { space: "ee".into(), address: 0x8000_0000 | at, length: 4 };
        let history = snapshots
            .history(cdp::SnapshotHistoryRequest { range: Some(range) })
            .await
            .unwrap()
            .into_inner()
            .values;
        let seen: Vec<_> = history
            .iter()
            .map(|v| (v.snapshot.as_ref().unwrap().name.as_str(), v.data.clone()))
            .collect();
        assert_eq!(
            seen,
            [
                ("before", 0x1111_1111u32.to_le_bytes().to_vec()),
                ("after", 0x2222_2222u32.to_le_bytes().to_vec())
            ]
        );

        let diff = snapshots
            .diff(cdp::DiffSnapshotsRequest {
                from: first.id.clone(),
                to: second.id.clone(),
                limit: 0,
            })
            .await
            .unwrap()
            .into_inner();
        assert!(diff.changes.iter().any(|c| c.range.as_ref().unwrap().address == at), "{diff:?}");

        snapshots.drop(cdp::DropSnapshotRequest { id: first.id }).await.unwrap();
        let left = snapshots.list(cdp::ListSnapshotsRequest {}).await.unwrap().into_inner();
        assert_eq!(left.snapshots.len(), 1);
    });
}

#[test]
fn cdp_search_narrows_values_pages_results_and_undoes() {
    use ps2_debug_server::cdp_proto::{
        ScanComparison, ScanValueType, memory_client::MemoryClient, search_client::SearchClient,
    };
    let emulator = Emulator::start(false);
    runtime().block_on(async {
        let channel =
            tonic::transport::Endpoint::new(emulator.url()).unwrap().connect().await.unwrap();
        let mut search = SearchClient::new(channel.clone());
        let mut memory = MemoryClient::new(channel);
        let (a, b) = (0x0030_0000u64, 0x0030_0040u64);
        let write = |at: u64, value: u32| cdp::WriteMemoryRequest {
            address: Some(cdp::Address { space: "ee-ram".into(), address: at }),
            data: value.to_le_bytes().to_vec(),
        };
        let value = |v: u32| Some(cdp::Value { bytes: v.to_le_bytes().to_vec(), u64: None });
        let range = cdp::AddressRange { space: "ee".into(), address: 0x8030_0000, length: 0x100 };

        assert_eq!(
            search.results(cdp::SearchResultsRequest::default()).await.unwrap_err().code(),
            Code::FailedPrecondition
        );
        memory.write(write(a, 1234)).await.unwrap();
        memory.write(write(b, 1234)).await.unwrap();
        let start = cdp::StartSearchRequest {
            ranges: vec![range],
            r#type: ScanValueType::U32.into(),
            comparison: ScanComparison::Equal.into(),
            value: value(1234),
            aligned: true,
            ..Default::default()
        };
        let first = search.start(start).await.unwrap().into_inner();
        assert_eq!((first.results, first.scans), (2, 1));

        memory.write(write(b, 1240)).await.unwrap();
        let next = cdp::NextSearchRequest {
            comparison: ScanComparison::IncreasedBy.into(),
            value: value(6),
            ..Default::default()
        };
        assert_eq!(search.next(next).await.unwrap().into_inner().results, 1);
        let page = search
            .results(cdp::SearchResultsRequest { offset: 0, limit: 10 })
            .await
            .unwrap()
            .into_inner();
        assert_eq!(page.total, 1);
        let hit = &page.results[0];
        assert_eq!(
            hit.address.as_ref().unwrap(),
            &cdp::Address { space: "ee-ram".into(), address: b }
        );
        assert_eq!(hit.value.as_ref().unwrap().u64, Some(1240));
        assert_eq!(hit.previous.as_ref().unwrap().u64, Some(1240));

        let undone = search.undo(cdp::UndoSearchRequest {}).await.unwrap().into_inner();
        assert_eq!(undone.results, 2);
        search.end(cdp::EndSearchRequest {}).await.unwrap();
        assert_eq!(
            search.undo(cdp::UndoSearchRequest {}).await.unwrap_err().code(),
            Code::FailedPrecondition
        );
    });
}

#[test]
fn cdp_disassembles_bytes_given_as_if_at_the_address() {
    let emulator = Emulator::start(false);
    runtime().block_on(async {
        let mut code = CdpCodeClient::connect(emulator.url()).await.unwrap();
        // addiu v0, zero, 5; then a branch back to the first word, PC-relative to 0x100000.
        let words = [0x2402_0005u32, 0x1000_fffe];
        let reply = code
            .disassemble(cdp::DisassembleRequest {
                cpu: "ee".into(),
                address: Some(cdp::Address { space: "ee".into(), address: 0x10_0000 }),
                data: words.iter().flat_map(|w| w.to_le_bytes()).collect(),
                ..Default::default()
            })
            .await
            .unwrap()
            .into_inner();
        let lines: Vec<_> =
            reply.instructions.iter().map(|i| (i.address, i.text.as_str(), i.target)).collect();
        assert_eq!(lines[0], (0x10_0000, "addiu   v0, zero, 5", None));
        assert_eq!((lines[1].0, lines[1].2), (0x10_0004, Some(0x10_0000)));
    });
}

#[test]
fn cdp_assembles_lines_with_labels_and_reports_errors() {
    let emulator = Emulator::start(false);
    runtime().block_on(async {
        let mut code = CdpCodeClient::connect(emulator.url()).await.unwrap();
        let request = |isa: &str, source: &str| cdp::AssembleRequest {
            isa: isa.into(),
            address: 0x10_0000,
            source: source.into(),
            symbols: [("helper".to_owned(), 0x10_0400)].into(),
        };
        let reply = code
            .assemble(request(
                "mips-r5900",
                "loop:
 addiu t0, t0, -1
 bne t0, zero, :loop
 jal :helper
 frob",
            ))
            .await
            .unwrap()
            .into_inner();
        let words: Vec<u32> =
            reply.data.chunks_exact(4).map(|b| u32::from_le_bytes(b.try_into().unwrap())).collect();
        assert_eq!(words, [0x2508_ffff, 0x1500_fffe, 0x0c04_0100, 0]);
        assert_eq!(reply.errors.len(), 1);
        assert_eq!((reply.errors[0].line, reply.errors[0].column), (5, 2));
        assert_eq!(reply.line_addresses[&3], 0x10_0004);

        let iop =
            code.assemble(request("mips-r3000", "pand v0, a0, a1")).await.unwrap().into_inner();
        assert!(iop.errors[0].message.contains("R3000A"), "{iop:?}");
        let other = code.assemble(request("arm7", "nop")).await.unwrap_err();
        assert_eq!(other.code(), Code::Unimplemented);
    });
}
