//! The Console Debug Protocol (CDP, `proto/consoledbg/v1`): the protocol
//! shared by every emulator Code Designer Studio drives, served beside
//! `ps2debug` on the same port and over the same engine.
//!
//! CDP is self-describing (`Target.Describe` says what the console has),
//! so a client written for it works here and for any other emulator. The
//! PS2's deeper services (the code index, network capture) stay in
//! `ps2debug.v1`, which Describe lists as an extension.
//!
//! [`Cdp`] wraps the `ps2debug` [`Service`] so the two protocols' traits
//! (both have a `Session`, a `Memory`...) stay apart; most handlers run the
//! same engine calls, some call the `ps2debug` handler and convert.

mod assemble;
mod code_search;
mod debug;
pub(crate) mod describe;
pub(crate) mod expansions;
mod media;
pub(crate) mod modules;
mod search;
mod snapshots;
pub(crate) mod states;
pub(crate) mod storage;
mod symbols;
mod threads;
mod trace;

use std::sync::atomic::Ordering;

use ps2_debug::{ClientId, EeRegisters, IopRegisters};
use tokio_stream::{
    StreamExt, wrappers::BroadcastStream, wrappers::errors::BroadcastStreamRecvError,
};
use tonic::{Request, Response, Status};

use crate::{
    MAX_MESSAGE_BYTES,
    cdp_proto::{
        self as cdp,
        breakpoints_server::BreakpointsServer,
        cheats_server::CheatsServer,
        code_server::CodeServer,
        event,
        execution_server::{Execution, ExecutionServer},
        expansions_server::ExpansionsServer,
        input_server::InputServer,
        media_server::MediaServer,
        memory_server::MemoryServer,
        modules_server::ModulesServer,
        registers_server::RegistersServer,
        search_server::SearchServer,
        session_server::{Session, SessionServer},
        snapshots_server::SnapshotsServer,
        state_server::StateServer,
        storage_server::StorageServer,
        symbols_server::SymbolsServer,
        target_server::{Target, TargetServer},
        threads_server::ThreadsServer,
        trace_server::TraceServer,
    },
    convert::debug_error,
    proto,
    service::Service,
};
use describe::{EE, IOP};

/// The protocol version this server speaks.
const VERSION: &str = "1.0";

/// The CDP services, over the `ps2debug` service's job queue and state.
#[derive(Clone)]
pub(crate) struct Cdp(pub(crate) Service);

type Reply<T> = Result<Response<T>, Status>;
type Streamed<T> = std::pin::Pin<Box<dyn tokio_stream::Stream<Item = Result<T, Status>> + Send>>;

macro_rules! limited {
    ($server:ident, $service:expr) => {
        $server::new($service)
            .max_decoding_message_size(MAX_MESSAGE_BYTES)
            .max_encoding_message_size(MAX_MESSAGE_BYTES)
    };
}

/// The CDP services served, for `Hello`.
const SERVICES: [&str; 19] = [
    "consoledbg.v1.Target",
    "consoledbg.v1.Session",
    "consoledbg.v1.Execution",
    "consoledbg.v1.Breakpoints",
    "consoledbg.v1.Memory",
    "consoledbg.v1.Registers",
    "consoledbg.v1.Code",
    "consoledbg.v1.Media",
    "consoledbg.v1.Input",
    "consoledbg.v1.Cheats",
    "consoledbg.v1.State",
    "consoledbg.v1.Storage",
    "consoledbg.v1.Expansions",
    "consoledbg.v1.Modules",
    "consoledbg.v1.Search",
    "consoledbg.v1.Snapshots",
    "consoledbg.v1.Symbols",
    "consoledbg.v1.Threads",
    "consoledbg.v1.Trace",
];

/// Optional features this server implements (see the protocol's capabilities.md). Breakpoints and stepping
/// hold for the EE only; each CPU's `capabilities` say which CPU-scoped ones it has. Symbols are listed
/// and looked up here; pushing them stays in `ps2debug.v1`.
const CAPABILITIES: [&str; 29] = [
    "breakpoints.exec",
    "breakpoints.memory",
    "breakpoints.condition",
    "breakpoints.log",
    "execution.step-over",
    "execution.step-out",
    "execution.run-to",
    "execution.frame-advance",
    "memory.peek",
    "code.disassemble",
    "code.assemble",
    "code.hints",
    "code.search",
    "input.inject",
    "media.audio",
    "cheats.native",
    "state.save",
    "state.load",
    "storage.create",
    "storage.hot-swap",
    "modules",
    "search",
    "snapshots",
    "snapshots.history",
    "symbols",
    "threads",
    "call-stack",
    "trace.access",
    "trace.execution",
];

