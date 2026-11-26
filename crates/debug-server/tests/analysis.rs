//! The Symbols and Index services, and the annotations they give
//! disassembly, over a real socket.

mod common;

use common::{Emulator, MAIN};
use ps2_debug_server::proto::{
    self, AddressSpace, IndexRegion, RefKind, SymbolKind, code_client::CodeClient,
    index_client::IndexClient, load_elf_request::File, memory_client::MemoryClient,
    symbols_client::SymbolsClient,
};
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

        let request = proto::DisassembleRequest { address: MAIN, count: 2, words: vec![] };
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

        let request = proto::DisassembleRequest { address: MAIN, count: 1, words: vec![] };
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
