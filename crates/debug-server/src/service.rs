//! The gRPC services: each request is checked, run on the emulation thread
//! as a job, and its result converted back.

use std::{
    pin::Pin,
    sync::{Arc, PoisonError, atomic::Ordering},
    time::Duration,
};

use ps2_debug::{
    AddressSpace, BreakpointSpec, ClientId, EeRegisters, IopRegisters, MemoryError, PointId,
    WatchSpec, registers, space,
};
use ps2_ee::Instruction;
use tokio::sync::mpsc;
use tokio_stream::{
    Stream, StreamExt,
    wrappers::{BroadcastStream, ReceiverStream},
};
use tonic::{Request, Response, Status, service::Routes};

use crate::{
    MAX_MESSAGE_BYTES, PROTOCOL_VERSION,
    convert::{self, debug_error, u128_from_wire, u128_to_wire, vector},
    hints,
    host::{Host, Shared},
    proto::{
        self, Empty,
        breakpoints_server::{Breakpoints, BreakpointsServer},
        code_server::{Code, CodeServer},
        execution_server::{Execution, ExecutionServer},
        index_server::IndexServer,
        media_server::{Media, MediaServer},
        memory_server::{Memory, MemoryServer},
        network_server::NetworkServer,
        online_server::OnlineServer,
        os_server::OsServer,
        pads_server::PadsServer,
        patches_server::PatchesServer,
        registers_server::{Registers, RegistersServer},
        search_server::SearchServer,
        session_server::{Session, SessionServer},
        snapshots_server::SnapshotsServer,
        step_request::Kind,
        symbols_server::SymbolsServer,
        trace_server::TraceServer,
    },
};

/// Most instructions one `Disassemble` returns.
const MAX_LINES: u32 = 4096;

/// Every service, sharing one job queue.
#[derive(Clone)]
pub(crate) struct Service {
    pub(crate) host: Host,
    pub(crate) shared: Arc<Shared>,
}

type Reply<T> = Result<Response<T>, Status>;
type Streamed<T> = Pin<Box<dyn Stream<Item = Result<T, Status>> + Send>>;

macro_rules! limited {
    ($server:ident, $service:expr) => {
        $server::new($service)
            .max_decoding_message_size(MAX_MESSAGE_BYTES)
            .max_encoding_message_size(MAX_MESSAGE_BYTES)
    };
}

impl Service {
    pub(crate) fn routes(self) -> Routes {
        let mut builder = Routes::builder();
        builder
            .add_service(limited!(SessionServer, self.clone()))
            .add_service(limited!(ExecutionServer, self.clone()))
            .add_service(limited!(BreakpointsServer, self.clone()))
            .add_service(limited!(MemoryServer, self.clone()))
            .add_service(limited!(RegistersServer, self.clone()))
            .add_service(limited!(CodeServer, self.clone()))
            .add_service(limited!(SymbolsServer, self.clone()))
            .add_service(limited!(IndexServer, self.clone()))
            .add_service(limited!(SearchServer, self.clone()))
            .add_service(limited!(SnapshotsServer, self.clone()))
            .add_service(limited!(TraceServer, self.clone()))
            .add_service(limited!(OsServer, self.clone()))
            .add_service(limited!(PatchesServer, self.clone()))
            .add_service(limited!(PadsServer, self.clone()))
            .add_service(limited!(NetworkServer, self.clone()))
            .add_service(limited!(OnlineServer, self.clone()))
            .add_service(limited!(MediaServer, self.clone()));
        crate::cdp::Cdp(self).add_routes(&mut builder);
        builder.routes()
    }
}

/// Fully qualified names of the services, for `Hello`.
pub(crate) const SERVICES: [&str; 17] = [
    "ps2debug.v1.Session",
    "ps2debug.v1.Execution",
    "ps2debug.v1.Breakpoints",
    "ps2debug.v1.Memory",
    "ps2debug.v1.Registers",
    "ps2debug.v1.Code",
    "ps2debug.v1.Media",
    "ps2debug.v1.Symbols",
    "ps2debug.v1.Index",
    "ps2debug.v1.Search",
    "ps2debug.v1.Snapshots",
    "ps2debug.v1.Trace",
    "ps2debug.v1.Os",
    "ps2debug.v1.Patches",
    "ps2debug.v1.Pads",
    "ps2debug.v1.Network",
    "ps2debug.v1.Online",
];

