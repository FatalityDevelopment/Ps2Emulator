//! The emulator's MCP server: debugger tools for AI assistants.
//!
//! The tools are a client of the debug server (`ps2 ... --debug-server`),
//! served two ways with the same tool table:
//! - over stdio ([`serve_stdio`]): `ps2 mcp --attach <addr>` for MCP hosts
//!   that launch a command. It adds nothing to the emulator process;
//! - over streamable HTTP ([`http_routes`]): `/mcp` on the debug server's
//!   own port, for hosts that connect to a URL. These tools call the
//!   debug server's services in-process.
//!
//! Tools take addresses as text (`0x8001_0000` or decimal) and answer in
//! text an assistant can read: hex dumps, register files, disassembly.
//!
//! [`Ps2Tools::new`] with `readonly` leaves out the tools that change
//! memory or registers; execution control (pause, step, breakpoints) stays,
//! as it does not change the game's state.

mod text;

use std::{net::SocketAddr, sync::Arc, time::Duration};

use ps2_debug_server::{
    ExtraRoutes, MAX_MESSAGE_BYTES, Transport,
    proto::{
        self, Empty, breakpoints_client::BreakpointsClient, code_client::CodeClient, event,
        execution_client::ExecutionClient, memory_client::MemoryClient, paused::Reason,
        registers_client::RegistersClient, session_client::SessionClient,
        set_register_request::File, step_request::Kind,
    },
};
use rmcp::{
    ErrorData, ServerHandler, ServiceExt,
    handler::server::{router::tool::ToolRouter, wrapper::Parameters},
    model::{CallToolResult, ContentBlock, Implementation, ServerCapabilities, ServerConfig},
    tool, tool_handler, tool_router,
    transport::streamable_http_server::{
        StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
    },
};
use schemars::JsonSchema;
use serde::Deserialize;
use tokio::sync::OnceCell;
use tokio_stream::StreamExt;

use crate::text::SPACES;

/// Default address of the debug server.
pub const DEFAULT_ADDR: &str = "127.0.0.1:28100";
/// Path of the HTTP MCP endpoint on the debug server's port.
pub const HTTP_PATH: &str = "/mcp";
/// Most bytes `ps2_read_memory` shows.
const MAX_DUMP: u64 = 4096;
/// Most instructions `ps2_disassemble` shows.
const MAX_LINES: u32 = 512;
/// How long tools that run the emulator wait for it to stop by default.
const DEFAULT_WAIT_MS: u64 = 5000;
/// Tools left out with `readonly`.
const WRITE_TOOLS: [&str; 2] = ["ps2_write_memory", "ps2_set_register"];

type ToolResult = Result<CallToolResult, ErrorData>;

/// The tools, connected (lazily) to one debug server.
#[derive(Clone)]
pub struct Ps2Tools {
    channel: Transport,
    /// Where the debug server is, for error messages; `None` in-process.
    addr: Option<String>,
    client: Arc<OnceCell<u32>>,
    tool_router: ToolRouter<Self>,
}

impl std::fmt::Debug for Ps2Tools {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Ps2Tools").field("addr", &self.addr).finish_non_exhaustive()
    }
}

/// [`serve_stdio`] on a runtime of its own, for callers without one.
pub fn run_stdio(addr: &str, readonly: bool) -> Result<(), String> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?
        .block_on(serve_stdio(addr, readonly))
}

/// Serves the tools over stdio until the host closes it.
pub async fn serve_stdio(addr: &str, readonly: bool) -> Result<(), String> {
    let tools = Ps2Tools::new(addr, readonly)?;
    let running = tools.serve(rmcp::transport::stdio()).await.map_err(|e| e.to_string())?;
    running.waiting().await.map_err(|e| e.to_string())?;
    Ok(())
}

/// The HTTP MCP endpoint, for [`ps2_debug_server::Session::start_with`]:
/// streamable HTTP at [`HTTP_PATH`], each MCP session with tools of its
/// own (and its own client id) calling the services in-process.
///
/// Requests must name a loopback host (or the specific address the server
/// is bound to) in `Host`, and carry no browser `Origin`, so web pages
/// cannot drive the emulator through a visitor's browser.
pub fn http_routes(readonly: bool) -> ExtraRoutes {
    Box::new(move |local: Transport, addr: SocketAddr| {
        let config = StreamableHttpServerConfig::default()
            .with_allowed_hosts(allowed_hosts(addr))
            .enforce_origin_validation();
        let service = StreamableHttpService::new(
            move || Ok(Ps2Tools::with_transport(local.clone(), None, readonly)),
            Arc::new(LocalSessionManager::default()),
            config,
        );
        axum::Router::new().route_service(HTTP_PATH, service)
    })
}

