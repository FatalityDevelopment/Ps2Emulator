//! The Search and Snapshots services and `Memory.Watch`, over a real
//! socket: a value narrowed down, a pointer chain to it found and checked
//! again after the "game" moved it, memory compared across snapshots.

mod common;

use std::time::Duration;

use common::Emulator;
use ps2_debug_server::proto::{
    self, AddressSpace, Compare, Empty, ValueKind, memory_client::MemoryClient,
    search_client::SearchClient, snapshots_client::SnapshotsClient,
};
use tokio_stream::StreamExt;
use tonic::Code;

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap()
}

async fn write(memory: &mut MemoryClient<tonic::transport::Channel>, at: u64, value: u32) {
    let request = proto::WriteRequest {
        space: AddressSpace::EeRam.into(),
        offset: at,
        data: value.to_le_bytes().to_vec(),
    };
    memory.write(request).await.unwrap();
}

#[test]
fn a_value_is_narrowed_down_and_found_again_through_pointers() {
    let emulator = Emulator::start(false);
    runtime().block_on(async {
        let channel =
            tonic::transport::Endpoint::new(emulator.url()).unwrap().connect().await.unwrap();
        let mut memory = MemoryClient::new(channel.clone());
        let mut search = SearchClient::new(channel.clone());

        // Two places hold 100 (health, and something else).
        write(&mut memory, 0x30000, 100).await;
        write(&mut memory, 0x30100, 100).await;
        let first = proto::NewScanRequest {
            space: AddressSpace::EeRam.into(),
            start: 0x30000,
            end: 0x31000,
            kind: ValueKind::ValueInt.into(),
            size: 4,
            compare: Compare::Exact.into(),
            value: "100".into(),
            ..Default::default()
        };
        let scan = search.new_scan(first).await.unwrap().into_inner();
        assert_eq!((scan.count, scan.scans, scan.can_undo), (2, 1, false));

        // Health drops by 10.
        write(&mut memory, 0x30000, 90).await;
        let next = proto::NextScanRequest {
            id: scan.id,
            compare: Compare::DecreasedBy.into(),
            value: "10".into(),
            ..Default::default()
        };
        let scan = search.next_scan(next).await.unwrap().into_inner();
        assert_eq!((scan.count, scan.scans, scan.can_undo), (1, 2, true));
        let page = proto::ScanResultsRequest { id: scan.id, current: true, ..Default::default() };
        let page = search.scan_results(page).await.unwrap().into_inner();
        assert_eq!(page.results.len(), 1);
        let hit = &page.results[0];
        assert_eq!(
            (hit.address, hit.previous_text.as_str(), hit.current_text.as_str()),
            (0x30000, "90", "90")
        );

        let undone = search.undo_scan(proto::ScanRef { id: scan.id }).await.unwrap().into_inner();
        assert_eq!((undone.count, undone.can_undo), (2, false));
        let relative =
            proto::NewScanRequest { compare: Compare::Changed.into(), ..Default::default() };
        assert_eq!(search.new_scan(relative).await.unwrap_err().code(), Code::InvalidArgument);
        assert_eq!(search.list_scans(Empty {}).await.unwrap().into_inner().scans.len(), 1);
        search.end_scan(proto::ScanRef { id: scan.id }).await.unwrap();
        let gone =
            search.scan_results(proto::ScanResultsRequest { id: scan.id, ..Default::default() });
        assert_eq!(gone.await.unwrap_err().code(), Code::NotFound);

        // Static 0x100010 -> object 0x180000, +0x20 -> stats 0x190000, +0x8 health.
        write(&mut memory, 0x10_0010, 0x8018_0000).await;
        write(&mut memory, 0x18_0020, 0x0019_0000).await;
        let find = proto::FindPointersRequest {
            target: 0x8019_0008,
            base_start: 0x10_0000,
            base_end: 0x11_0000,
            ..Default::default()
        };
        let found = search.find_pointers(find).await.unwrap().into_inner();
        let chain =
            proto::PointerChain { base: 0x10_0010, offsets: vec![0x20, 0x8], leads_to: None };
        assert_eq!(found.chains, std::slice::from_ref(&chain));

        // The game moves the object: the chain still leads to health.
        write(&mut memory, 0x10_0010, 0x001a_0000).await;
        write(&mut memory, 0x1a_0020, 0x001b_0000).await;
        let check =
            proto::CheckPointersRequest { chains: vec![chain.clone()], target: Some(0x001b_0008) };
        let checked = search.check_pointers(check).await.unwrap().into_inner();
        assert_eq!(checked.chains.len(), 1);
        assert_eq!(checked.chains[0].leads_to, Some(0x001b_0008));
        let stale = proto::CheckPointersRequest { chains: vec![chain], target: Some(0x0019_0008) };
        assert!(search.check_pointers(stale).await.unwrap().into_inner().chains.is_empty());
    });
}