fn space_name(space: AddressSpace) -> &'static str {
    match space {
        AddressSpace::EeVirtual => "EE virtual",
        AddressSpace::EeRam => "EE RAM",
        AddressSpace::Scratchpad => "Scratchpad",
        AddressSpace::Bios => "Boot ROM",
        AddressSpace::IopRam => "IOP RAM",
        AddressSpace::Vu0Code => "VU0 micro memory",
        AddressSpace::Vu0Data => "VU0 data memory",
        AddressSpace::Vu1Code => "VU1 micro memory",
        AddressSpace::Vu1Data => "VU1 data memory",
        AddressSpace::GsLocal => "GS local memory",
        AddressSpace::IopBus => "IOP physical",
    }
}

#[tonic::async_trait]
impl Session for Service {
    async fn hello(&self, _: Request<proto::HelloRequest>) -> Reply<proto::HelloReply> {
        let spaces = self
            .host
            .call(|system, _| {
                AddressSpace::ALL
                    .iter()
                    .map(|&space| proto::SpaceInfo {
                        space: convert::space_to_wire(space).into(),
                        name: space_name(space).into(),
                        size: space.size(system),
                        writable: !matches!(space, AddressSpace::Bios | AddressSpace::GsLocal),
                    })
                    .collect()
            })
            .await?;
        Ok(Response::new(proto::HelloReply {
            protocol_version: PROTOCOL_VERSION,
            server: concat!("Ps2Emulator ", env!("CARGO_PKG_VERSION")).into(),
            services: SERVICES.iter().map(|&s| s.into()).collect(),
            spaces,
            max_message_bytes: MAX_MESSAGE_BYTES as u64,
            client_id: self.shared.next_client.fetch_add(1, Ordering::Relaxed),
        }))
    }

    async fn status(&self, _: Request<proto::StatusRequest>) -> Reply<proto::StatusReply> {
        let fields = self.shared.fields.load(Ordering::Relaxed);
        let status = self
            .host
            .call(move |system, debugger| proto::StatusReply {
                paused: debugger.paused(),
                ee_pc: system.ee.pc(),
                ee_cycles: system.ee.cycles(),
                armed: debugger.armed(),
                fields,
                dropped_events: debugger.events().dropped(),
            })
            .await?;
        Ok(Response::new(status))
    }

    type EventsStream = Streamed<proto::Event>;

    async fn events(&self, _: Request<proto::EventsRequest>) -> Reply<Self::EventsStream> {
        // A lagging client misses events; their sequence numbers show the gap.
        let events = BroadcastStream::new(self.shared.events.subscribe())
            .filter_map(|event| event.ok().map(Ok));
        Ok(Response::new(Box::pin(events)))
    }
}

#[tonic::async_trait]
impl Execution for Service {
    async fn pause(&self, request: Request<proto::PauseRequest>) -> Reply<Empty> {
        let client = ClientId(request.into_inner().client);
        self.host.call(move |system, debugger| debugger.pause(system, client)).await?;
        Ok(Response::new(Empty {}))
    }

    async fn resume(&self, _: Request<Empty>) -> Reply<Empty> {
        self.host.call(|system, debugger| debugger.resume(system)).await?;
        Ok(Response::new(Empty {}))
    }

    async fn step(&self, request: Request<proto::StepRequest>) -> Reply<Empty> {
        let kind = Kind::try_from(request.into_inner().kind).unwrap_or(Kind::Into);
        self.host
            .call(move |system, debugger| match kind {
                Kind::Into => debugger.step_into(system),
                Kind::Over => debugger.step_over(system),
                Kind::Out => debugger.step_out(system),
            })
            .await?
            .map_err(debug_error)?;
        Ok(Response::new(Empty {}))
    }

    async fn run_to(&self, request: Request<proto::RunToRequest>) -> Reply<Empty> {
        let address = request.into_inner().address;
        self.host.call(move |system, debugger| debugger.run_to(system, address)).await?;
        Ok(Response::new(Empty {}))
    }

    async fn frame_advance(&self, request: Request<proto::FrameAdvanceRequest>) -> Reply<Empty> {
        let fields = request.into_inner().fields;
        self.host.call(move |system, debugger| debugger.frame_advance(system, fields)).await?;
        Ok(Response::new(Empty {}))
    }
}