/// Host names accepted in `Host` when serving on `addr`: the loopback
/// names, plus `addr`'s own address when it is a specific non-loopback
/// one. (With `0.0.0.0`, remote MCP hosts use `ps2 mcp --attach`.)
fn allowed_hosts(addr: SocketAddr) -> Vec<String> {
    let mut hosts: Vec<String> = ["localhost", "127.0.0.1", "::1"].map(Into::into).into();
    let ip = addr.ip();
    if !ip.is_unspecified() && !ip.is_loopback() {
        hosts.push(ip.to_string());
    }
    hosts
}

fn ok(text: impl Into<String>) -> ToolResult {
    Ok(CallToolResult::success(vec![ContentBlock::text(text)]))
}

fn fail(text: impl Into<String>) -> ToolResult {
    Ok(CallToolResult::error(vec![ContentBlock::text(text)]))
}

/// Turns argument errors and gRPC failures into tool errors (shown to the
/// assistant) rather than protocol errors.
macro_rules! tri {
    ($self:ident, $result:expr) => {
        match $result {
            Ok(value) => value,
            Err(error) => return fail($self.explain(error)),
        }
    };
}

/// Something a tool call can fail with.
enum Problem {
    Argument(String),
    Rpc(tonic::Status),
}

impl From<String> for Problem {
    fn from(text: String) -> Self {
        Self::Argument(text)
    }
}

impl From<tonic::Status> for Problem {
    fn from(status: tonic::Status) -> Self {
        Self::Rpc(status)
    }
}

impl Ps2Tools {
    /// Tools for the debug server at `addr` (`host:port`). Nothing connects
    /// until a tool is called, so the emulator may start later.
    pub fn new(addr: &str, readonly: bool) -> Result<Self, String> {
        let transport = ps2_debug_server::connect_lazy(addr)?;
        Ok(Self::with_transport(transport, Some(addr.into()), readonly))
    }

    /// Tools calling the debug server through `channel` (`addr` names it in
    /// error messages; `None` for an in-process transport).
    fn with_transport(channel: Transport, addr: Option<String>, readonly: bool) -> Self {
        let mut tool_router = Self::tool_router();
        if readonly {
            for name in WRITE_TOOLS {
                tool_router.remove_route(name);
            }
        }
        Self { channel, addr, client: Default::default(), tool_router }
    }

    fn explain(&self, problem: impl Into<Problem>) -> String {
        match problem.into() {
            Problem::Argument(text) => text,
            Problem::Rpc(status) if status.code() == tonic::Code::Unavailable => match &self.addr {
                Some(addr) => format!(
                    "cannot reach the emulator's debug server at {addr}: start it with \
                     `ps2 bios|elf ... --debug-server {addr}` ({})",
                    status.message()
                ),
                None => format!("the debug server is unavailable ({})", status.message()),
            },
            Problem::Rpc(status) => format!("{:?}: {}", status.code(), status.message()),
        }
    }

    /// This MCP server's client id on the debug server (asked once).
    async fn client_id(&self) -> Result<u32, tonic::Status> {
        let channel = self.channel.clone();
        self.client
            .get_or_try_init(|| async move {
                let hello = proto::HelloRequest { client_name: "ps2-mcp".into() };
                Ok(SessionClient::new(channel).hello(hello).await?.into_inner().client_id)
            })
            .await
            .copied()
    }

