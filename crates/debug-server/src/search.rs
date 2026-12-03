//! The Search and Snapshots services and `Memory.Watch`: value scans,
//! pointer chains and copies of memory, all kept in the emulator so a
//! client pages through results instead of copying memory.
//!
//! Memory is copied on the emulation thread (a job); comparing, scanning
//! for pointers and diffing run on the blocking pool while the game runs.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use ps2_analysis::{
    address,
    pointers::{self, Chain, PointerScan},
    scan::{self, Compare, Current, Needs, Query, ScanSet, ValueType},
};
use ps2_debug::{AddressSpace, space};
use ps2_system::System;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tonic::{Request, Response, Status};

use crate::{
    convert::{space_from_wire, space_to_wire},
    proto::{self, Empty, search_server::Search, snapshots_server::Snapshots},
    service::Service,
};

/// Sessions and snapshots a server keeps, at most (each can hold a copy of
/// main RAM).
const MAX_SCANS: usize = 8;
const MAX_SNAPSHOTS: usize = 8;
/// Results and spans one page returns, by default and at most.
const DEFAULT_PAGE: u32 = 100;
const MAX_PAGE: u32 = 10_000;
const DEFAULT_SPANS: u32 = 1000;
const MAX_SPANS: u32 = 100_000;
/// Bytes of each side a diff span shows.
const SPAN_BYTES: usize = 64;
/// Candidates above this many are read as one span rather than one by one.
const SPAN_READ: usize = 65_536;
/// Watch limits.
const MAX_WATCH_ITEMS: usize = 1024;
const MAX_WATCH_BYTES: u32 = 4096;
const DEFAULT_WATCH_MS: u32 = 100;
const MIN_WATCH_MS: u32 = 16;
/// Pointer scan limits.
const MAX_DEPTH: u32 = 8;
const MAX_CHAINS: u32 = 100_000;

type Reply<T> = Result<Response<T>, Status>;

/// A scan session: its candidates, and the ones before the last next scan.
struct Session {
    space: AddressSpace,
    set: Arc<ScanSet>,
    undo: Option<Arc<ScanSet>>,
    field: u64,
    millis: u32,
}

/// A copy of a memory space, kept for diffs and an address's history.
struct Snapshot {
    name: String,
    space: AddressSpace,
    field: u64,
    /// When it was taken, Unix time in milliseconds.
    taken_ms: u64,
    data: Arc<Vec<u8>>,
}

/// What a snapshot is, without its data (both protocols list snapshots).
#[derive(Clone, Debug)]
pub(crate) struct SnapshotMeta {
    pub(crate) id: u32,
    pub(crate) name: String,
    pub(crate) space: AddressSpace,
    pub(crate) field: u64,
    pub(crate) taken_ms: u64,
    pub(crate) size: u64,
}

fn meta(id: u32, s: &Snapshot) -> SnapshotMeta {
    SnapshotMeta {
        id,
        name: s.name.clone(),
        space: s.space,
        field: s.field,
        taken_ms: s.taken_ms,
        size: s.data.len() as u64,
    }
}

/// One stretch two snapshots (or a snapshot and memory now) differ in: its
/// offset, length, and up to SPAN_BYTES of each side.
pub(crate) struct ChangedSpan {
    pub(crate) offset: usize,
    pub(crate) length: usize,
    pub(crate) before: Vec<u8>,
    pub(crate) after: Vec<u8>,
}

/// Bytes an address's history shows, at most.
pub(crate) const MAX_HISTORY_BYTES: usize = 64;

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

impl Service {
    /// Copies a memory space into a new snapshot.
    pub(crate) async fn take_snapshot(
        &self,
        name: String,
        space: AddressSpace,
    ) -> Result<SnapshotMeta, Status> {
        if lock(&self.shared.search.snapshots).len() >= MAX_SNAPSHOTS {
            return Err(Status::resource_exhausted(format!(
                "{MAX_SNAPSHOTS} snapshots are kept: drop one first"
            )));
        }
        let data = self
            .host
            .call(move |system, _| {
                let size = space.size(system) as usize;
                read_range(system, space, 0, size)
            })
            .await??;
        let field = self.shared.fields.load(std::sync::atomic::Ordering::Relaxed);
        let snapshot = Snapshot { name, space, field, taken_ms: now_ms(), data: Arc::new(data) };
        let id = self.shared.search.id();
        let info = meta(id, &snapshot);
        lock(&self.shared.search.snapshots).insert(id, snapshot);
        Ok(info)
    }

