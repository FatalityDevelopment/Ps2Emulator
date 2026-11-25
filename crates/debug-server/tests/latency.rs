//! Measures the protocol's stage-2 gates (docs/codedesigner-analysis.md):
//! round trips of a small read while the emulator runs, and a whole main
//! RAM read. Not run by default; timing depends on the machine:
//!
//! ```sh
//! cargo test --release -p ps2-debug-server --test latency -- --ignored --nocapture
//! PS2_BIOS=<bios.bin> cargo test ...   # boot a real BIOS meanwhile
//! PS2_DEBUG_ADDR=127.0.0.1:28100 cargo test ...   # measure a running `ps2 --debug-server`
//! ```

mod common;

use std::time::{Duration, Instant};

use common::Emulator;
use ps2_debug_server::proto::{
    AddressSpace, Empty, PauseRequest, ReadManyRequest, ReadRequest,
    execution_client::ExecutionClient, memory_client::MemoryClient,
};

const ROUND_TRIPS: usize = 2000;
/// Reads per `ReadMany` measured.
const BATCH: usize = 256;

#[test]
#[ignore = "timing; run with --ignored --nocapture"]
fn round_trips_and_bulk_reads() {
    let external = std::env::var("PS2_DEBUG_ADDR").ok();
    let emulator = external.is_none().then(|| Emulator::start(true));
    let url = match (&external, &emulator) {
        (Some(addr), _) => format!("http://{addr}"),
        (None, Some(emulator)) => emulator.url(),
        (None, None) => unreachable!("one of them is set"),
    };
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    runtime.block_on(async {
        let mut memory = MemoryClient::connect(url.clone())
            .await
            .unwrap()
            .max_decoding_message_size(ps2_debug_server::MAX_MESSAGE_BYTES);
        let small = ReadRequest { space: AddressSpace::EeRam.into(), offset: 0x1000, length: 16 };
        for _ in 0..100 {
            memory.read(small).await.unwrap();
        }
        let mut execution = ExecutionClient::connect(url.clone()).await.unwrap();
        for state in ["running", "paused"] {
            if state == "paused" {
                execution.pause(PauseRequest { client: 0 }).await.unwrap();
            }
            let mut times: Vec<Duration> = Vec::with_capacity(ROUND_TRIPS);
            for _ in 0..ROUND_TRIPS {
                let start = Instant::now();
                memory.read(small).await.unwrap();
                times.push(start.elapsed());
            }
            times.sort();
            let at = |q: f64| times[((times.len() - 1) as f64 * q) as usize];
            println!(
                "16-byte read round trip while {state}: p50 {:?}, p90 {:?}, p99 {:?}",
                at(0.5),
                at(0.9),
                at(0.99)
            );
        }
        execution.resume(Empty {}).await.unwrap();

        // A memory view's worth of small reads in one round trip.
        let batch = ReadManyRequest {
            reads: (0..BATCH as u64)
                .map(|k| ReadRequest {
                    space: AddressSpace::EeRam.into(),
                    offset: 0x1000 + 64 * k,
                    length: 16,
                })
                .collect(),
        };
        let mut times: Vec<Duration> = Vec::with_capacity(ROUND_TRIPS / 4);
        for _ in 0..ROUND_TRIPS / 4 {
            let start = Instant::now();
            let replies = memory.read_many(batch.clone()).await.unwrap().into_inner().replies;
            assert_eq!(replies.len(), BATCH);
            times.push(start.elapsed());
        }
        times.sort();
        let p50 = times[times.len() / 2];
        println!(
            "ReadMany of {BATCH} 16-byte reads while running: p50 {p50:?} ({:?} per read)",
            p50 / BATCH as u32
        );

        let whole = ReadRequest { space: AddressSpace::EeRam.into(), offset: 0, length: 32 << 20 };
        let mut best = Duration::MAX;
        for _ in 0..5 {
            let start = Instant::now();
            let reply = memory.read(whole).await.unwrap().into_inner();
            assert_eq!(reply.data.len(), 32 << 20);
            best = best.min(start.elapsed());
        }
        println!("32 MiB main RAM read: best of 5 {best:?}");
    });
}