    /// Subscribes to events, runs `start`, then waits up to `wait` for the
    /// emulator to pause; describes where it stopped.
    async fn run_until_paused<F>(&self, wait_ms: Option<u64>, start: F) -> Result<String, Problem>
    where
        F: std::future::Future<Output = Result<(), tonic::Status>>,
    {
        let mut events = SessionClient::new(self.channel.clone())
            .events(proto::EventsRequest {})
            .await?
            .into_inner();
        start.await?;
        let wait = Duration::from_millis(wait_ms.unwrap_or(DEFAULT_WAIT_MS));
        let paused = tokio::time::timeout(wait, async {
            while let Some(event) = events.next().await {
                if let Some(event::Kind::Paused(paused)) = event?.kind {
                    return Ok(Some(paused));
                }
            }
            Ok::<_, tonic::Status>(None)
        })
        .await;
        match paused {
            Ok(Ok(Some(paused))) => Ok(describe_pause(&paused)),
            Ok(Ok(None)) => Ok("the event stream ended before a pause".into()),
            Ok(Err(status)) => Err(status.into()),
            Err(_) => Ok(format!("still running after {} ms", wait.as_millis())),
        }
    }
}

fn describe_pause(paused: &proto::Paused) -> String {
    let why = match Reason::try_from(paused.reason).unwrap_or(Reason::Unspecified) {
        Reason::Requested => format!("paused on request of client {}", paused.client),
        Reason::Breakpoint => format!("stopped at breakpoint {}", paused.breakpoint),
        Reason::Watchpoint => match &paused.watch {
            Some(hit) => format!(
                "stopped by watchpoint {}: the instruction at {:08x} {} {} bytes at {:08x} \
                 (value {:x})",
                hit.id,
                hit.pc,
                if hit.write { "wrote" } else { "read" },
                hit.size,
                hit.address,
                hit.value.map_or(0, |v| v.lo)
            ),
            None => "stopped by a watchpoint".into(),
        },
        Reason::Step => "stepped".into(),
        Reason::RunTo => "reached the run-to address".into(),
        Reason::FrameAdvance => "frame advance done".into(),
        Reason::Error => format!("stopped by an emulation error: {}", paused.error),
        Reason::Unspecified => "paused".into(),
    };
    format!("{why}; pc {:08x}", paused.pc)
}

/// `ps2_step`.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct StepArgs {
    /// `into` (default: one instruction and its delay slot), `over` (run a
    /// call to its return) or `out` (run to `$ra`).
    pub kind: Option<String>,
    /// For `over` and `out`: how long to wait for the stop, in ms.
    pub wait_ms: Option<u64>,
}

/// `ps2_run_to`.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct RunToArgs {
    /// EE virtual address to run to (`0x...` or decimal).
    pub address: String,
    /// How long to wait for it, in ms (default 5000).
    pub wait_ms: Option<u64>,
}

/// `ps2_wait_for_pause`.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct WaitArgs {
    /// How long to wait, in ms (default 5000).
    pub wait_ms: Option<u64>,
}

/// `ps2_read_memory`.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct ReadArgs {
    /// Address space (default `ee`: EE virtual addresses).
    pub space: Option<String>,
    /// Offset in the space (`0x...` or decimal).
    pub address: String,
    /// Bytes to show (at most 4096, default 256).
    pub length: Option<u64>,
}

/// `ps2_read_values`.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct ValuesArgs {
    /// Address space (default `ee`).
    pub space: Option<String>,
    /// Offsets to read (`0x...` or decimal), all at the same moment.
    pub addresses: Vec<String>,
    /// Width of each value in bytes: 1, 2, 4 (default) or 8.
    pub size: Option<u8>,
}

/// `ps2_write_memory`.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct WriteArgs {
    /// Address space (default `ee`).
    pub space: Option<String>,
    /// Offset in the space (`0x...` or decimal).
    pub address: String,
    /// Bytes to write as hex, e.g. `00 00 02 24` or `00000224`.
    pub hex: String,
}

/// `ps2_registers`.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct RegistersArgs {
    /// `ee` (default) or `iop`.
    pub cpu: Option<String>,
}

/// `ps2_set_register`.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct SetRegisterArgs {
    /// `ee` (default) or `iop`.
    pub cpu: Option<String>,
    /// `pc`, `hi`, `lo` or a GPR name (`a0`, `$sp`, `r4`).
    pub register: String,
    /// The value (`0x...` or decimal; 64 bits, the upper half of EE GPRs
    /// is cleared).
    pub value: String,
}

/// `ps2_disassemble`.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct DisassembleArgs {
    /// EE virtual address of the first instruction; default the PC.
    pub address: Option<String>,
    /// Instructions to show (at most 512, default 32).
    pub count: Option<u32>,
}