#[tonic::async_trait]
impl Breakpoints for Service {
    async fn set_breakpoint(
        &self,
        request: Request<proto::SetBreakpointRequest>,
    ) -> Reply<proto::PointReply> {
        let request = request.into_inner();
        let spec = BreakpointSpec {
            cpu: ps2_debug::Processor::Ee,
            address: request.address,
            condition: request.condition.map(convert::condition_from_wire).transpose()?,
            hit_count: request.hit_count,
            action: convert::action_from_wire(request.action),
        };
        let owner = ClientId(request.client);
        let id = self
            .host
            .call(move |system, debugger| debugger.set_breakpoint(system, owner, spec))
            .await?;
        Ok(Response::new(proto::PointReply { id: id.0 }))
    }

    async fn set_watchpoint(
        &self,
        request: Request<proto::SetWatchpointRequest>,
    ) -> Reply<proto::PointReply> {
        let request = request.into_inner();
        let spec = WatchSpec {
            space: convert::space_from_wire(request.space)?,
            offset: request.offset,
            len: request.length,
            kind: convert::kind_from_wire(request.kind),
            value: request.value.map(u128_from_wire),
            action: convert::action_from_wire(request.action),
        };
        let owner = ClientId(request.client);
        let id = self
            .host
            .call(move |system, debugger| debugger.set_watchpoint(system, owner, spec))
            .await?
            .map_err(debug_error)?;
        Ok(Response::new(proto::PointReply { id: id.0 }))
    }

    async fn remove(&self, request: Request<proto::PointRequest>) -> Reply<Empty> {
        let id = PointId(request.into_inner().id);
        self.host
            .call(move |system, debugger| debugger.remove(system, id))
            .await?
            .map_err(debug_error)?;
        Ok(Response::new(Empty {}))
    }

    async fn set_enabled(&self, request: Request<proto::SetEnabledRequest>) -> Reply<Empty> {
        let request = request.into_inner();
        let id = PointId(request.id);
        self.host
            .call(move |_, debugger| debugger.set_enabled(id, request.enabled))
            .await?
            .map_err(debug_error)?;
        Ok(Response::new(Empty {}))
    }

    async fn list(&self, _: Request<Empty>) -> Reply<proto::PointList> {
        let list = self
            .host
            .call(|_, debugger| proto::PointList {
                breakpoints: debugger.breakpoints().map(convert::breakpoint_to_wire).collect(),
                watchpoints: debugger.watchpoints().map(convert::watchpoint_to_wire).collect(),
            })
            .await?;
        Ok(Response::new(list))
    }
}

/// Space for the reply's framing around the data (per read).
const READ_OVERHEAD: u64 = 64;
/// Most reads in one `ReadMany`.
const MAX_BATCH: usize = 65536;

/// One read, as `Read` and each `ReadMany` item reply.
fn read(
    system: &mut ps2_system::System,
    space: AddressSpace,
    offset: u64,
    length: u64,
) -> proto::ReadReply {
    let mut data = vec![0; length as usize];
    let unmapped_at = match space::read(system, space, offset, &mut data) {
        Ok(()) => None,
        Err(MemoryError::Unmapped { offset: at }) => {
            data.truncate((at - offset) as usize);
            Some(at)
        }
        Err(MemoryError::ReadOnly) => unreachable!("reads are never refused as read-only"),
    };
    proto::ReadReply { data, unmapped_at }
}

#[tonic::async_trait]
impl Memory for Service {
    type WatchStream = Streamed<proto::WatchUpdate>;

    async fn watch(&self, request: Request<proto::WatchRequest>) -> Reply<Self::WatchStream> {
        let stream = crate::search::watch(self, request.into_inner())?;
        Ok(Response::new(Box::pin(stream)))
    }

    async fn read(&self, request: Request<proto::ReadRequest>) -> Reply<proto::ReadReply> {
        let request = request.into_inner();
        let space = convert::space_from_wire(request.space)?;
        if request.length > MAX_MESSAGE_BYTES as u64 - READ_OVERHEAD {
            return Err(Status::invalid_argument("read longer than the largest message"));
        }
        let (offset, length) = (request.offset, request.length);
        let reply = self.host.call(move |system, _| read(system, space, offset, length)).await?;
        Ok(Response::new(reply))
    }