/// The next watch update, within 10 s.
async fn next(updates: &mut tonic::Streaming<proto::WatchUpdate>) -> proto::WatchUpdate {
    let update = tokio::time::timeout(Duration::from_secs(10), updates.next());
    update.await.expect("an update within 10 s").unwrap().unwrap()
}

#[test]
fn snapshots_compare_and_watches_follow_memory() {
    let emulator = Emulator::start(false);
    runtime().block_on(async {
        let channel =
            tonic::transport::Endpoint::new(emulator.url()).unwrap().connect().await.unwrap();
        let mut memory = MemoryClient::new(channel.clone());
        let mut snapshots = SnapshotsClient::new(channel.clone());

        write(&mut memory, 0x40000, 1).await;
        let take = |name: &str| proto::TakeSnapshotRequest { name: name.into(), space: 0 };
        let before = snapshots.take(take("before")).await.unwrap().into_inner();
        assert_eq!(before.size, 32 << 20);
        write(&mut memory, 0x40000, 2).await;
        write(&mut memory, 0x40004, 3).await;
        let after = snapshots.take(take("after")).await.unwrap().into_inner();

        let diff =
            proto::DiffRequest { before: before.id, after: Some(after.id), ..Default::default() };
        let spans = snapshots.diff(diff).await.unwrap().into_inner();
        let span =
            spans.spans.iter().find(|s| s.offset == 0x40000).expect("the words written differ");
        assert_eq!(
            (span.length, &span.before[..4], &span.after[4..8]),
            (8, &[1, 0, 0, 0][..], &[3, 0, 0, 0][..])
        );
        let live = proto::DiffRequest {
            before: after.id,
            after: None,
            from: 0x40000,
            limit: 1,
            ..Default::default()
        };
        let spans = snapshots.diff(live).await.unwrap().into_inner();
        assert!(spans.spans.iter().all(|s| s.offset != 0x40000), "memory now is as at the second");

        let history = proto::HistoryRequest { space: 0, offset: 0x40000, length: 4 };
        let values = snapshots.history(history).await.unwrap().into_inner().values;
        let seen: Vec<(&str, u8)> = values.iter().map(|v| (v.name.as_str(), v.data[0])).collect();
        assert_eq!(seen, [("before", 1), ("after", 2)]);
        snapshots.drop(proto::SnapshotRef { id: before.id }).await.unwrap();
        assert_eq!(snapshots.list(Empty {}).await.unwrap().into_inner().snapshots.len(), 1);

        let item =
            proto::WatchItem { space: AddressSpace::EeRam.into(), offset: 0x40000, length: 4 };
        let request = proto::WatchRequest { items: vec![item], interval_ms: 16 };
        let mut updates = memory.watch(request).await.unwrap().into_inner();
        let first = next(&mut updates).await;
        assert_eq!(first.values[0].data, 2u32.to_le_bytes());
        write(&mut memory, 0x40000, 7).await;
        let changed = next(&mut updates).await;
        assert_eq!(changed.values[0].data, 7u32.to_le_bytes(), "only changes follow");
    });
}