/// `ps2_set_breakpoint`.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct BreakpointArgs {
    /// EE virtual address of the instruction; every alias hits.
    pub address: String,
    /// Only stop when this GPR (e.g. `a0`) compares true with `value`.
    pub register: Option<String>,
    /// `==` (default), `!=`, `<`, `<=`, `>`, `>=` (unsigned).
    pub compare: Option<String>,
    /// The value `register` is compared with.
    pub value: Option<String>,
    /// Stop from the nth hit on.
    pub hit_count: Option<u32>,
    /// Record each hit as an event and keep running instead of stopping.
    pub log: Option<bool>,
}

/// `ps2_set_watchpoint`.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct WatchArgs {
    /// `ee` (default), `ee_ram` or `bios`.
    pub space: Option<String>,
    /// Start of the range.
    pub address: String,
    /// Bytes watched (default 4).
    pub length: Option<u64>,
    /// `read`, `write` (default) or `read_write`.
    pub access: Option<String>,
    /// Only accesses of this value.
    pub value: Option<String>,
    /// Record each hit as an event and keep running instead of stopping.
    pub log: Option<bool>,
}

/// `ps2_remove_point`.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct PointArgs {
    /// Breakpoint or watchpoint id.
    pub id: u32,
}

fn parse_hex(text: &str) -> Result<Vec<u8>, String> {
    let digits: String = text.chars().filter(|c| !c.is_whitespace() && *c != '_').collect();
    let digits = digits.strip_prefix("0x").unwrap_or(&digits);
    if digits.is_empty() || !digits.len().is_multiple_of(2) {
        return Err("`hex` needs whole bytes, e.g. `00 00 02 24`".into());
    }
    (0..digits.len())
        .step_by(2)
        .map(|k| u8::from_str_radix(&digits[k..k + 2], 16).map_err(|_| format!("bad hex `{text}`")))
        .collect()
}

fn compare(text: Option<&str>) -> Result<proto::condition::Compare, String> {
    use proto::condition::Compare as C;
    Ok(match text.unwrap_or("==") {
        "==" | "=" => C::Equal,
        "!=" => C::NotEqual,
        "<" => C::Less,
        "<=" => C::LessOrEqual,
        ">" => C::Greater,
        ">=" => C::GreaterOrEqual,
        other => return Err(format!("unknown comparison `{other}`")),
    })
}

fn is_iop(cpu: Option<&str>) -> Result<bool, String> {
    match cpu.unwrap_or("ee").to_ascii_lowercase().as_str() {
        "ee" => Ok(false),
        "iop" => Ok(true),
        other => Err(format!("cpu is `ee` or `iop`, not `{other}`")),
    }
}

#[tool_router]
impl Ps2Tools {
    #[tool(description = "Emulator state: paused or running, EE program counter, cycles, \
        whether breakpoints/watchpoints are armed (they slow emulation), fields emulated.")]
    async fn ps2_status(&self) -> ToolResult {
        let status = tri!(
            self,
            SessionClient::new(self.channel.clone()).status(proto::StatusRequest {}).await
        )
        .into_inner();
        ok(format!(
            "{}; pc {:08x}; {} EE cycles; {} fields; armed: {}",
            if status.paused { "paused" } else { "running" },
            status.ee_pc,
            status.ee_cycles,
            status.fields,
            status.armed
        ))
    }

    #[tool(description = "Pause emulation at the current instruction.")]
    async fn ps2_pause(&self) -> ToolResult {
        let client = tri!(self, self.client_id().await);
        let mut execution = ExecutionClient::new(self.channel.clone());
        tri!(self, execution.pause(proto::PauseRequest { client }).await);
        self.ps2_status().await
    }

    #[tool(description = "Resume emulation.")]
    async fn ps2_resume(&self) -> ToolResult {
        tri!(self, ExecutionClient::new(self.channel.clone()).resume(Empty {}).await);
        ok("running")
    }

