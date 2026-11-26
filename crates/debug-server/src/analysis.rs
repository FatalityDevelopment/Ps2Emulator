//! The `Symbols` and `Index` services, and the annotations they give
//! disassembly.
//!
//! Neither keeps state on the emulation thread: the symbol map and the
//! built indexes live in [`Shared`], so lookups and queries never wait for
//! emulation. Only an index build's snapshot of memory is taken there (a
//! copy of the region, a few milliseconds); the index is then built on a
//! thread of its own while the game keeps running.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        Arc, RwLock,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};

use ps2_analysis::{
    CodeIndex, Cpu, RefKind, TableKind,
    address::{self, IOP_RAM},
    usage,
};
use ps2_debug::{
    AddressSpace, Symbol, SymbolKind, SymbolMap, space,
    symbols::{ELF_SOURCE, elf_symbols},
};
use ps2_ee::Instruction;
use tokio::sync::watch;
use tonic::{Request, Response, Status};

use crate::{
    proto::{
        self, IndexRegion, index_server::Index, load_elf_request::File, symbols_server::Symbols,
    },
    service::Service,
};

type Reply<T> = Result<Response<T>, Status>;

/// Most entries a page returns.
const MAX_PAGE: u32 = 65_536;
/// Entries a page returns when the request does not say.
const DEFAULT_PAGE: u32 = 1000;

/// A built index and where its snapshot came from.
pub(crate) struct Built {
    pub(crate) index: CodeIndex,
    pub(crate) field: u64,
    pub(crate) millis: u32,
}

/// One region's index: the ready one, and whether a new one is building.
pub(crate) struct IndexSlot {
    pub(crate) built: RwLock<Option<Arc<Built>>>,
    building: AtomicBool,
    /// Counts finished builds, for `Build { wait }`.
    finished: watch::Sender<u64>,
}

impl IndexSlot {
    pub(crate) fn new() -> Self {
        Self {
            built: RwLock::new(None),
            building: AtomicBool::new(false),
            finished: watch::channel(0).0,
        }
    }

    pub(crate) fn ready(&self) -> Option<Arc<Built>> {
        self.built.read().ok()?.clone()
    }
}

/// What the analysis keeps: symbols and one index per region.
pub(crate) struct AnalysisState {
    pub(crate) symbols: RwLock<SymbolMap>,
    pub(crate) indexes: [IndexSlot; 2],
    /// Calls and jumps through registers that traces saw: target to the
    /// instructions that went there (folded addresses).
    pub(crate) observed: RwLock<BTreeMap<u32, BTreeSet<u32>>>,
}

impl AnalysisState {
    pub(crate) fn new() -> Self {
        Self {
            symbols: RwLock::new(SymbolMap::new()),
            indexes: [IndexSlot::new(), IndexSlot::new()],
            observed: RwLock::new(BTreeMap::new()),
        }
    }

    /// Adds `from -> to` edges a trace saw.
    pub(crate) fn observe(&self, edges: impl IntoIterator<Item = (u32, u32)>) {
        let mut observed = self.observed.write().unwrap_or_else(std::sync::PoisonError::into_inner);
        for (from, to) in edges {
            observed
                .entry(address::normalize(to, false))
                .or_default()
                .insert(address::normalize(from, false));
        }
    }

    /// The EE index, when built.
    pub(crate) fn ee_index(&self) -> Option<Arc<Built>> {
        self.indexes[proto::IndexRegion::IndexEeRam as usize].ready()
    }