    async fn read_many(
        &self,
        request: Request<proto::ReadManyRequest>,
    ) -> Reply<proto::ReadManyReply> {
        let reads = request.into_inner().reads;
        if reads.len() > MAX_BATCH {
            return Err(Status::invalid_argument("more reads than a batch holds"));
        }
        let total = reads.iter().fold(0u64, |sum, r| sum.saturating_add(r.length + READ_OVERHEAD));
        if total > MAX_MESSAGE_BYTES as u64 {
            return Err(Status::invalid_argument("reads longer than the largest message"));
        }
        let reads = reads
            .into_iter()
            .map(|r| Ok((convert::space_from_wire(r.space)?, r.offset, r.length)))
            .collect::<Result<Vec<_>, Status>>()?;
        let replies = self
            .host
            .call(move |system, _| {
                reads
                    .into_iter()
                    .map(|(space, offset, length)| read(system, space, offset, length))
                    .collect()
            })
            .await?;
        Ok(Response::new(proto::ReadManyReply { replies }))
    }

    async fn write(&self, request: Request<proto::WriteRequest>) -> Reply<proto::WriteReply> {
        let request = request.into_inner();
        let space = convert::space_from_wire(request.space)?;
        let (offset, length) = (request.offset, request.data.len() as u64);
        let written = self
            .host
            .call(move |system, _| space::write(system, space, offset, &request.data))
            .await?;
        let reply = match written {
            Ok(()) => proto::WriteReply { written: length, unmapped_at: None },
            Err(MemoryError::Unmapped { offset: at }) => {
                proto::WriteReply { written: at - offset, unmapped_at: Some(at) }
            }
            Err(MemoryError::ReadOnly) => {
                return Err(Status::invalid_argument("the address space is read-only"));
            }
        };
        Ok(Response::new(reply))
    }
}

#[tonic::async_trait]
impl Registers for Service {
    async fn ee(&self, _: Request<Empty>) -> Reply<proto::EeRegisters> {
        let r = self.host.call(|system, _| EeRegisters::capture(system)).await?;
        Ok(Response::new(proto::EeRegisters {
            pc: r.pc,
            gpr: r.gpr.iter().map(|&v| u128_to_wire(v)).collect(),
            hi: Some(u128_to_wire(r.hi)),
            lo: Some(u128_to_wire(r.lo)),
            sa: r.sa,
            cop0: r.cop0.to_vec(),
            fpr: r.fpr.to_vec(),
            fpu_acc: r.fpu_acc,
            fcr0: r.fcr[0],
            fcr31: r.fcr[1],
            vu0_vf: r.vu0_vf.iter().map(|&v| vector(v)).collect(),
            vu0_vi: r.vu0_vi.iter().map(|&v| u32::from(v)).collect(),
            vu0_acc: Some(vector(r.vu0_acc)),
            in_delay_slot: r.in_delay_slot,
            cycles: r.cycles,
        }))
    }

    async fn iop(&self, _: Request<Empty>) -> Reply<proto::IopRegisters> {
        let r = self.host.call(|system, _| IopRegisters::capture(system)).await?;
        Ok(Response::new(proto::IopRegisters {
            pc: r.pc,
            gpr: r.gpr.to_vec(),
            hi: r.hi,
            lo: r.lo,
            cop0: r.cop0.to_vec(),
            cycles: r.cycles,
        }))
    }

    async fn set(&self, request: Request<proto::SetRegisterRequest>) -> Reply<Empty> {
        let request = request.into_inner();
        let register = convert::register_from_wire(request.file, request.index)?;
        let value = request.value.map_or(0, u128_from_wire);
        self.host
            .call(move |system, _| registers::set_register(system, register, value))
            .await?
            .map_err(|e| Status::invalid_argument(e.to_string()))?;
        Ok(Response::new(Empty {}))
    }
}

impl Service {
    /// A disassembled line, annotated from the symbols and indexes.
    fn line(&self, address: u32, word: u32, hint: String) -> proto::Line {
        let text = ps2_ee::disassemble(Instruction(word), address);
        let mut line = proto::Line { address, word, text, hint, ..Default::default() };
        self.shared.analysis.annotate(&mut line);
        line
    }
}

