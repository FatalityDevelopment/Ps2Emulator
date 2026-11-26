//! Handing requests to the emulation thread.
//!
//! The gRPC handlers run on the server's runtime; the system lives on the
//! emulation thread. A handler wraps its work in a [`Job`], queues it and
//! awaits the result, which the emulation thread produces the next time it
//! calls [`crate::Server::serve`].

use std::sync::{
    Arc,
    atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering},
    mpsc::Sender,
};

use ps2_debug::Debugger;
use ps2_system::System;
use tokio::sync::{broadcast, oneshot, watch};
use tonic::Status;

use crate::{
    analysis::AnalysisState, devices::DeviceState, proto, search::SearchState, trace::TraceState,
};

/// Work for the emulation thread.
pub(crate) type Job = Box<dyn FnOnce(&mut System, &mut Debugger) + Send>;

/// State shared by the handlers and the emulation thread.
pub(crate) struct Shared {
    pub(crate) events: broadcast::Sender<proto::Event>,
    pub(crate) console: broadcast::Sender<proto::ConsoleText>,
    pub(crate) frames: watch::Sender<Option<Arc<proto::FrameImage>>>,
    /// Open `Frames` streams; frames are only captured while there are some.
    pub(crate) frame_subscribers: AtomicUsize,
    pub(crate) next_client: AtomicU32,
    pub(crate) fields: AtomicU64,
    /// Symbols and code indexes (no emulation state).
    pub(crate) analysis: AnalysisState,
    /// Scan sessions and snapshots.
    pub(crate) search: SearchState,
    /// Running and stopped traces.
    pub(crate) traces: TraceState,
    /// Patches and held pad input.
    pub(crate) devices: DeviceState,
}

impl Shared {
    pub(crate) fn new() -> Self {
        Self {
            events: broadcast::channel(4096).0,
            console: broadcast::channel(1024).0,
            frames: watch::channel(None).0,
            frame_subscribers: AtomicUsize::new(0),
            next_client: AtomicU32::new(1),
            fields: AtomicU64::new(0),
            analysis: AnalysisState::new(),
            search: SearchState::default(),
            traces: TraceState::default(),
            devices: DeviceState::default(),
        }
    }
}

/// The handlers' side of the job queue.
#[derive(Clone)]
pub(crate) struct Host {
    pub(crate) jobs: Sender<Job>,
    /// Jobs queued and not yet taken, so the emulation thread can shorten
    /// its slices while someone waits.
    pub(crate) pending: Arc<AtomicUsize>,
}

impl Host {
    /// Runs `work` on the emulation thread and returns its result.
    pub(crate) async fn call<R: Send + 'static>(
        &self,
        work: impl FnOnce(&mut System, &mut Debugger) -> R + Send + 'static,
    ) -> Result<R, Status> {
        let (reply, result) = oneshot::channel();
        self.pending.fetch_add(1, Ordering::Relaxed);
        let job: Job = Box::new(move |system, debugger| {
            // The client may have gone; its answer is then not needed.
            let _ = reply.send(work(system, debugger));
        });
        if self.jobs.send(job).is_err() {
            self.pending.fetch_sub(1, Ordering::Relaxed);
            return Err(stopped());
        }
        result.await.map_err(|_| stopped())
    }
}

fn stopped() -> Status {
    Status::unavailable("the emulator has stopped")
}