    pub(crate) fn symbols(&self) -> std::sync::RwLockReadGuard<'_, SymbolMap> {
        self.symbols.read().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn symbols_mut(&self) -> std::sync::RwLockWriteGuard<'_, SymbolMap> {
        self.symbols.write().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn ready(&self) -> impl Iterator<Item = Arc<Built>> + '_ {
        self.indexes.iter().filter_map(IndexSlot::ready)
    }

    /// Adds symbols, indexes and table information to a disassembled line.
    pub(crate) fn annotate(&self, line: &mut proto::Line) {
        let symbols = self.symbols();
        if let Some(symbol) = symbols.at(line.address) {
            line.label.clone_from(&symbol.name);
        }
        if let Some(target) = usage::static_target(line.address, line.word)
            && let Some(symbol) = symbols.at(target)
        {
            line.target_label.clone_from(&symbol.name);
        }
        drop(symbols);
        for built in self.ready() {
            let index = &built.index;
            let Some(at) = query(index, line.address) else { continue };
            let (code, data) = index.count_to(at);
            line.code_refs += code as u32;
            line.data_refs += data as u32;
            if index.function_at(at).is_some_and(|f| f.start == at) {
                line.function_start = true;
            }
            if let Some((table, _)) = index.table_at(at) {
                line.table = Some(table_kind_to_wire(table.kind).into());
            }
        }
    }
}

/// `address` (as a client gives it: EE view, IOP RAM at 0x1C000000) in
/// the form `index` is queried with, or `None` when it cannot be in that
/// index: small addresses are EE addresses, never IOP ones.
fn query(index: &CodeIndex, address: u32) -> Option<u32> {
    let normalized = address::normalize(address, false);
    let ee_only = index.cpu() == Cpu::Iop && normalized < address::IOP_RAM_SIZE;
    (!ee_only).then_some(normalized)
}

fn region_from_wire(region: i32) -> Result<IndexRegion, Status> {
    IndexRegion::try_from(region)
        .map_err(|_| Status::invalid_argument(format!("no index region {region}")))
}

/// The memory a region indexes: its space, normalized base and CPU.
fn region_memory(region: IndexRegion) -> (AddressSpace, u32, Cpu) {
    match region {
        IndexRegion::IndexEeRam => (AddressSpace::EeRam, 0, Cpu::Ee),
        IndexRegion::IndexIopRam => (AddressSpace::IopRam, IOP_RAM, Cpu::Iop),
    }
}

fn kind_to_wire(kind: SymbolKind) -> proto::SymbolKind {
    match kind {
        SymbolKind::Label => proto::SymbolKind::SymbolLabel,
        SymbolKind::Function => proto::SymbolKind::SymbolFunction,
        SymbolKind::Object => proto::SymbolKind::SymbolObject,
    }
}

fn kind_from_wire(kind: i32) -> SymbolKind {
    match proto::SymbolKind::try_from(kind) {
        Ok(proto::SymbolKind::SymbolFunction) => SymbolKind::Function,
        Ok(proto::SymbolKind::SymbolObject) => SymbolKind::Object,
        _ => SymbolKind::Label,
    }
}

fn symbol_to_wire(address: u32, symbol: &Symbol) -> proto::SymbolInfo {
    proto::SymbolInfo {
        address,
        name: symbol.name.clone(),
        size: symbol.size,
        kind: kind_to_wire(symbol.kind).into(),
        source: symbol.source.clone(),
    }
}

fn ref_kind_to_wire(kind: RefKind) -> proto::RefKind {
    match kind {
        RefKind::Call => proto::RefKind::RefCall,
        RefKind::Jump => proto::RefKind::RefJump,
        RefKind::Branch => proto::RefKind::RefBranch,
        RefKind::RegisterJump => proto::RefKind::RefRegisterJump,
        RefKind::Address => proto::RefKind::RefAddress,
        RefKind::Load => proto::RefKind::RefLoad,
        RefKind::Store => proto::RefKind::RefStore,
        RefKind::Pointer => proto::RefKind::RefPointer,
        RefKind::Case => proto::RefKind::RefCase,
    }
}

fn table_kind_to_wire(kind: TableKind) -> proto::TableKind {
    match kind {
        TableKind::Jump => proto::TableKind::TableJump,
        TableKind::Pointer => proto::TableKind::TablePointer,
        TableKind::Float => proto::TableKind::TableFloat,
    }
}

fn page_limit(limit: u32) -> usize {
    (if limit == 0 { DEFAULT_PAGE } else { limit.min(MAX_PAGE) }) as usize
}