    /// The snapshots kept, oldest first.
    pub(crate) fn snapshots(&self) -> Vec<SnapshotMeta> {
        lock(&self.shared.search.snapshots).iter().map(|(&id, s)| meta(id, s)).collect()
    }

    pub(crate) fn drop_snapshot(&self, id: u32) -> Result<(), Status> {
        match lock(&self.shared.search.snapshots).remove(&id) {
            Some(_) => Ok(()),
            None => Err(Status::not_found(format!("no snapshot {id}"))),
        }
    }

    /// Where two snapshots differ (or a snapshot and memory now, with no
    /// `after`), in `unit`-byte steps from `from`: at most `limit` spans,
    /// the space, and the offset the next page starts at when there is more.
    pub(crate) async fn diff_snapshots(
        &self,
        before: u32,
        after: Option<u32>,
        unit: usize,
        from: usize,
        limit: usize,
    ) -> Result<(AddressSpace, Vec<ChangedSpan>, Option<u64>), Status> {
        let (before, space) = {
            let snapshots = lock(&self.shared.search.snapshots);
            let s = snapshots
                .get(&before)
                .ok_or_else(|| Status::not_found(format!("no snapshot {before}")))?;
            (Arc::clone(&s.data), s.space)
        };
        let after = match after {
            Some(id) => {
                let snapshots = lock(&self.shared.search.snapshots);
                let s = snapshots
                    .get(&id)
                    .ok_or_else(|| Status::not_found(format!("no snapshot {id}")))?;
                if s.space != space {
                    return Err(Status::invalid_argument("the snapshots are of different spaces"));
                }
                Arc::clone(&s.data)
            }
            None => {
                let len = before.len();
                Arc::new(self.host.call(move |system, _| read_range(system, space, 0, len)).await??)
            }
        };
        let (spans, next) = blocking(move || {
            // One past the limit says whether there is more.
            let mut spans = scan::diff(&before, &after, unit, from, limit + 1);
            let next = (spans.len() > limit).then(|| spans[limit].0 as u64);
            spans.truncate(limit);
            let side =
                |data: &[u8], at: usize, len: usize| data[at..at + len.min(SPAN_BYTES)].to_vec();
            let spans = spans
                .into_iter()
                .map(|(at, len)| ChangedSpan {
                    offset: at,
                    length: len,
                    before: side(&before, at, len),
                    after: side(&after, at, len),
                })
                .collect();
            (spans, next)
        })
        .await?;
        Ok((space, spans, next))
    }

    /// The bytes at an offset of a space in each snapshot of it, oldest
    /// first (at most MAX_HISTORY_BYTES of them).
    pub(crate) fn snapshot_history(
        &self,
        space: AddressSpace,
        offset: usize,
        length: usize,
    ) -> Vec<(SnapshotMeta, Vec<u8>)> {
        let length = length.clamp(1, MAX_HISTORY_BYTES);
        lock(&self.shared.search.snapshots)
            .iter()
            .filter(|(_, s)| s.space == space)
            .filter_map(|(&id, s)| {
                Some((meta(id, s), s.data.get(offset..offset.checked_add(length)?)?.to_vec()))
            })
            .collect()
    }
}

/// A scan's state as both protocols report it.
pub(crate) struct ScanStatus {
    pub(crate) space: AddressSpace,
    pub(crate) count: u64,
    pub(crate) scans: u32,
}

/// One result of a page: its address, its value at the last scan, and now
/// (when asked for and readable).
pub(crate) type ScanRow = (u64, Vec<u8>, Option<Vec<u8>>);