    #[tool(description = "Step the paused EE: into (one instruction, with its delay slot), \
        over (run a call to its return) or out (run to $ra). Returns where it stopped.")]
    async fn ps2_step(&self, Parameters(args): Parameters<StepArgs>) -> ToolResult {
        let kind = match args.kind.as_deref().unwrap_or("into") {
            "into" => Kind::Into,
            "over" => Kind::Over,
            "out" => Kind::Out,
            other => return fail(format!("step kind is into, over or out, not `{other}`")),
        };
        let mut execution = ExecutionClient::new(self.channel.clone());
        let step = proto::StepRequest { kind: kind.into() };
        let stopped = self
            .run_until_paused(args.wait_ms, async move { execution.step(step).await.map(drop) })
            .await;
        ok(tri!(self, stopped))
    }

    #[tool(description = "Resume until the EE reaches an address (or something else stops \
        it), waiting for the stop.")]
    async fn ps2_run_to(&self, Parameters(args): Parameters<RunToArgs>) -> ToolResult {
        let address = tri!(self, text::address(&args.address));
        let mut execution = ExecutionClient::new(self.channel.clone());
        let stopped = self
            .run_until_paused(args.wait_ms, async move {
                execution.run_to(proto::RunToRequest { address }).await.map(drop)
            })
            .await;
        ok(tri!(self, stopped))
    }

    #[tool(description = "Wait for the running emulator to pause (a breakpoint or watchpoint \
        firing) and say why it stopped.")]
    async fn ps2_wait_for_pause(&self, Parameters(args): Parameters<WaitArgs>) -> ToolResult {
        let mut session = SessionClient::new(self.channel.clone());
        let status = tri!(self, session.status(proto::StatusRequest {}).await).into_inner();
        if status.paused {
            return ok(format!("already paused; pc {:08x}", status.ee_pc));
        }
        ok(tri!(self, self.run_until_paused(args.wait_ms, async { Ok(()) }).await))
    }

    #[tool(description = "Hex dump of memory (with ASCII). Address spaces: ee (EE virtual, \
        default), ee_ram, scratchpad, bios, iop_ram, vu0_code, vu0_data, vu1_code, vu1_data, gs.")]
    async fn ps2_read_memory(&self, Parameters(args): Parameters<ReadArgs>) -> ToolResult {
        let space = tri!(self, text::space(args.space.as_deref()));
        let offset = tri!(self, text::number(&args.address));
        let length = args.length.unwrap_or(256).min(MAX_DUMP);
        let request = proto::ReadRequest { space: space.into(), offset, length };
        let mut memory = MemoryClient::new(self.channel.clone());
        let reply = tri!(self, memory.read(request).await).into_inner();
        let mut out = text::hex_dump(offset, &reply.data);
        if let Some(at) = reply.unmapped_at {
            out.push_str(&format!("(nothing mapped from {at:#x})\n"));
        }
        ok(out)
    }

    #[tool(description = "Read many values (1, 2, 4 or 8 bytes each, little-endian) in one \
        round trip, all at the same moment of emulation.")]
    async fn ps2_read_values(&self, Parameters(args): Parameters<ValuesArgs>) -> ToolResult {
        let space = tri!(self, text::space(args.space.as_deref()));
        let size = args.size.unwrap_or(4);
        if !matches!(size, 1 | 2 | 4 | 8) {
            return fail("size is 1, 2, 4 or 8");
        }
        let offsets: Vec<u64> =
            tri!(self, args.addresses.iter().map(|a| text::number(a)).collect::<Result<_, _>>());
        let reads = offsets
            .iter()
            .map(|&offset| proto::ReadRequest {
                space: space.into(),
                offset,
                length: u64::from(size),
            })
            .collect();
        let mut memory =
            MemoryClient::new(self.channel.clone()).max_decoding_message_size(MAX_MESSAGE_BYTES);
        let replies = tri!(self, memory.read_many(proto::ReadManyRequest { reads }).await)
            .into_inner()
            .replies;
        let width = 2 * usize::from(size);
        let lines: Vec<String> = offsets
            .iter()
            .zip(&replies)
            .map(|(offset, reply)| {
                if reply.data.len() < usize::from(size) {
                    return format!("{offset:08x}: unmapped");
                }
                let mut bytes = [0u8; 8];
                bytes[..reply.data.len()].copy_from_slice(&reply.data);
                let value = u64::from_le_bytes(bytes);
                format!("{offset:08x}: {value:0width$x} ({value})")
            })
            .collect();
        ok(lines.join("\n"))
    }

    #[tool(description = "Write bytes to memory (main RAM writes recompile patched code). \
        Address spaces as for ps2_read_memory; bios and gs are read-only.")]
    async fn ps2_write_memory(&self, Parameters(args): Parameters<WriteArgs>) -> ToolResult {
        let space = tri!(self, text::space(args.space.as_deref()));
        let offset = tri!(self, text::number(&args.address));
        let data = tri!(self, parse_hex(&args.hex));
        let request = proto::WriteRequest { space: space.into(), offset, data };
        let reply =
            tri!(self, MemoryClient::new(self.channel.clone()).write(request).await).into_inner();
        match reply.unmapped_at {
            None => ok(format!("wrote {} bytes at {offset:#x}", reply.written)),
            Some(at) => fail(format!("wrote {} bytes; nothing mapped at {at:#x}", reply.written)),
        }
    }

    #[tool(description = "The EE (default; GPRs, HI/LO, SA, COP0 status/cause/EPC, FPU) or \
        IOP register file.")]
    async fn ps2_registers(&self, Parameters(args): Parameters<RegistersArgs>) -> ToolResult {
        let mut registers = RegistersClient::new(self.channel.clone());
        if tri!(self, is_iop(args.cpu.as_deref())) {
            let r = tri!(self, registers.iop(Empty {}).await).into_inner();
            ok(text::iop_registers(&r))
        } else {
            let r = tri!(self, registers.ee(Empty {}).await).into_inner();
            ok(text::ee_registers(&r))
        }
    }

    #[tool(description = "Set a register: pc, hi, lo or a GPR by name, on the EE (default) \
        or the IOP.")]
    async fn ps2_set_register(&self, Parameters(args): Parameters<SetRegisterArgs>) -> ToolResult {
        let iop = tri!(self, is_iop(args.cpu.as_deref()));
        let value = tri!(self, text::number(&args.value));
        let name = args.register.trim().trim_start_matches('$').to_ascii_lowercase();
        let (file, index) = match (iop, name.as_str()) {
            (false, "pc") => (File::EePc, 0),
            (false, "hi") => (File::EeHi, 0),
            (false, "lo") => (File::EeLo, 0),
            (true, "pc") => (File::IopPc, 0),
            (true, "hi" | "lo") => return fail("IOP HI/LO cannot be set yet"),
            (_, other) => match text::gpr(other) {
                Some(index) => (if iop { File::IopGpr } else { File::EeGpr }, index),
                None => return fail(format!("unknown register `{other}`")),
            },
        };
        let request = proto::SetRegisterRequest {
            file: file.into(),
            index,
            value: Some(proto::U128 { lo: value, hi: 0 }),
        };
        tri!(self, RegistersClient::new(self.channel.clone()).set(request).await);
        ok(format!("{name} = {value:#x}"))
    }

    #[tool(description = "Disassemble EE code (R5900, with MMI/FPU/COP2 macro); default at the \
        PC.")]
    async fn ps2_disassemble(&self, Parameters(args): Parameters<DisassembleArgs>) -> ToolResult {
        let address = match args.address.as_deref() {
            Some(text) => tri!(self, text::address(text)),
            None => {
                let mut session = SessionClient::new(self.channel.clone());
                tri!(self, session.status(proto::StatusRequest {}).await).into_inner().ee_pc
            }
        };
        let count = args.count.unwrap_or(32).min(MAX_LINES);
        let request = proto::DisassembleRequest { address, count, words: Vec::new() };
        let lines = tri!(self, CodeClient::new(self.channel.clone()).disassemble(request).await)
            .into_inner()
            .lines;
        if lines.is_empty() {
            return fail(format!("nothing mapped at {address:08x}"));
        }
        let text: Vec<String> = lines
            .iter()
            .map(|l| format!("{:08x}: {:08x}  {}", l.address, l.word, l.text))
            .collect();
        ok(text.join("\n"))
    }

    #[tool(description = "Set an EE breakpoint, optionally conditional on a GPR, from the nth \
        hit, or logging (keep running) instead of stopping. Returns its id.")]
    async fn ps2_set_breakpoint(&self, Parameters(args): Parameters<BreakpointArgs>) -> ToolResult {
        let address = tri!(self, text::address(&args.address));
        let condition = match (&args.register, &args.value) {
            (Some(register), Some(value)) => {
                let Some(gpr) = text::gpr(register) else {
                    return fail(format!("unknown register `{register}`"));
                };
                let operand = |kind| Some(proto::Operand { kind: Some(kind) });
                Some(proto::Condition {
                    left: operand(proto::operand::Kind::Gpr(gpr)),
                    compare: tri!(self, compare(args.compare.as_deref())).into(),
                    right: operand(proto::operand::Kind::Constant(tri!(self, text::number(value)))),
                })
            }
            (None, None) => None,
            _ => return fail("a condition needs both `register` and `value`"),
        };
        let action =
            if args.log.unwrap_or(false) { proto::Action::Log } else { proto::Action::Break };
        let request = proto::SetBreakpointRequest {
            client: tri!(self, self.client_id().await),
            address,
            condition,
            hit_count: args.hit_count.unwrap_or(0),
            action: action.into(),
        };
        let id =
            tri!(self, BreakpointsClient::new(self.channel.clone()).set_breakpoint(request).await)
                .into_inner()
                .id;
        ok(format!("breakpoint {id} at {address:08x} (execution is interpreted while it exists)"))
    }

    #[tool(description = "Watch EE loads/stores to a range (spaces ee, ee_ram, bios): stop, or \
        log and keep running, when it is accessed, optionally only for one value. Returns its id.")]
    async fn ps2_set_watchpoint(&self, Parameters(args): Parameters<WatchArgs>) -> ToolResult {
        let space = tri!(self, text::space(args.space.as_deref()));
        let offset = tri!(self, text::number(&args.address));
        let kind = match args.access.as_deref().unwrap_or("write") {
            "read" => proto::AccessKind::Read,
            "write" => proto::AccessKind::Write,
            "read_write" | "readwrite" => proto::AccessKind::ReadWrite,
            other => return fail(format!("access is read, write or read_write, not `{other}`")),
        };
        let value = match args.value.as_deref() {
            Some(text) => Some(proto::U128 { lo: tri!(self, text::number(text)), hi: 0 }),
            None => None,
        };
        let action =
            if args.log.unwrap_or(false) { proto::Action::Log } else { proto::Action::Break };
        let request = proto::SetWatchpointRequest {
            client: tri!(self, self.client_id().await),
            space: space.into(),
            offset,
            length: args.length.unwrap_or(4),
            kind: kind.into(),
            value,
            action: action.into(),
        };
        let id =
            tri!(self, BreakpointsClient::new(self.channel.clone()).set_watchpoint(request).await)
                .into_inner()
                .id;
        ok(format!("watchpoint {id} on {offset:#x} (execution is interpreted while it exists)"))
    }

    #[tool(description = "List breakpoints and watchpoints with their hit counts.")]
    async fn ps2_list_points(&self) -> ToolResult {
        let list = tri!(self, BreakpointsClient::new(self.channel.clone()).list(Empty {}).await)
            .into_inner();
        let mut lines = Vec::new();
        for b in &list.breakpoints {
            lines.push(format!(
                "breakpoint {} at {:08x}: {} hits{}{}",
                b.id,
                b.address,
                b.hits,
                if b.condition.is_some() { ", conditional" } else { "" },
                if b.enabled { "" } else { ", disabled" }
            ));
        }
        for w in &list.watchpoints {
            lines.push(format!(
                "watchpoint {} on {:#x}+{}: {} hits{}",
                w.id,
                w.offset,
                w.length,
                w.hits,
                if w.enabled { "" } else { ", disabled" }
            ));
        }
        if lines.is_empty() {
            return ok("no breakpoints or watchpoints");
        }
        ok(lines.join("\n"))
    }

    #[tool(description = "Remove a breakpoint or watchpoint by id.")]
    async fn ps2_remove_point(&self, Parameters(args): Parameters<PointArgs>) -> ToolResult {
        let request = proto::PointRequest { id: args.id };
        tri!(self, BreakpointsClient::new(self.channel.clone()).remove(request).await);
        ok(format!("removed {}", args.id))
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for Ps2Tools {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("ps2-mcp", env!("CARGO_PKG_VERSION")))
            .with_instructions(format!(
                "Debugger tools for a running PS2 emulator (`ps2 ... --debug-server`). \
                 Addresses are text: 0x hex or decimal. {SPACES}. Breakpoints and \
                 watchpoints slow emulation while they exist; remove them when done."
            ))
    }
}