fn info(region: IndexRegion, slot: &IndexSlot) -> proto::IndexInfo {
    let mut info = proto::IndexInfo {
        region: region.into(),
        building: slot.building.load(Ordering::Acquire),
        ..Default::default()
    };
    if let Some(built) = slot.ready() {
        info.ready = true;
        info.field = built.field;
        info.base = built.index.base();
        info.size = built.index.end().wrapping_sub(built.index.base());
        info.refs = built.index.refs().len() as u64;
        info.functions = built.index.functions().len() as u32;
        info.tables = built.index.tables().len() as u32;
        info.build_millis = built.millis;
    }
    info
}

/// Clears a slot's building flag if the build never got to its thread.
struct BuildingGuard<'a>(Option<&'a AtomicBool>);

impl Drop for BuildingGuard<'_> {
    fn drop(&mut self) {
        if let Some(flag) = self.0 {
            flag.store(false, Ordering::Release);
        }
    }
}

#[tonic::async_trait]
impl Symbols for Service {
    async fn set(&self, request: Request<proto::SetSymbolsRequest>) -> Reply<proto::SymbolCount> {
        let request = request.into_inner();
        if request.source.is_empty() || request.source == ELF_SOURCE {
            return Err(Status::invalid_argument("symbols need a source other than \"elf\""));
        }
        let mut symbols = self.shared.analysis.symbols_mut();
        if request.replace {
            symbols.clear_source(&request.source);
        }
        for info in &request.symbols {
            let symbol = Symbol {
                name: info.name.clone(),
                size: info.size,
                kind: kind_from_wire(info.kind),
                source: request.source.clone(),
            };
            symbols.insert(info.address, symbol);
        }
        Ok(Response::new(proto::SymbolCount {
            changed: request.symbols.len() as u32,
            total: symbols.len() as u32,
        }))
    }

    async fn remove(
        &self,
        request: Request<proto::RemoveSymbolsRequest>,
    ) -> Reply<proto::SymbolCount> {
        let request = request.into_inner();
        let mut symbols = self.shared.analysis.symbols_mut();
        let changed = if request.addresses.is_empty() {
            symbols.clear_source(&request.source)
        } else {
            request.addresses.iter().filter(|&&a| symbols.remove(a, Some(&request.source))).count()
        };
        Ok(Response::new(proto::SymbolCount {
            changed: changed as u32,
            total: symbols.len() as u32,
        }))
    }

    async fn load_elf(&self, request: Request<proto::LoadElfRequest>) -> Reply<proto::SymbolCount> {
        let file = match request.into_inner().file {
            Some(File::Data(data)) => data,
            Some(File::Path(path)) => {
                let read = tokio::task::spawn_blocking(move || {
                    std::fs::read(&path).map_err(|e| (path, e))
                });
                read.await
                    .map_err(|e| Status::internal(e.to_string()))?
                    .map_err(|(path, e)| Status::not_found(format!("{path}: {e}")))?
            }
            None => {
                return Err(Status::invalid_argument("LoadElf needs a path or the file's data"));
            }
        };
        let found = elf_symbols(&file).map_err(|e| Status::invalid_argument(e.to_string()))?;
        let mut symbols = self.shared.analysis.symbols_mut();
        symbols.clear_source(ELF_SOURCE);
        let changed = found.len() as u32;
        for (address, symbol) in found {
            symbols.insert(address, symbol);
        }
        Ok(Response::new(proto::SymbolCount { changed, total: symbols.len() as u32 }))
    }

    async fn lookup(&self, request: Request<proto::LookupRequest>) -> Reply<proto::LookupReply> {
        let request = request.into_inner();
        let symbols = self.shared.analysis.symbols();
        let hits = request
            .addresses
            .iter()
            .map(|&address| match symbols.lookup(address) {
                Some(found) => proto::SymbolHit {
                    address,
                    symbol: Some(symbol_to_wire(found.address, found.symbol)),
                    offset: found.offset,
                },
                None => proto::SymbolHit { address, symbol: None, offset: 0 },
            })
            .collect();
        let names = request
            .names
            .iter()
            .map(|name| proto::NameHit { name: name.clone(), addresses: symbols.find(name) })
            .collect();
        Ok(Response::new(proto::LookupReply { symbols: hits, names }))
    }