/// The cheat format the patch engine applies: PS2 raw (decrypted) codes.
pub(crate) const CHEAT_FORMAT: &str = "ps2-raw";

impl Cdp {
    pub(crate) fn add_routes(self, routes: &mut tonic::service::RoutesBuilder) {
        routes
            .add_service(limited!(TargetServer, self.clone()))
            .add_service(limited!(SessionServer, self.clone()))
            .add_service(limited!(ExecutionServer, self.clone()))
            .add_service(limited!(BreakpointsServer, self.clone()))
            .add_service(limited!(MemoryServer, self.clone()))
            .add_service(limited!(RegistersServer, self.clone()))
            .add_service(limited!(CodeServer, self.clone()))
            .add_service(limited!(MediaServer, self.clone()))
            .add_service(limited!(InputServer, self.clone()))
            .add_service(limited!(CheatsServer, self.clone()))
            .add_service(limited!(StateServer, self.clone()))
            .add_service(limited!(StorageServer, self.clone()))
            .add_service(limited!(ExpansionsServer, self.clone()))
            .add_service(limited!(ModulesServer, self.clone()))
            .add_service(limited!(SearchServer, self.clone()))
            .add_service(limited!(SnapshotsServer, self.clone()))
            .add_service(limited!(SymbolsServer, self.clone()))
            .add_service(limited!(ThreadsServer, self.clone()))
            .add_service(limited!(TraceServer, self));
    }

    fn fields(&self) -> u64 {
        self.0.shared.fields.load(Ordering::Relaxed)
    }

    /// Where both CPUs are now, and why the EE is paused (if it is).
    async fn pause_info(&self, reason: cdp::PauseReason) -> Result<cdp::PauseInfo, Status> {
        let (ee, iop) = self
            .0
            .host
            .call(|system, _| (EeRegisters::capture(system).pc, IopRegisters::capture(system).pc))
            .await?;
        Ok(cdp::PauseInfo {
            reason: reason.into(),
            cpu: EE.into(),
            pcs: [(EE.into(), u64::from(ee)), (IOP.into(), u64::from(iop))].into(),
            ..Default::default()
        })
    }
}

/// Rejects requests for a CPU the operation does not support here.
fn ee_only(cpu: &str, what: &str) -> Result<(), Status> {
    match cpu {
        "" | EE => Ok(()),
        IOP => Err(Status::unimplemented(format!("{what} works on the EE only"))),
        other => Err(Status::not_found(format!("no CPU {other:?}"))),
    }
}

#[tonic::async_trait]
impl Target for Cdp {
    async fn hello(&self, request: Request<cdp::HelloRequest>) -> Reply<cdp::HelloReply> {
        let asked = request.into_inner().protocol_versions;
        if !asked.is_empty() && !asked.iter().any(|v| v.split('.').next() == Some("1")) {
            return Err(Status::failed_precondition(format!(
                "this server speaks CDP {VERSION}, not {}",
                asked.join(", ")
            )));
        }
        Ok(Response::new(cdp::HelloReply {
            protocol_version: VERSION.into(),
            emulator_name: "Ps2Emulator".into(),
            emulator_version: env!("CARGO_PKG_VERSION").into(),
            max_message_bytes: MAX_MESSAGE_BYTES as u64,
            services: SERVICES
                .iter()
                .map(|&s| s.into())
                .chain(crate::service::SERVICES.iter().map(|&s| s.into()))
                .collect(),
        }))
    }

    async fn describe(&self, _: Request<cdp::DescribeRequest>) -> Reply<cdp::TargetDescription> {
        let paths = self.0.shared.memcards.clone();
        let fitted = self.0.shared.hdd_fitted.load(std::sync::atomic::Ordering::Relaxed);
        let (spaces, storage, serial, bay) = self
            .0
            .host
            .call(move |system, _| {
                let serial = system.bus.cdvd.disc().and_then(ps2_cdvd::Disc::serial);
                let bay = expansions::bay(system, fitted);
                (describe::spaces(system), storage::slots(system, &paths, fitted), serial, bay)
            })
            .await?;
        let screens = describe::screens();
        Ok(Response::new(cdp::TargetDescription {
            system: Some(system()),
            game: serial.map(describe::game),
            cpus: describe::cpus(),
            spaces,
            screens,
            input_ports: describe::input_ports(),
            storage,
            expansions: vec![bay],
            cheat_formats: vec![CHEAT_FORMAT.into()],
            capabilities: CAPABILITIES.iter().map(|&c| c.into()).collect(),
            settings_schema_json: r#"{"type":"object","properties":{}}"#.into(),
            extensions: crate::service::SERVICES.iter().map(|&s| s.into()).collect(),
            revision: 1,
            renderer: self.0.shared.renderer.get().cloned().unwrap_or_default(),
        }))
    }