impl Service {
    /// Starts a scan of `space` from `start` to `end` (0: its end), every
    /// `step` bytes (0: the value's size); returns its id.
    pub(crate) async fn scan_start(
        &self,
        space: AddressSpace,
        start: u64,
        end: u64,
        query: Query,
        step: usize,
    ) -> Result<u32, Status> {
        if lock(&self.shared.search.scans).len() >= MAX_SCANS {
            return Err(Status::resource_exhausted(format!(
                "{MAX_SCANS} scans are open: end one first"
            )));
        }
        let started = Instant::now();
        let region = self
            .host
            .call(move |system, _| {
                let size = space.size(system);
                let end = if end == 0 { size } else { end.min(size) };
                if end <= start {
                    return Err(Status::invalid_argument("the scan's end is not past its start"));
                }
                read_range(system, space, start, (end - start) as usize)
            })
            .await??;
        let field = self.shared.fields.load(std::sync::atomic::Ordering::Relaxed);
        let set = blocking(move || ScanSet::first(region, start, &query, step))
            .await?
            .map_err(scan_error)?;
        let session =
            Session { space, set: Arc::new(set), undo: None, field, millis: millis(started) };
        let id = self.shared.search.id();
        lock(&self.shared.search.scans).insert(id, Arc::new(tokio::sync::Mutex::new(session)));
        Ok(id)
    }

    /// Narrows scan `id` with the query `parse` makes for its value type and
    /// signedness.
    pub(crate) async fn scan_next(
        &self,
        id: u32,
        parse: impl FnOnce(ValueType, bool) -> Result<Query, scan::ScanError>,
    ) -> Result<(), Status> {
        let session = self.shared.search.session(id)?;
        let mut session = session.lock().await;
        let set = Arc::clone(&session.set);
        let query = parse(set.value_type(), set.signed()).map_err(scan_error)?;
        let space = session.space;
        let started = Instant::now();
        let reading = Arc::clone(&set);
        let current = self
            .host
            .call(move |system, _| match reading.needs() {
                Needs::Region { len } => {
                    read_range(system, space, reading.start(), len).map(Current::Region)
                }
                Needs::Values { offsets, size } => {
                    Ok(gather(system, space, reading.start(), offsets, size))
                }
            })
            .await??;
        let field = self.shared.fields.load(std::sync::atomic::Ordering::Relaxed);
        let next = blocking(move || set.next(current, &query)).await?.map_err(scan_error)?;
        session.undo = Some(std::mem::replace(&mut session.set, Arc::new(next)));
        session.field = field;
        session.millis = millis(started);
        Ok(())
    }

    /// Goes back to scan `id`'s candidates before its last next scan.
    pub(crate) async fn scan_undo(&self, id: u32) -> Result<(), Status> {
        let session = self.shared.search.session(id)?;
        let mut session = session.lock().await;
        let Some(before) = session.undo.take() else {
            return Err(Status::failed_precondition("no next scan to undo"));
        };
        session.set = before;
        Ok(())
    }

    pub(crate) async fn scan_status(&self, id: u32) -> Result<ScanStatus, Status> {
        let session = self.shared.search.session(id)?;
        let session = session.lock().await;
        Ok(ScanStatus {
            space: session.space,
            count: session.set.count() as u64,
            scans: session.set.scans(),
        })
    }

    /// Up to `limit` results of scan `id` from the `from`th, and how many it
    /// has; with `current`, each value read now too.
    pub(crate) async fn scan_page(
        &self,
        id: u32,
        from: usize,
        limit: usize,
        current: bool,
    ) -> Result<(Vec<ScanRow>, Arc<ScanSet>), Status> {
        let session = self.shared.search.session(id)?;
        let session = session.lock().await;
        let set = Arc::clone(&session.set);
        let page: Vec<(u64, Vec<u8>)> =
            set.page(from, limit).into_iter().map(|(a, b)| (a, b.to_vec())).collect();
        let now = if current && !page.is_empty() {
            let (space, size) = (session.space, set.size());
            let addresses: Vec<u64> = page.iter().map(|p| p.0).collect();
            self.host
                .call(move |system, _| {
                    addresses
                        .iter()
                        .map(|&a| {
                            let mut bytes = vec![0; size];
                            space::read(system, space, a, &mut bytes).ok().map(|()| bytes)
                        })
                        .collect::<Vec<_>>()
                })
                .await?
        } else {
            Vec::new()
        };
        let rows = page
            .into_iter()
            .enumerate()
            .map(|(i, (address, previous))| (address, previous, now.get(i).cloned().flatten()))
            .collect();
        Ok((rows, set))
    }

    pub(crate) fn scan_end(&self, id: u32) -> Result<(), Status> {
        match lock(&self.shared.search.scans).remove(&id) {
            Some(_) => Ok(()),
            None => Err(Status::not_found(format!("no scan {id}"))),
        }
    }