    async fn list(&self, request: Request<proto::ListSymbolsRequest>) -> Reply<proto::SymbolPage> {
        let request = request.into_inner();
        let limit = page_limit(request.limit);
        let needle = request.contains.to_lowercase();
        let symbols = self.shared.analysis.symbols();
        let mut matching = symbols
            .iter_from(request.from)
            .filter(|(_, s)| needle.is_empty() || s.name.to_lowercase().contains(&needle));
        let page: Vec<_> =
            matching.by_ref().take(limit).map(|(a, s)| symbol_to_wire(a, s)).collect();
        let next = matching.next().map(|(address, _)| address);
        Ok(Response::new(proto::SymbolPage { symbols: page, next }))
    }
}

#[tonic::async_trait]
impl Index for Service {
    async fn build(&self, request: Request<proto::BuildIndexRequest>) -> Reply<proto::IndexInfo> {
        let request = request.into_inner();
        let region = region_from_wire(request.region)?;
        let slot_number = region as usize;
        let slot = &self.shared.analysis.indexes[slot_number];
        let mut finished = slot.finished.subscribe();
        finished.mark_unchanged();
        if !slot.building.swap(true, Ordering::AcqRel) {
            let mut guard = BuildingGuard(Some(&slot.building));
            let (space, base, cpu) = region_memory(region);
            let image = self
                .host
                .call(move |system, _| {
                    let mut image = vec![0; space.size(system) as usize];
                    space::read(system, space, 0, &mut image).map(|()| image)
                })
                .await?
                .map_err(|e| Status::internal(format!("snapshot: {e}")))?;
            let field = self.shared.fields.load(Ordering::Relaxed);
            let shared = Arc::clone(&self.shared);
            let started = std::thread::Builder::new().name("code-index".into()).spawn(move || {
                let started = Instant::now();
                let index = CodeIndex::build(base, image, cpu);
                let millis = started.elapsed().as_millis().min(u128::from(u32::MAX)) as u32;
                let slot = &shared.analysis.indexes[slot_number];
                if let Ok(mut built) = slot.built.write() {
                    *built = Some(Arc::new(Built { index, field, millis }));
                }
                slot.building.store(false, Ordering::Release);
                slot.finished.send_modify(|n| *n += 1);
            });
            started.map_err(|e| Status::internal(format!("index thread: {e}")))?;
            guard.0 = None; // the thread clears the flag
        }
        if request.wait {
            finished.changed().await.map_err(|_| Status::unavailable("the server is stopping"))?;
        }
        Ok(Response::new(info(region, slot)))
    }

    async fn status(
        &self,
        _: Request<proto::IndexStatusRequest>,
    ) -> Reply<proto::IndexStatusReply> {
        let regions = [IndexRegion::IndexEeRam, IndexRegion::IndexIopRam]
            .into_iter()
            .map(|region| info(region, &self.shared.analysis.indexes[region as usize]))
            .collect();
        Ok(Response::new(proto::IndexStatusReply { regions }))
    }