    async fn list_systems(
        &self,
        _: Request<cdp::ListSystemsRequest>,
    ) -> Reply<cdp::ListSystemsReply> {
        Ok(Response::new(cdp::ListSystemsReply {
            systems: vec![cdp::SystemEntry {
                system: Some(system()),
                available: true,
                extensions: [".iso", ".elf", ".bin"].map(String::from).to_vec(),
            }],
            current: "ps2".into(),
        }))
    }

    async fn select_system(
        &self,
        request: Request<cdp::SelectSystemRequest>,
    ) -> Reply<cdp::SelectSystemReply> {
        match request.into_inner().system.as_str() {
            "ps2" => Ok(Response::new(cdp::SelectSystemReply {})),
            other => Err(Status::not_found(format!("Ps2Emulator runs the PS2, not {other:?}"))),
        }
    }

    async fn load_game(&self, _: Request<cdp::LoadGameRequest>) -> Reply<cdp::LoadGameReply> {
        Err(Status::unimplemented(
            "Ps2Emulator loads the game at launch (`ps2 elf` / `ps2 bios --disc`)",
        ))
    }

    async fn unload_game(&self, _: Request<cdp::UnloadGameRequest>) -> Reply<cdp::UnloadGameReply> {
        Err(Status::unimplemented("Ps2Emulator runs one game per launch"))
    }
}

fn system() -> cdp::System {
    cdp::System {
        id: "ps2".into(),
        name: "PlayStation 2".into(),
        manufacturer: "Sony".into(),
        variant: String::new(),
    }
}

/// A `ps2debug` event as CDP's (without sequence numbers, which are per stream).
fn event_from_ps2(event: proto::Event) -> Option<event::Kind> {
    use proto::event::Kind;
    Some(match event.kind? {
        Kind::Paused(paused) => event::Kind::Paused(paused_from_ps2(&paused)),
        Kind::Resumed(_) => event::Kind::Resumed(cdp::Resumed {}),
        Kind::BreakpointLogged(logged) => event::Kind::BreakpointLogged(cdp::BreakpointLogged {
            breakpoint_id: u64::from(logged.id),
            cpu: if logged.iop { IOP } else { EE }.into(),
            pc: u64::from(logged.pc),
            message: logged.message,
            access: None,
        }),
        Kind::WatchLogged(hit) => event::Kind::BreakpointLogged(cdp::BreakpointLogged {
            breakpoint_id: u64::from(hit.id),
            cpu: if hit.iop { IOP } else { EE }.into(),
            pc: u64::from(hit.pc),
            access: Some(access_from_ps2(&hit)),
            message: hit.message,
        }),
    })
}

fn access_from_ps2(hit: &proto::WatchHit) -> cdp::MemoryAccess {
    let value = hit.value.map_or(0, crate::convert::u128_from_wire);
    cdp::MemoryAccess {
        address: Some(if hit.iop {
            iop_address(hit.address)
        } else {
            physical_address(hit.address)
        }),
        length: hit.size,
        write: hit.write,
        value: Some(describe::value(value, hit.size * 8)),
        cpu: if hit.iop { IOP } else { EE }.into(),
        pc: u64::from(hit.pc),
    }
}

/// A physical EE bus address as a place in a described space: main RAM and the boot ROM by offset, other
/// addresses (device registers) as they are on the EE bus, which kseg1 shows unchanged.
fn physical_address(address: u32) -> cdp::Address {
    const RAM_END: u32 = 0x0200_0000;
    const BIOS: std::ops::Range<u32> = 0x1FC0_0000..0x2000_0000;
    let (space, address) = if address < RAM_END {
        ("ee-ram", address)
    } else if BIOS.contains(&address) {
        ("bios", address - BIOS.start)
    } else {
        ("ee", address | 0xA000_0000)
    };
    cdp::Address { space: space.into(), address: u64::from(address) }
}