    /// Pointer chains in EE RAM that lead to physical `target`.
    pub(crate) async fn pointer_chains(
        &self,
        target: u32,
        scan: PointerScan,
    ) -> Result<Vec<Chain>, Status> {
        let image = self
            .host
            .call(|system, _| {
                let size = AddressSpace::EeRam.size(system) as usize;
                read_range(system, AddressSpace::EeRam, 0, size)
            })
            .await??;
        blocking(move || pointers::find(&image, 0, target, &scan)).await
    }
}

/// What Search and Snapshots keep.
#[derive(Default)]
pub(crate) struct SearchState {
    next_id: Mutex<u32>,
    scans: Mutex<BTreeMap<u32, Arc<tokio::sync::Mutex<Session>>>>,
    snapshots: Mutex<BTreeMap<u32, Snapshot>>,
    /// The scan CDP's Search works on (CDP has one search per server).
    cdp_search: Mutex<Option<u32>>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl SearchState {
    pub(crate) fn cdp_search(&self) -> Option<u32> {
        *lock(&self.cdp_search)
    }

    pub(crate) fn set_cdp_search(&self, id: u32) {
        *lock(&self.cdp_search) = Some(id);
    }

    pub(crate) fn take_cdp_search(&self) -> Option<u32> {
        lock(&self.cdp_search).take()
    }

    fn id(&self) -> u32 {
        let mut next = lock(&self.next_id);
        *next += 1;
        *next
    }

    fn session(&self, id: u32) -> Result<Arc<tokio::sync::Mutex<Session>>, Status> {
        lock(&self.scans)
            .get(&id)
            .cloned()
            .ok_or_else(|| Status::not_found(format!("no scan {id}")))
    }
}

/// Spaces scans and snapshots work on: plain memory.
fn memory_space(space: i32, default: AddressSpace) -> Result<AddressSpace, Status> {
    let space = if space == 0 { default } else { space_from_wire(space)? };
    match space {
        AddressSpace::EeRam | AddressSpace::IopRam | AddressSpace::Scratchpad => Ok(space),
        _ => {
            Err(Status::invalid_argument("scans and snapshots cover EE_RAM, IOP_RAM or SCRATCHPAD"))
        }
    }
}

fn read_range(
    system: &mut System,
    space: AddressSpace,
    start: u64,
    len: usize,
) -> Result<Vec<u8>, Status> {
    let mut bytes = vec![0; len];
    space::read(system, space, start, &mut bytes)
        .map_err(|e| Status::internal(format!("reading memory: {e}")))?;
    Ok(bytes)
}

/// `size` bytes at each offset from `start`, and whether each was read.
fn gather(
    system: &mut System,
    space: AddressSpace,
    start: u64,
    offsets: &[u32],
    size: usize,
) -> Current {
    let mut bytes = vec![0; offsets.len() * size];
    let mut readable = vec![false; offsets.len()];
    if offsets.len() > SPAN_READ
        && let (Some(&first), Some(&last)) = (offsets.first(), offsets.last())
    {
        let len = (last - first) as usize + size;
        let mut span = vec![0; len];
        if space::read(system, space, start + u64::from(first), &mut span).is_ok() {
            for (i, &o) in offsets.iter().enumerate() {
                let at = (o - first) as usize;
                bytes[i * size..(i + 1) * size].copy_from_slice(&span[at..at + size]);
                readable[i] = true;
            }
            return Current::Values { bytes, readable };
        }
    }
    for (i, &o) in offsets.iter().enumerate() {
        let out = &mut bytes[i * size..(i + 1) * size];
        readable[i] = space::read(system, space, start + u64::from(o), out).is_ok();
    }
    Current::Values { bytes, readable }
}

fn value_type(kind: i32, size: u32) -> Result<ValueType, Status> {
    Ok(match proto::ValueKind::try_from(kind).unwrap_or(proto::ValueKind::ValueInt) {
        proto::ValueKind::ValueInt => match size {
            0 => ValueType::Int(4),
            1 | 2 | 4 | 8 => ValueType::Int(size as u8),
            _ => return Err(Status::invalid_argument("integers are 1, 2, 4 or 8 bytes")),
        },
        proto::ValueKind::ValueFloat => ValueType::F32,
        proto::ValueKind::ValueDouble => ValueType::F64,
        proto::ValueKind::ValueString => ValueType::String,
        proto::ValueKind::ValueBytes => ValueType::Bytes,
    })
}

fn kind_to_wire(value_type: ValueType) -> proto::ValueKind {
    match value_type {
        ValueType::Int(_) => proto::ValueKind::ValueInt,
        ValueType::F32 => proto::ValueKind::ValueFloat,
        ValueType::F64 => proto::ValueKind::ValueDouble,
        ValueType::String => proto::ValueKind::ValueString,
        ValueType::Bytes => proto::ValueKind::ValueBytes,
    }
}

fn compare(compare: i32) -> Compare {
    use proto::Compare as W;
    match W::try_from(compare).unwrap_or(W::Exact) {
        W::Exact => Compare::Exact,
        W::Not => Compare::Not,
        W::Greater => Compare::Greater,
        W::Less => Compare::Less,
        W::Between => Compare::Between,
        W::Unknown => Compare::Unknown,
        W::Changed => Compare::Changed,
        W::Unchanged => Compare::Unchanged,
        W::Increased => Compare::Increased,
        W::Decreased => Compare::Decreased,
        W::IncreasedBy => Compare::IncreasedBy,
        W::DecreasedBy => Compare::DecreasedBy,
    }
}

fn scan_error(e: scan::ScanError) -> Status {
    Status::invalid_argument(e.0)
}

fn millis(since: Instant) -> u32 {
    since.elapsed().as_millis().min(u128::from(u32::MAX)) as u32
}

fn info(id: u32, s: &Session) -> proto::ScanInfo {
    proto::ScanInfo {
        id,
        count: s.set.count() as u64,
        scans: s.set.scans(),
        can_undo: s.undo.is_some(),
        space: space_to_wire(s.space).into(),
        kind: kind_to_wire(s.set.value_type()).into(),
        size: s.set.size() as u32,
        signed: s.set.signed(),
        field: s.field,
        millis: s.millis,
    }
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, Status> {
    tokio::task::spawn_blocking(work).await.map_err(|e| Status::internal(format!("worker: {e}")))
}

fn chain_to_wire(chain: &Chain, leads_to: Option<u32>) -> proto::PointerChain {
    proto::PointerChain { base: chain.base, offsets: chain.offsets.clone(), leads_to }
}

/// The word at physical `at` in EE main RAM.
fn ram_word(system: &mut System, at: u32) -> Option<u32> {
    let mut word = [0; 4];
    space::read(system, AddressSpace::EeRam, u64::from(at), &mut word).ok()?;
    Some(u32::from_le_bytes(word))
}

impl Service {
    async fn scan_info(&self, id: u32) -> Reply<proto::ScanInfo> {
        let session = self.shared.search.session(id)?;
        let reply = info(id, &*session.lock().await);
        Ok(Response::new(reply))
    }
}

#[tonic::async_trait]
impl Search for Service {
    async fn new_scan(&self, request: Request<proto::NewScanRequest>) -> Reply<proto::ScanInfo> {
        let r = request.into_inner();
        let space = memory_space(r.space, AddressSpace::EeRam)?;
        let query = Query::parse(
            value_type(r.kind, r.size)?,
            r.signed,
            r.hex,
            compare(r.compare),
            &r.value,
            &r.value2,
        )
        .map_err(scan_error)?;
        let id = self.scan_start(space, r.start, r.end, query, r.step as usize).await?;
        self.scan_info(id).await
    }

    async fn next_scan(&self, request: Request<proto::NextScanRequest>) -> Reply<proto::ScanInfo> {
        let r = request.into_inner();
        let (hex, how) = (r.hex, compare(r.compare));
        self.scan_next(r.id, |value_type, signed| {
            Query::parse(value_type, signed, hex, how, &r.value, &r.value2)
        })
        .await?;
        self.scan_info(r.id).await
    }

    async fn undo_scan(&self, request: Request<proto::ScanRef>) -> Reply<proto::ScanInfo> {
        let id = request.into_inner().id;
        self.scan_undo(id).await?;
        self.scan_info(id).await
    }

    async fn scan_results(
        &self,
        request: Request<proto::ScanResultsRequest>,
    ) -> Reply<proto::ScanResultsPage> {
        let r = request.into_inner();
        let limit = if r.limit == 0 { DEFAULT_PAGE } else { r.limit.min(MAX_PAGE) } as usize;
        let (rows, set) = self.scan_page(r.id, r.from as usize, limit, r.current).await?;
        let results = rows
            .into_iter()
            .map(|(address, previous, now)| proto::ScanResult {
                address,
                previous_text: set.format(&previous),
                previous,
                current_text: now.as_deref().map(|b| set.format(b)).unwrap_or_default(),
                current: now.unwrap_or_default(),
            })
            .collect();
        Ok(Response::new(proto::ScanResultsPage { results, count: set.count() as u64 }))
    }

    async fn end_scan(&self, request: Request<proto::ScanRef>) -> Reply<Empty> {
        self.scan_end(request.into_inner().id)?;
        Ok(Response::new(Empty {}))
    }

    async fn list_scans(&self, _: Request<Empty>) -> Reply<proto::ScanList> {
        let sessions: Vec<_> =
            lock(&self.shared.search.scans).iter().map(|(&id, s)| (id, Arc::clone(s))).collect();
        let mut scans = Vec::with_capacity(sessions.len());
        for (id, session) in sessions {
            scans.push(info(id, &*session.lock().await));
        }
        Ok(Response::new(proto::ScanList { scans }))
    }

    async fn find_pointers(
        &self,
        request: Request<proto::FindPointersRequest>,
    ) -> Reply<proto::PointerChains> {
        let r = request.into_inner();
        let target = address::normalize(r.target, false);
        let scan = PointerScan {
            max_depth: if r.max_depth == 0 { 4 } else { r.max_depth.min(MAX_DEPTH) } as usize,
            max_offset: if r.max_offset == 0 { 0x1000 } else { r.max_offset },
            bases: if r.base_start == 0 && r.base_end == 0 {
                PointerScan::default().bases
            } else {
                r.base_start..r.base_end
            },
            limit: if r.limit == 0 { 1000 } else { r.limit.min(MAX_CHAINS) } as usize,
            aligned: !r.unaligned,
            ..PointerScan::default()
        };
        let started = Instant::now();
        let limit = scan.limit;
        let chains = self.pointer_chains(target, scan).await?;
        Ok(Response::new(proto::PointerChains {
            limited: chains.len() >= limit,
            chains: chains.iter().map(|c| chain_to_wire(c, None)).collect(),
            millis: millis(started),
        }))
    }

    async fn check_pointers(
        &self,
        request: Request<proto::CheckPointersRequest>,
    ) -> Reply<proto::PointerChains> {
        let r = request.into_inner();
        let target = r.target.map(|t| address::normalize(t, false));
        let chains: Vec<Chain> =
            r.chains.into_iter().map(|c| Chain { base: c.base, offsets: c.offsets }).collect();
        let started = Instant::now();
        let checked = self
            .host
            .call(move |system, _| {
                chains
                    .into_iter()
                    .filter_map(|chain| {
                        let leads_to = pointers::resolve(&chain, |a| ram_word(system, a));
                        let keep = target.is_none_or(|t| leads_to == Some(t));
                        keep.then(|| chain_to_wire(&chain, leads_to))
                    })
                    .collect::<Vec<_>>()
            })
            .await?;
        Ok(Response::new(proto::PointerChains {
            chains: checked,
            limited: false,
            millis: millis(started),
        }))
    }
}

fn snapshot_info(m: &SnapshotMeta) -> proto::SnapshotInfo {
    proto::SnapshotInfo {
        id: m.id,
        name: m.name.clone(),
        space: space_to_wire(m.space).into(),
        size: m.size,
        field: m.field,
    }
}

#[tonic::async_trait]
impl Snapshots for Service {
    async fn take(
        &self,
        request: Request<proto::TakeSnapshotRequest>,
    ) -> Reply<proto::SnapshotInfo> {
        let r = request.into_inner();
        let space = memory_space(r.space, AddressSpace::EeRam)?;
        let reply = snapshot_info(&self.take_snapshot(r.name, space).await?);
        Ok(Response::new(reply))
    }

    async fn list(&self, _: Request<Empty>) -> Reply<proto::SnapshotList> {
        let snapshots = self.snapshots().iter().map(snapshot_info).collect();
        Ok(Response::new(proto::SnapshotList { snapshots }))
    }

    async fn drop(&self, request: Request<proto::SnapshotRef>) -> Reply<Empty> {
        self.drop_snapshot(request.into_inner().id)?;
        Ok(Response::new(Empty {}))
    }

    async fn diff(&self, request: Request<proto::DiffRequest>) -> Reply<proto::DiffReply> {
        let r = request.into_inner();
        let unit = if r.unit == 0 { 4 } else { r.unit as usize };
        let limit = if r.limit == 0 { DEFAULT_SPANS } else { r.limit.min(MAX_SPANS) } as usize;
        let (_, spans, next) =
            self.diff_snapshots(r.before, r.after, unit, r.from as usize, limit).await?;
        Ok(Response::new(proto::DiffReply {
            spans: spans
                .into_iter()
                .map(|c| proto::DiffSpan {
                    offset: c.offset as u64,
                    length: c.length as u32,
                    before: c.before,
                    after: c.after,
                })
                .collect(),
            next,
        }))
    }

    async fn history(&self, request: Request<proto::HistoryRequest>) -> Reply<proto::HistoryReply> {
        let r = request.into_inner();
        let space = memory_space(r.space, AddressSpace::EeRam)?;
        let values = self
            .snapshot_history(space, r.offset as usize, r.length as usize)
            .into_iter()
            .map(|(m, data)| proto::HistoryValue {
                snapshot: m.id,
                name: m.name,
                field: m.field,
                data,
            })
            .collect();
        Ok(Response::new(proto::HistoryReply { values }))
    }
}

/// `Memory.Watch`: samples the items every interval and sends what changed.
pub(crate) fn watch(
    service: &Service,
    request: proto::WatchRequest,
) -> Result<ReceiverStream<Result<proto::WatchUpdate, Status>>, Status> {
    if request.items.len() > MAX_WATCH_ITEMS {
        return Err(Status::invalid_argument(format!("at most {MAX_WATCH_ITEMS} items")));
    }
    let items = request
        .items
        .iter()
        .map(|i| {
            if i.length > MAX_WATCH_BYTES {
                return Err(Status::invalid_argument(format!(
                    "items are at most {MAX_WATCH_BYTES} bytes"
                )));
            }
            Ok((space_from_wire(i.space)?, i.offset, i.length as usize))
        })
        .collect::<Result<Vec<_>, Status>>()?;
    let items = Arc::new(items);
    let interval = match request.interval_ms {
        0 => DEFAULT_WATCH_MS,
        ms => ms.max(MIN_WATCH_MS),
    };
    let (sender, receiver) = mpsc::channel(16);
    let (host, shared) = (service.host.clone(), Arc::clone(&service.shared));
    tokio::spawn(async move {
        let mut last: Vec<Option<Vec<u8>>> = vec![None; items.len()];
        let mut ticks = tokio::time::interval(Duration::from_millis(u64::from(interval)));
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            ticks.tick().await;
            if sender.is_closed() {
                return;
            }
            let reading = Arc::clone(&items);
            let Ok(now) = host
                .call(move |system, _| {
                    reading
                        .iter()
                        .map(|&(space, offset, len)| {
                            let mut data = vec![0; len];
                            // A read stops at unmapped memory: keep what was read.
                            let read = match space::read(system, space, offset, &mut data) {
                                Ok(()) => len,
                                Err(space::MemoryError::Unmapped { offset: stop }) => {
                                    (stop - offset) as usize
                                }
                                Err(_) => 0,
                            };
                            data.truncate(read);
                            data
                        })
                        .collect::<Vec<_>>()
                })
                .await
            else {
                return;
            };
            let values: Vec<proto::WatchValue> = now
                .into_iter()
                .enumerate()
                .filter_map(|(i, data)| {
                    let changed = last[i].as_ref() != Some(&data);
                    changed.then(|| {
                        last[i] = Some(data.clone());
                        proto::WatchValue { item: i as u32, data }
                    })
                })
                .collect();
            if values.is_empty() {
                continue;
            }
            let field = shared.fields.load(std::sync::atomic::Ordering::Relaxed);
            if sender.send(Ok(proto::WatchUpdate { field, values })).await.is_err() {
                return;
            }
        }
    });
    Ok(ReceiverStream::new(receiver))
}
