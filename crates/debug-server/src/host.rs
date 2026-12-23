//! Handing requests to the emulation thread.
//!
//! The gRPC handlers run on the server's runtime; the system lives on the
//! emulation thread. A handler wraps its work in a [`Job`], queues it and
//! awaits the result, which the emulation thread produces the next time it
//! calls [`crate::Server::serve`].

use std::{
    collections::VecDeque,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering},
        mpsc::Sender,
    },
};

use ps2_debug::Debugger;
use ps2_system::System;
use tokio::sync::{broadcast, oneshot, watch};
use tonic::Status;

use crate::{
    analysis::AnalysisState, cdp::modules::ModuleWatch, cdp_proto, devices::DeviceState, proto,
    search::SearchState, trace::TraceState,
};

/// Work for the emulation thread.
pub(crate) type Job = Box<dyn FnOnce(&mut System, &mut Debugger) + Send>;

/// State shared by the handlers and the emulation thread.
pub(crate) struct Shared {
    pub(crate) events: broadcast::Sender<proto::Event>,
    pub(crate) console: broadcast::Sender<proto::ConsoleText>,
    /// IOP modules loaded and unloaded, for CDP's `Events`.
    pub(crate) modules: broadcast::Sender<cdp_proto::ModuleEvent>,
    /// The module list last seen, to tell what changed.
    pub(crate) module_watch: Mutex<ModuleWatch>,
    /// Recent console text, for `Console` with a backlog. Held while text
    /// is sent, so a new subscriber sees each text once.
    pub(crate) console_history: Mutex<ConsoleHistory>,
    pub(crate) frames: watch::Sender<Option<Arc<proto::FrameImage>>>,
    /// Open `Frames` streams; frames are only captured while there are some.
    pub(crate) frame_subscribers: AtomicUsize,
    /// The number of the last presented frame sent to `frames`
    /// (`ps2_gs::Gs::presented_after`).
    pub(crate) frame_seen: AtomicU64,
    /// The game's sound, a chunk each field; the SPU2 only keeps what it
    /// plays while there are subscribers.
    pub(crate) audio: broadcast::Sender<cdp_proto::AudioChunk>,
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
    /// The files of the cards in the memory card slots.
    pub(crate) memcards: crate::cdp::storage::MemcardPaths,
    /// A hard disk bay was fitted through `Expansions.Set` (it shows the
    /// hard disk slot before an image is in it).
    pub(crate) hdd_fitted: std::sync::atomic::AtomicBool,
    /// CDP's save state slots.
    pub(crate) states: crate::cdp::states::Slots,
    /// How the GS draws, as `Target.Describe` reports it (set at launch).
    pub(crate) renderer: std::sync::OnceLock<String>,
}

impl Shared {
    pub(crate) fn new() -> Self {
        Self {
            events: broadcast::channel(4096).0,
            console: broadcast::channel(1024).0,
            modules: broadcast::channel(256).0,
            module_watch: Mutex::default(),
            console_history: Mutex::default(),
            frames: watch::channel(None).0,
            frame_subscribers: AtomicUsize::new(0),
            frame_seen: AtomicU64::new(0),
            audio: broadcast::channel(64).0,
            next_client: AtomicU32::new(1),
            fields: AtomicU64::new(0),
            analysis: AnalysisState::new(),
            search: SearchState::default(),
            traces: TraceState::default(),
            devices: DeviceState::default(),
            memcards: crate::cdp::storage::MemcardPaths::default(),
            hdd_fitted: std::sync::atomic::AtomicBool::new(false),
            states: crate::cdp::states::Slots::default(),
            renderer: std::sync::OnceLock::new(),
        }
    }
}

/// Console text kept for late subscribers.
const CONSOLE_HISTORY_BYTES: usize = 64 << 10;

/// The last [`CONSOLE_HISTORY_BYTES`] of console text, consecutive text from
/// one source joined.
#[derive(Default)]
pub(crate) struct ConsoleHistory {
    texts: VecDeque<proto::ConsoleText>,
    bytes: usize,
}

impl ConsoleHistory {
    pub(crate) fn push(&mut self, text: &proto::ConsoleText) {
        self.bytes += text.text.len();
        match self.texts.back_mut() {
            Some(last) if last.source == text.source => last.text.extend_from_slice(&text.text),
            _ => self.texts.push_back(text.clone()),
        }
        while self.bytes > CONSOLE_HISTORY_BYTES {
            let Some(first) = self.texts.front_mut() else { break };
            let excess = self.bytes - CONSOLE_HISTORY_BYTES;
            if first.text.len() > excess {
                first.text.drain(..excess);
                self.bytes -= excess;
            } else {
                self.bytes -= first.text.len();
                self.texts.pop_front();
            }
        }
    }

    pub(crate) fn texts(&self) -> impl Iterator<Item = &proto::ConsoleText> {
        self.texts.iter()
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::console_text::Source;

    fn text(source: Source, bytes: &[u8]) -> proto::ConsoleText {
        proto::ConsoleText { source: source.into(), text: bytes.to_vec() }
    }

    #[test]
    fn console_history_joins_sources_and_keeps_the_end() {
        let mut history = ConsoleHistory::default();
        history.push(&text(Source::Ee, b"ab"));
        history.push(&text(Source::Ee, b"cd"));
        history.push(&text(Source::Iop, b"ef"));
        let texts: Vec<_> = history.texts().cloned().collect();
        assert_eq!(texts, [text(Source::Ee, b"abcd"), text(Source::Iop, b"ef")]);

        // Past the limit the oldest text goes, part of a text if need be.
        history.push(&text(Source::Ee, &vec![b'x'; CONSOLE_HISTORY_BYTES - 3]));
        let texts: Vec<_> = history.texts().cloned().collect();
        assert_eq!(texts[..2], [text(Source::Ee, b"d"), text(Source::Iop, b"ef")]);
        assert_eq!(texts[2].text.len(), CONSOLE_HISTORY_BYTES - 3);
        assert_eq!(history.bytes, CONSOLE_HISTORY_BYTES);
        // A text longer than the limit keeps its end.
        history.push(&text(Source::Iop, &vec![b'y'; CONSOLE_HISTORY_BYTES + 1]));
        let texts: Vec<_> = history.texts().cloned().collect();
        assert_eq!(texts, [text(Source::Iop, &vec![b'y'; CONSOLE_HISTORY_BYTES])]);
    }
}