    async fn refs_to(&self, request: Request<proto::RefsToRequest>) -> Reply<proto::RefsReply> {
        let request = request.into_inner();
        let kinds: Vec<i32> = request.kinds.clone();
        let analysis = &self.shared.analysis;
        let mut found = Vec::new();
        let target = address::normalize(request.address, false);
        let wanted = |kind: proto::RefKind| kinds.is_empty() || kinds.contains(&(kind as i32));
        for built in analysis.ready() {
            let Some(at) = query(&built.index, target) else { continue };
            for r in built.index.refs_to(at) {
                let kind = ref_kind_to_wire(r.kind);
                if wanted(kind) {
                    found.push((r.from, Some((Arc::clone(&built), *r)), kind));
                }
            }
        }
        if wanted(proto::RefKind::RefObserved) {
            let observed =
                analysis.observed.read().unwrap_or_else(std::sync::PoisonError::into_inner);
            for &from in observed.get(&target).into_iter().flatten() {
                found.push((from, None, proto::RefKind::RefObserved));
            }
        }
        found.sort_by_key(|(from, _, _)| *from);
        let total = found.len() as u32;
        let symbols = analysis.symbols();
        let ee = analysis.ee_index();
        let refs = found
            .into_iter()
            .skip(request.offset as usize)
            .take(page_limit(request.limit))
            .map(|(from, indexed, kind)| {
                let Some((built, r)) = indexed else {
                    // Seen by a trace: described from the EE index, if built.
                    let index = ee.as_ref().map(|b| &b.index);
                    let word = index.and_then(|i| i.word(from)).unwrap_or(0);
                    let function = index.and_then(|i| i.function_at(from)).map(|f| f.start);
                    let function_name = function
                        .and_then(|f| symbols.at(f))
                        .map(|s| s.name.clone())
                        .unwrap_or_default();
                    let text = ps2_ee::disassemble(Instruction(word), from);
                    return proto::Ref {
                        from,
                        kind: kind.into(),
                        word,
                        text,
                        function,
                        function_name,
                    };
                };
                let index = &built.index;
                let word = index.word(r.from).unwrap_or(0);
                let pc =
                    if index.cpu() == Cpu::Iop { r.from.wrapping_sub(IOP_RAM) } else { r.from };
                let text = if r.kind.from_code() {
                    ps2_ee::disassemble(Instruction(word), pc)
                } else {
                    format!(".word   0x{word:08x}")
                };
                let function = index.function_at(r.from).map(|f| f.start);
                let function_name = function
                    .and_then(|f| symbols.at(f))
                    .map(|s| s.name.clone())
                    .unwrap_or_default();
                proto::Ref { from: r.from, kind: kind.into(), word, text, function, function_name }
            })
            .collect();
        Ok(Response::new(proto::RefsReply { target, total, refs }))
    }

    async fn functions(
        &self,
        request: Request<proto::FunctionsRequest>,
    ) -> Reply<proto::FunctionsReply> {
        let request = request.into_inner();
        let region = region_from_wire(request.region)?;
        let Some(built) = self.shared.analysis.indexes[region as usize].ready() else {
            return Err(Status::failed_precondition(
                "no index is built for that region: call Build first",
            ));
        };
        let index = &built.index;
        let symbols = self.shared.analysis.symbols();
        let describe = |f: ps2_analysis::Function| proto::FunctionInfo {
            start: f.start,
            end: f.end,
            name: symbols.at(f.start).map(|s| s.name.clone()).unwrap_or_default(),
            callers: index.refs_to(f.start).iter().filter(|r| r.kind == RefKind::Call).count()
                as u32,
        };
        let total = index.functions().len() as u32;
        if let Some(address) = request.containing {
            let at = query(index, address);
            let functions =
                at.and_then(|at| index.function_at(at)).map(describe).into_iter().collect();
            return Ok(Response::new(proto::FunctionsReply { functions, total, next: None }));
        }
        let all = index.functions();
        let first = all.partition_point(|f| f.start < request.from);
        let limit = page_limit(request.limit);
        let functions = all[first..].iter().take(limit).copied().map(describe).collect();
        let next = all.get(first + limit).map(|f| f.start);
        Ok(Response::new(proto::FunctionsReply { functions, total, next }))
    }

    async fn tables(&self, request: Request<proto::TablesRequest>) -> Reply<proto::TablesReply> {
        let request = request.into_inner();
        let region = region_from_wire(request.region)?;
        let Some(built) = self.shared.analysis.indexes[region as usize].ready() else {
            return Err(Status::failed_precondition(
                "no index is built for that region: call Build first",
            ));
        };
        let all = built.index.tables();
        let first = all.partition_point(|t| t.start < request.from);
        let limit = page_limit(request.limit);
        let tables = all[first..]
            .iter()
            .take(limit)
            .map(|t| proto::TableInfo {
                start: t.start,
                count: t.count,
                kind: table_kind_to_wire(t.kind).into(),
            })
            .collect();
        let next = all.get(first + limit).map(|t| t.start);
        Ok(Response::new(proto::TablesReply { tables, total: all.len() as u32, next }))
    }
}