/// An IOP physical address as a place: IOP RAM by offset, the rest on the IOP bus.
fn iop_address(address: u32) -> cdp::Address {
    if address < 0x20_0000 {
        cdp::Address { space: "iop-ram".into(), address: u64::from(address) }
    } else {
        cdp::Address { space: "iop".into(), address: u64::from(address) }
    }
}

fn paused_from_ps2(paused: &proto::Paused) -> cdp::PauseInfo {
    use proto::paused::Reason;
    let reason = match Reason::try_from(paused.reason).unwrap_or(Reason::Unspecified) {
        Reason::Requested => cdp::PauseReason::Requested,
        Reason::Breakpoint => cdp::PauseReason::Breakpoint,
        Reason::Watchpoint => cdp::PauseReason::Watchpoint,
        Reason::Step => cdp::PauseReason::Step,
        Reason::RunTo => cdp::PauseReason::RunTo,
        Reason::FrameAdvance => cdp::PauseReason::FrameAdvance,
        Reason::Error => cdp::PauseReason::Exception,
        Reason::Unspecified => cdp::PauseReason::Unspecified,
    };
    let cpu = if paused.iop { IOP } else { EE };
    cdp::PauseInfo {
        reason: reason.into(),
        cpu: cpu.into(),
        pcs: [(cpu.into(), u64::from(paused.pc))].into(),
        breakpoint_id: match reason {
            cdp::PauseReason::Breakpoint => Some(u64::from(paused.breakpoint)),
            _ => paused.watch.as_ref().map(|hit| u64::from(hit.id)),
        },
        access: paused.watch.as_ref().map(access_from_ps2),
        message: if paused.error.is_empty() { &paused.message } else { &paused.error }.clone(),
    }
}

#[tonic::async_trait]
impl Session for Cdp {
    async fn status(&self, _: Request<cdp::StatusRequest>) -> Reply<cdp::StatusReply> {
        let frame = self.fields();
        let (paused, ee, iop, cycles) = self
            .0
            .host
            .call(|system, debugger| {
                (
                    debugger.paused(),
                    EeRegisters::capture(system).pc,
                    IopRegisters::capture(system).pc,
                    system.ee.cycles(),
                )
            })
            .await?;
        let pause = paused.then(|| cdp::PauseInfo {
            reason: cdp::PauseReason::Unspecified.into(),
            cpu: EE.into(),
            pcs: [(EE.into(), u64::from(ee)), (IOP.into(), u64::from(iop))].into(),
            ..Default::default()
        });
        Ok(Response::new(cdp::StatusReply {
            state: if paused { cdp::RunState::Paused } else { cdp::RunState::Running }.into(),
            pause,
            frame,
            // The EE runs at 294.912 MHz.
            emulated_ns: (u128::from(cycles) * 1_000_000_000 / 294_912_000) as u64,
            game_loaded: true,
            description_revision: 1,
        }))
    }

    type EventsStream = Streamed<cdp::Event>;

    async fn events(&self, _: Request<cdp::EventsRequest>) -> Reply<Self::EventsStream> {
        let shared = std::sync::Arc::clone(&self.0.shared);
        let debug = BroadcastStream::new(shared.events.subscribe()).map(|item| match item {
            Ok(event) => Ok(Some(event)),
            Err(BroadcastStreamRecvError::Lagged(n)) => Err(n),
        });
        let console = BroadcastStream::new(shared.console.subscribe()).map(|item| match item {
            Ok(text) => Ok(Some(console_event(&text))),
            Err(BroadcastStreamRecvError::Lagged(n)) => Err(n),
        });
        let modules = BroadcastStream::new(shared.modules.subscribe()).map(|item| match item {
            Ok(event) => Ok(Some(event::Kind::Module(event))),
            Err(BroadcastStreamRecvError::Lagged(n)) => Err(n),
        });
        let merged = debug
            .map(|r| r.map(|e| e.map(Either::Debug)))
            .merge(console.map(|r| r.map(|e| e.map(Either::Console))))
            .merge(modules.map(|r| r.map(|e| e.map(Either::Console))));
        let mut sequence = 0u64;
        let mut dropped = 0u64;
        let events = merged.filter_map(move |item| {
            let kind = match item {
                Err(lost) => {
                    dropped += lost;
                    return None;
                }
                Ok(None) => return None,
                Ok(Some(Either::Debug(event))) => event_from_ps2(event)?,
                Ok(Some(Either::Console(kind))) => kind,
            };
            sequence += 1;
            let event = cdp::Event {
                sequence,
                dropped: std::mem::take(&mut dropped),
                frame: shared.fields.load(Ordering::Relaxed),
                kind: Some(kind),
            };
            Some(Ok(event))
        });
        Ok(Response::new(Box::pin(events)))
    }
}