#[tonic::async_trait]
impl Code for Service {
    async fn disassemble(
        &self,
        request: Request<proto::DisassembleRequest>,
    ) -> Reply<proto::DisassembleReply> {
        let request = request.into_inner();
        let level = hints::level_from_wire(request.hints);
        let given: Vec<(u32, u32)> = request
            .words
            .iter()
            .take(MAX_LINES as usize)
            .zip((0..).map(|k: u32| request.address.wrapping_add(4 * k)))
            .map(|(&word, address)| (address, word))
            .collect();
        if !given.is_empty() && level.is_none() {
            // Given words need no machine state: no job for the emulator.
            let lines = given.into_iter().map(|(a, w)| self.line(a, w, String::new())).collect();
            return Ok(Response::new(proto::DisassembleReply { lines }));
        }
        let count = request.count.min(MAX_LINES);
        let shared = Arc::clone(&self.shared);
        let index = shared.analysis.indexes[proto::IndexRegion::IndexEeRam as usize].ready();
        let (lines, hints) = self
            .host
            .call(move |system, debugger| {
                let lines = if given.is_empty() {
                    read_lines(system, request.address, count)
                } else {
                    given
                };
                let hints = match level {
                    Some(level) => hints::hint(
                        system,
                        debugger,
                        &lines,
                        level,
                        &shared.analysis,
                        index.as_ref(),
                    ),
                    None => Vec::new(),
                };
                (lines, hints)
            })
            .await?;
        let mut hints = hints.into_iter();
        let lines = lines
            .into_iter()
            .map(|(address, word)| self.line(address, word, hints.next().unwrap_or_default()))
            .collect();
        Ok(Response::new(proto::DisassembleReply { lines }))
    }
}

/// `count` instruction words from EE `address`, up to unmapped memory.
fn read_lines(system: &mut ps2_system::System, address: u32, count: u32) -> Vec<(u32, u32)> {
    let mut lines = Vec::with_capacity(count as usize);
    for k in 0..count {
        let at = address.wrapping_add(4 * k);
        let mut word = [0; 4];
        if space::read(system, AddressSpace::EeVirtual, u64::from(at), &mut word).is_err() {
            break;
        }
        lines.push((at, u32::from_le_bytes(word)));
    }
    lines
}

#[tonic::async_trait]
impl Media for Service {
    type ConsoleStream = Streamed<proto::ConsoleText>;

    async fn console(&self, request: Request<proto::ConsoleRequest>) -> Reply<Self::ConsoleStream> {
        let (backlog, receiver) = {
            // Text is sent with the history held: none is missed or repeated.
            let history =
                self.shared.console_history.lock().unwrap_or_else(PoisonError::into_inner);
            let backlog: Vec<_> = if request.into_inner().backlog {
                history.texts().cloned().map(Ok).collect()
            } else {
                Vec::new()
            };
            (backlog, self.shared.console.subscribe())
        };
        let text = tokio_stream::iter(backlog)
            .chain(BroadcastStream::new(receiver).filter_map(|text| text.ok().map(Ok)));
        Ok(Response::new(Box::pin(text)))
    }

    async fn screenshot(&self, _: Request<Empty>) -> Reply<proto::FrameImage> {
        let shared = Arc::clone(&self.shared);
        let image = self
            .host
            .call(move |system, _| {
                system.bus.gs().frame().map(|frame| proto::FrameImage {
                    width: frame.width,
                    height: frame.height,
                    rgba: frame.rgba,
                    field: shared.fields.load(Ordering::Relaxed),
                })
            })
            .await?;
        image.map(Response::new).ok_or_else(|| Status::failed_precondition("nothing is displayed"))
    }

    type FramesStream = Streamed<proto::FrameImage>;

    async fn frames(&self, request: Request<proto::FramesRequest>) -> Reply<Self::FramesStream> {
        let max_fps = request.into_inner().max_fps;
        let interval = (max_fps > 0).then(|| Duration::from_secs_f64(1.0 / f64::from(max_fps)));
        let mut frames = self.shared.frames.subscribe();
        let shared = Arc::clone(&self.shared);
        let (sender, receiver) = mpsc::channel(1);
        shared.frame_subscribers.fetch_add(1, Ordering::Relaxed);
        tokio::spawn(async move {
            // Waits for a new frame, sends the latest, then rests for the
            // interval; frames shown meanwhile are skipped.
            loop {
                tokio::select! {
                    changed = frames.changed() => if changed.is_err() { break },
                    () = sender.closed() => break,
                }
                let frame = frames.borrow_and_update().clone();
                let Some(frame) = frame else { continue };
                if sender.send(Ok(proto::FrameImage::clone(&frame))).await.is_err() {
                    break;
                }
                if let Some(interval) = interval {
                    tokio::time::sleep(interval).await;
                }
            }
            shared.frame_subscribers.fetch_sub(1, Ordering::Relaxed);
        });
        Ok(Response::new(Box::pin(ReceiverStream::new(receiver))))
    }
}
