//! The server: its runtime thread, and the emulation thread's side of the
//! job queue and the push channels.

use std::{
    io,
    net::{SocketAddr, TcpListener},
    sync::{
        Arc, PoisonError,
        atomic::{AtomicUsize, Ordering},
        mpsc::{Receiver, RecvTimeoutError, channel},
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

use ps2_debug::Debugger;
use ps2_system::System;
use tokio::sync::oneshot;
use tonic::{service::Routes, transport::server::TcpIncoming};

use crate::{
    cdp::modules::{MODULE_CHECK_FIELDS, module_id},
    cdp_proto, convert,
    host::{Host, Job, Shared},
    proto::{self, console_text::Source},
    service::Service,
    transport::{self, ExtraRoutes},
};

/// Protocol version reported by `Hello`.
pub const PROTOCOL_VERSION: u32 = 1;
/// Largest request or reply message (a whole main RAM read fits).
pub const MAX_MESSAGE_BYTES: usize = 64 << 20;
/// How long open streams may hold up stopping the server.
const SHUTDOWN_GRACE: Duration = Duration::from_millis(500);

/// A running debug server.
pub struct Server {
    jobs: Receiver<Job>,
    pending: Arc<AtomicUsize>,
    shared: Arc<Shared>,
    addr: SocketAddr,
    shutdown: Option<oneshot::Sender<()>>,
    thread: Option<JoinHandle<()>>,
    /// When the last request was served.
    last_request: Option<Instant>,
}

impl std::fmt::Debug for Server {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Server").field("addr", &self.addr).finish_non_exhaustive()
    }
}

impl Server {
    /// Starts serving on `addr` (port 0 picks a free port; see
    /// [`Server::local_addr`]). Fails if the address cannot be bound.
    pub fn start(addr: SocketAddr) -> io::Result<Self> {
        Self::start_with(addr, None)
    }

    /// Like [`Server::start`], also serving the HTTP routes `extra` builds
    /// (the MCP endpoint) on the same port. With them, HTTP/1.1 is accepted
    /// besides gRPC's HTTP/2.
    pub fn start_with(addr: SocketAddr, extra: Option<ExtraRoutes>) -> io::Result<Self> {
        let listener = TcpListener::bind(addr)?;
        listener.set_nonblocking(true)?;
        let addr = listener.local_addr()?;
        let (jobs_in, jobs) = channel();
        let pending = Arc::new(AtomicUsize::new(0));
        let shared = Arc::new(Shared::new());
        let service = Service {
            host: Host { jobs: jobs_in, pending: Arc::clone(&pending) },
            shared: Arc::clone(&shared),
        };
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
        let (shutdown, stop) = oneshot::channel::<()>();
        let thread = std::thread::Builder::new().name("debug-server".into()).spawn(move || {
            runtime.block_on(async move {
                let listener = match tokio::net::TcpListener::from_std(listener) {
                    Ok(listener) => listener,
                    Err(error) => {
                        eprintln!("debug server: {error}");
                        return;
                    }
                };
                let incoming = TcpIncoming::from(listener).with_nodelay(Some(true));
                let grpc = service.routes();
                let http1 = extra.is_some();
                let routes = match extra {
                    Some(extra) => {
                        let local = transport::in_process(grpc.clone());
                        Routes::from(grpc.into_axum_router().merge(extra(local, addr)))
                    }
                    None => grpc,
                };
                let (finish, finished) = oneshot::channel::<()>();
                let router =
                    tonic::transport::Server::builder().accept_http1(http1).add_routes(routes);
                let served = tokio::spawn(router.serve_with_incoming_shutdown(incoming, async {
                    let _ = finished.await;
                }));
                let _ = stop.await;
                let _ = finish.send(());
                // Open streams (events, frames) would keep a graceful
                // shutdown waiting; they are cut after a short grace.
                if let Ok(Ok(Err(error))) = tokio::time::timeout(SHUTDOWN_GRACE, served).await {
                    eprintln!("debug server: {error}");
                }
            });
            runtime.shutdown_background();
        })?;
        Ok(Self {
            jobs,
            pending,
            shared,
            addr,
            shutdown: Some(shutdown),
            thread: Some(thread),
            last_request: None,
        })
    }

    /// Where the server listens.
    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    /// Whether a request is waiting to be served.
    pub fn pending(&self) -> bool {
        self.pending.load(Ordering::Relaxed) != 0
    }

    /// Whether a request was served within `window`, or one is waiting: a
    /// client is active and more requests are likely.
    pub fn active(&self, window: Duration) -> bool {
        self.pending() || self.last_request.is_some_and(|at| at.elapsed() < window)
    }

    /// Runs every waiting request, then publishes the debugger's events.
    pub fn serve(&mut self, system: &mut System, debugger: &mut Debugger) {
        while let Ok(job) = self.jobs.try_recv() {
            self.run(job, system, debugger);
        }
        self.publish_events(debugger);
    }

    /// Like [`Server::serve`], first waiting up to `timeout` for a request
    /// (while paused, so a paused emulator answers at once without
    /// spinning).
    pub fn serve_waiting(
        &mut self,
        system: &mut System,
        debugger: &mut Debugger,
        timeout: Duration,
    ) {
        match self.jobs.recv_timeout(timeout) {
            Ok(job) => self.run(job, system, debugger),
            Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => {}
        }
        self.serve(system, debugger);
    }

    fn run(&mut self, job: Job, system: &mut System, debugger: &mut Debugger) {
        self.pending.fetch_sub(1, Ordering::Relaxed);
        job(system, debugger);
        self.last_request = Some(Instant::now());
    }

    /// Sends the debugger's waiting events to `Events` subscribers.
    pub fn publish_events(&self, debugger: &mut Debugger) {
        for event in debugger.events().drain() {
            // No subscriber is not an error.
            let _ = self.shared.events.send(convert::event_to_wire(event));
        }
    }

    /// Sends console text to `Console` subscribers, and keeps the recent
    /// text for later ones.
    pub fn console(&self, iop: bool, text: &[u8]) {
        if text.is_empty() {
            return;
        }
        let source = if iop { Source::Iop } else { Source::Ee };
        let text = proto::ConsoleText { source: source.into(), text: text.to_vec() };
        let mut history =
            self.shared.console_history.lock().unwrap_or_else(PoisonError::into_inner);
        history.push(&text);
        if self.shared.console.receiver_count() != 0 {
            let _ = self.shared.console.send(text);
        }
    }

    /// Applies what clients set up for every field (held pad input,
    /// patches); called at the start of each field.
    pub fn field_start(&self, system: &mut System) {
        self.shared.devices.field_start(system);
    }

    /// Counts a finished field and, while `Frames` streams are open, asks
    /// for the displayed frame and sends them the latest one ready (the
    /// GS renderer's thread finishes a frame while the next field runs, so
    /// a frame's `field` is the one it was sent in). While clients follow events,
    /// now and then reports IOP modules loaded and unloaded.
    pub fn field_done(&self, system: &mut System) {
        let field = self.shared.fields.fetch_add(1, Ordering::Relaxed) + 1;
        if field % MODULE_CHECK_FIELDS == 0 {
            self.check_modules(system);
        }
        self.send_audio(system, field);
        if self.shared.frame_subscribers.load(Ordering::Relaxed) == 0 {
            return;
        }
        system.bus.graphics.present();
        let seen = self.shared.frame_seen.load(Ordering::Relaxed);
        let Some((number, frame)) = system.bus.graphics.presented_after(seen) else { return };
        self.shared.frame_seen.store(number, Ordering::Relaxed);
        if let Some(frame) = frame {
            let image = proto::FrameImage {
                width: frame.width,
                height: frame.height,
                rgba: frame.rgba,
                field,
            };
            self.shared.frames.send_replace(Some(Arc::new(image)));
        }
    }

    fn check_modules(&self, system: &mut System) {
        let mut watch = self.shared.module_watch.lock().unwrap_or_else(PoisonError::into_inner);
        if self.shared.modules.receiver_count() == 0 {
            watch.reset();
            return;
        }
        let ids =
            ps2_debug::os::iop_modules(system).iter().map(|m| module_id(&m.name, m.text)).collect();
        for event in watch.check(ids) {
            let _ = self.shared.modules.send(event);
        }
    }

    /// Says how the GS draws ("GPU · <device>", "CPU"), for `Target.Describe`;
    /// the first call wins.
    pub fn set_renderer(&self, renderer: String) {
        let _ = self.shared.renderer.set(renderer);
    }

    /// The files of the cards in the memory card slots: set the one given at
    /// launch, and save each card to its current file on exit (clients can
    /// swap cards).
    pub fn memcard_paths(&self) -> crate::MemcardPaths {
        self.shared.memcards.clone()
    }

    /// Sends what the SPU2 played since the last field to the clients that
    /// listen.
    fn send_audio(&self, system: &mut System, field: u64) {
        let spu2 = &mut system.bus.spu2;
        spu2.listen(self.shared.audio.receiver_count() > 0);
        let samples = spu2.take_output();
        if !samples.is_empty() {
            let _ = self.shared.audio.send(cdp_proto::AudioChunk {
                sample_rate: ps2_spu2::SAMPLE_RATE,
                channels: 2,
                pcm: samples.iter().flat_map(|sample| sample.to_le_bytes()).collect(),
                frame: field,
            });
        }
    }

    /// Fields counted by [`Server::field_done`].
    pub fn fields(&self) -> u64 {
        self.shared.fields.load(Ordering::Relaxed)
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(());
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}