/// An event from the engine, or one already in CDP's form (console text,
/// module loads).
enum Either {
    Debug(proto::Event),
    Console(event::Kind),
}

fn console_event(text: &proto::ConsoleText) -> event::Kind {
    let source = if text.source == proto::console_text::Source::Iop as i32 { IOP } else { EE };
    event::Kind::Console(cdp::ConsoleOutput {
        source: source.into(),
        text: String::from_utf8_lossy(&text.text).into_owned(),
        level: cdp::ConsoleLevel::Info.into(),
    })
}

#[tonic::async_trait]
impl Execution for Cdp {
    async fn pause(&self, _: Request<cdp::PauseRequest>) -> Reply<cdp::PauseReply> {
        self.0.host.call(|system, debugger| debugger.pause(system, ClientId(0))).await?;
        let pause = self.pause_info(cdp::PauseReason::Requested).await?;
        Ok(Response::new(cdp::PauseReply { pause: Some(pause) }))
    }

    async fn resume(&self, _: Request<cdp::ResumeRequest>) -> Reply<cdp::ResumeReply> {
        self.0.host.call(|system, debugger| debugger.resume(system)).await?;
        Ok(Response::new(cdp::ResumeReply {}))
    }

    async fn step(&self, request: Request<cdp::StepRequest>) -> Reply<cdp::StepReply> {
        let request = request.into_inner();
        ee_only(&request.cpu, "stepping")?;
        let kind = cdp::StepKind::try_from(request.kind).unwrap_or(cdp::StepKind::Into);
        for _ in 0..request.count.max(1) {
            self.0
                .host
                .call(move |system, debugger| match kind {
                    cdp::StepKind::Over => debugger.step_over(system),
                    cdp::StepKind::Out => debugger.step_out(system),
                    cdp::StepKind::Into | cdp::StepKind::Unspecified => debugger.step_into(system),
                })
                .await?
                .map_err(debug_error)?;
        }
        let pause = self.pause_info(cdp::PauseReason::Step).await?;
        Ok(Response::new(cdp::StepReply { pause: Some(pause) }))
    }

    async fn run_to(&self, request: Request<cdp::RunToRequest>) -> Reply<cdp::RunToReply> {
        let request = request.into_inner();
        ee_only(&request.cpu, "run to")?;
        let address = u32::try_from(request.address)
            .map_err(|_| Status::invalid_argument("EE addresses are 32-bit"))?;
        self.0.host.call(move |system, debugger| debugger.run_to(system, address)).await?;
        Ok(Response::new(cdp::RunToReply {}))
    }

    async fn frame_advance(
        &self,
        request: Request<cdp::FrameAdvanceRequest>,
    ) -> Reply<cdp::FrameAdvanceReply> {
        let fields = request.into_inner().count.max(1);
        self.0.host.call(move |system, debugger| debugger.frame_advance(system, fields)).await?;
        Ok(Response::new(cdp::FrameAdvanceReply { pause: None }))
    }

    async fn reset(&self, _: Request<cdp::ResetRequest>) -> Reply<cdp::ResetReply> {
        Err(Status::unimplemented("Ps2Emulator cannot reset a running game yet"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_cpu_capability_is_claimed_by_the_target() {
        for cpu in describe::cpus() {
            for capability in &cpu.capabilities {
                assert!(
                    CAPABILITIES.contains(&capability.as_str()),
                    "{} lists {capability}, which the target does not claim",
                    cpu.id
                );
            }
        }
    }

    #[test]
    fn watch_hits_are_placed_in_described_spaces() {
        assert_eq!(physical_address(0x0010_0000).space, "ee-ram");
        let bios = physical_address(0x1FC0_0010);
        assert_eq!((bios.space.as_str(), bios.address), ("bios", 0x10));
        let io = physical_address(0x1000_8000);
        assert_eq!((io.space.as_str(), io.address), ("ee", 0xB000_8000));
    }
}
