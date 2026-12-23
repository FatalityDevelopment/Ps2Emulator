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
        execution_client::ExecutionClient, index_client::IndexClient, load_elf_request,
        memory_client::MemoryClient, paused::Reason, registers_client::RegistersClient,
        session_client::SessionClient, set_register_request::File, step_request::Kind,
        symbols_client::SymbolsClient,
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
const WRITE_TOOLS: [&str; 10] = [
    "ps2_cds_apply",
    "ps2_card_import",
    "ps2_card_delete",
    "ps2_write_memory",
    "ps2_set_register",
    "ps2_set_patch",
    "ps2_enable_patch",
    "ps2_press",
    "ps2_hold",
    "ps2_load_state",
];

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

mod cds;
mod devices;
mod media;
mod search;
mod storage;
mod trace;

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
        let mut tool_router = Self::tool_router()
            + Self::search_router()
            + Self::trace_router()
            + Self::devices_router()
            + Self::media_router()
            + Self::cds_router()
            + Self::storage_router();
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

    /// An address given as a number or as a symbol name.
    async fn resolve(&self, text: &str) -> Result<u32, Problem> {
        if let Ok(address) = text::address(text) {
            return Ok(address);
        }
        let lookup = proto::LookupRequest { addresses: Vec::new(), names: vec![text.into()] };
        let reply = SymbolsClient::new(self.channel.clone()).lookup(lookup).await?.into_inner();
        match reply.names.first().map(|n| n.addresses.as_slice()) {
            Some([address]) => Ok(*address),
            Some([]) | None => {
                Err(Problem::Argument(format!("`{text}` is neither a number nor a symbol")))
            }
            Some(many) => Err(Problem::Argument(format!(
                "`{text}` names {} addresses: {}",
                many.len(),
                many.iter().map(|a| format!("{a:08x}")).collect::<Vec<_>>().join(", ")
            ))),
        }
    }

    /// Subscribes to events, runs `start`, then waits up to `wait` for the
    /// emulator to pause; describes where it stopped.
    async fn run_until_paused<F>(&self, wait_ms: Option<u64>, start: F) -> Result<String, Problem>
    where
        F: std::future::Future<Output = Result<(), tonic::Status>>,
    {
        let events = SessionClient::new(self.channel.clone())
            .events(proto::EventsRequest {})
            .await?
            .into_inner();
        start.await?;
        self.next_pause(events, wait_ms).await
    }

    /// The next pause `events` (subscribed already) report, within `wait_ms`.
    async fn next_pause(
        &self,
        mut events: tonic::Streaming<proto::Event>,
        wait_ms: Option<u64>,
    ) -> Result<String, Problem> {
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

fn region(name: Option<&str>) -> Result<proto::IndexRegion, String> {
    match name.unwrap_or("ee") {
        "ee" | "ee_ram" => Ok(proto::IndexRegion::IndexEeRam),
        "iop" | "iop_ram" => Ok(proto::IndexRegion::IndexIopRam),
        other => Err(format!("unknown region `{other}`: ee or iop")),
    }
}

fn ref_kind(name: &str) -> Result<proto::RefKind, String> {
    use proto::RefKind as K;
    Ok(match name {
        "call" => K::RefCall,
        "jump" => K::RefJump,
        "branch" => K::RefBranch,
        "register_jump" => K::RefRegisterJump,
        "address" => K::RefAddress,
        "load" => K::RefLoad,
        "store" => K::RefStore,
        "pointer" => K::RefPointer,
        "case" => K::RefCase,
        "observed" => K::RefObserved,
        other => return Err(format!("unknown reference kind `{other}`")),
    })
}

fn ref_kind_name(kind: i32) -> &'static str {
    use proto::RefKind as K;
    match K::try_from(kind) {
        Ok(K::RefCall) => "call",
        Ok(K::RefJump) => "jump",
        Ok(K::RefBranch) => "branch",
        Ok(K::RefRegisterJump) => "jr",
        Ok(K::RefAddress) => "address",
        Ok(K::RefLoad) => "load",
        Ok(K::RefStore) => "store",
        Ok(K::RefPointer) => "pointer",
        Ok(K::RefCase) => "case",
        Ok(K::RefObserved) => "observed",
        Err(_) => "?",
    }
}

fn symbol_kind(name: Option<&str>) -> Result<proto::SymbolKind, String> {
    match name.unwrap_or("label") {
        "label" => Ok(proto::SymbolKind::SymbolLabel),
        "function" => Ok(proto::SymbolKind::SymbolFunction),
        "object" => Ok(proto::SymbolKind::SymbolObject),
        other => Err(format!("unknown symbol kind `{other}`: function, object or label")),
    }
}

/// A disassembled line with its label, references and target's name.
fn line_text(l: &proto::Line) -> String {
    let mut text = String::new();
    if !l.label.is_empty() {
        text.push_str(&format!("{}:\n", l.label));
    }
    text.push_str(&format!("{:08x}: {:08x}  {}", l.address, l.word, l.text));
    let mut notes = Vec::new();
    if !l.hint.is_empty() {
        notes.push(l.hint.clone());
    }
    if !l.target_label.is_empty() {
        notes.push(format!("-> {}", l.target_label));
    }
    if l.function_start {
        notes.push("function".into());
    }
    if l.code_refs + l.data_refs > 0 {
        notes.push(format!("{} code / {} data refs", l.code_refs, l.data_refs));
    }
    if l.table.is_some() {
        notes.push("in a data table".into());
    }
    if !notes.is_empty() {
        text.push_str(&format!("    ; {}", notes.join(", ")));
    }
    text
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
    let note =
        if paused.message.is_empty() { String::new() } else { format!(" ({})", paused.message) };
    format!("{why}{note}; pc {:08x}", paused.pc)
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
    /// EE virtual address (or symbol name) of the first instruction;
    /// default the PC.
    pub address: Option<String>,
    /// Instructions to show (at most 512, default 32).
    pub count: Option<u32>,
    /// What each instruction does with the values it sees: `full`
    /// (default: values, call arguments, loads, branch outcomes when
    /// paused), `addresses` (only hints that name a place) or `none`.
    pub hints: Option<String>,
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

/// `ps2_build_index`.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct BuildIndexArgs {
    /// `ee` (main RAM, the default) or `iop` (IOP RAM).
    pub region: Option<String>,
    /// Wait until it is built (default true).
    pub wait: Option<bool>,
}

/// `ps2_xrefs`.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct XrefsArgs {
    /// The address (`0x...` or decimal) or symbol name referred to.
    pub address: String,
    /// Only these kinds: call, jump, branch, register_jump, address, load,
    /// store, pointer, case, observed (traced calls through registers).
    pub kinds: Option<Vec<String>>,
    /// Most to show (default 100).
    pub limit: Option<u32>,
}

/// `ps2_functions`.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct FunctionsArgs {
    /// `ee` (default) or `iop`.
    pub region: Option<String>,
    /// Only the function holding this address (or symbol).
    pub containing: Option<String>,
    /// First start address to list from (default 0).
    pub from: Option<String>,
    /// Most to list (default 100).
    pub limit: Option<u32>,
}

/// `ps2_symbols`.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct SymbolsArgs {
    /// Addresses to name (the symbol at or covering each).
    pub addresses: Option<Vec<String>>,
    /// Names to find.
    pub names: Option<Vec<String>>,
    /// Instead: list symbols whose names contain this (ignoring case).
    pub contains: Option<String>,
    /// Most to list (default 100).
    pub limit: Option<u32>,
}

/// One label for `ps2_set_labels`.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct LabelArg {
    /// Its address.
    pub address: String,
    /// Its name.
    pub name: String,
    /// `function`, `object` or `label` (default).
    pub kind: Option<String>,
    /// Bytes it covers (default 0: the address alone).
    pub size: Option<u32>,
}

/// `ps2_set_labels`.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct SetLabelsArgs {
    /// The labels.
    pub labels: Vec<LabelArg>,
    /// Who names them (default `mcp`); removing or replacing works per
    /// source.
    pub source: Option<String>,
    /// Clear the source's labels first.
    pub replace: Option<bool>,
}

/// `ps2_load_elf`.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct LoadElfArgs {
    /// Path of the ELF on the emulator's machine.
    pub path: String,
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
        // Subscribe before looking: a pause in between is then an event.
        let events = tri!(self, session.events(proto::EventsRequest {}).await).into_inner();
        let status = tri!(self, session.status(proto::StatusRequest {}).await).into_inner();
        if status.paused {
            return ok(format!("already paused; pc {:08x}", status.ee_pc));
        }
        ok(tri!(self, self.next_pause(events, args.wait_ms).await))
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
        PC. Lines carry hints of what each instruction does with the values it sees (`a0 = \
        0x00301234`, a load's value and the string or pointer chain there, a call's \
        arguments; when paused, which way branches at the PC go), from simulating the code \
        on a private copy of the CPU.")]
    async fn ps2_disassemble(&self, Parameters(args): Parameters<DisassembleArgs>) -> ToolResult {
        let address = match args.address.as_deref() {
            Some(text) => tri!(self, self.resolve(text).await),
            None => {
                let mut session = SessionClient::new(self.channel.clone());
                tri!(self, session.status(proto::StatusRequest {}).await).into_inner().ee_pc
            }
        };
        let count = args.count.unwrap_or(32).min(MAX_LINES);
        let hints = match args.hints.as_deref().unwrap_or("full") {
            "full" => proto::HintLevel::HintsFull,
            "addresses" => proto::HintLevel::HintsAddresses,
            "none" => proto::HintLevel::HintsNone,
            other => return fail(format!("hints are full, addresses or none, not {other:?}")),
        };
        let request =
            proto::DisassembleRequest { address, count, words: Vec::new(), hints: hints.into() };
        let lines = tri!(self, CodeClient::new(self.channel.clone()).disassemble(request).await)
            .into_inner()
            .lines;
        if lines.is_empty() {
            return fail(format!("nothing mapped at {address:08x}"));
        }
        let text: Vec<String> = lines.iter().map(line_text).collect();
        ok(text.join("\n"))
    }

    #[tool(description = "Index a region's code from a snapshot of memory: every call, jump, \
        branch, built address, load, store and pointer to each address, functions and data \
        tables. Needed by ps2_xrefs and ps2_functions; rebuild after the game loads code.")]
    async fn ps2_build_index(&self, Parameters(args): Parameters<BuildIndexArgs>) -> ToolResult {
        let region = tri!(self, region(args.region.as_deref()));
        let request =
            proto::BuildIndexRequest { region: region.into(), wait: args.wait.unwrap_or(true) };
        let info =
            tri!(self, IndexClient::new(self.channel.clone()).build(request).await).into_inner();
        if !info.ready {
            return ok("building; call again with wait to see the result");
        }
        ok(format!(
            "indexed {:#x} bytes at {:08x} (field {}) in {} ms: {} references, {} functions, {} data tables{}",
            info.size,
            info.base,
            info.field,
            info.build_millis,
            info.refs,
            info.functions,
            info.tables,
            if info.building { "; a newer build is running" } else { "" }
        ))
    }

    #[tool(description = "Who refers to an address or symbol: calls, jumps, branches, built \
        addresses, loads, stores, pointers and switch cases, with the referring instruction and \
        its function. Needs ps2_build_index.")]
    async fn ps2_xrefs(&self, Parameters(args): Parameters<XrefsArgs>) -> ToolResult {
        let address = tri!(self, self.resolve(&args.address).await);
        let kinds = tri!(
            self,
            args.kinds
                .iter()
                .flatten()
                .map(|k| ref_kind(k).map(i32::from))
                .collect::<Result<Vec<_>, _>>()
        );
        let request =
            proto::RefsToRequest { address, kinds, offset: 0, limit: args.limit.unwrap_or(100) };
        let reply =
            tri!(self, IndexClient::new(self.channel.clone()).refs_to(request).await).into_inner();
        let mut lines = vec![format!("{} references to {:08x}", reply.total, reply.target)];
        for r in &reply.refs {
            let within = match (r.function, r.function_name.as_str()) {
                (Some(_), name) if !name.is_empty() => format!("  in {name}"),
                (Some(start), _) => format!("  in fn_{start:08x}"),
                (None, _) => String::new(),
            };
            lines.push(format!("{:08x} {:<8} {}{within}", r.from, ref_kind_name(r.kind), r.text));
        }
        if reply.total == 0 {
            let status = tri!(
                self,
                IndexClient::new(self.channel.clone()).status(proto::IndexStatusRequest {}).await
            );
            if !status.into_inner().regions.iter().any(|r| r.ready) {
                return fail("no index is built: call ps2_build_index first");
            }
        }
        ok(lines.join("\n"))
    }

    #[tool(description = "Functions the index found (start, end, name, callers), or the one \
        holding an address. Needs ps2_build_index.")]
    async fn ps2_functions(&self, Parameters(args): Parameters<FunctionsArgs>) -> ToolResult {
        let region = tri!(self, region(args.region.as_deref()));
        let containing = match args.containing.as_deref() {
            Some(text) => Some(tri!(self, self.resolve(text).await)),
            None => None,
        };
        let from = match args.from.as_deref() {
            Some(text) => tri!(self, self.resolve(text).await),
            None => 0,
        };
        let request = proto::FunctionsRequest {
            region: region.into(),
            from,
            limit: args.limit.unwrap_or(100),
            containing,
        };
        let reply = tri!(self, IndexClient::new(self.channel.clone()).functions(request).await)
            .into_inner();
        if reply.functions.is_empty() {
            return ok(match containing {
                Some(address) => format!("no function holds {address:08x}"),
                None => "no functions there".into(),
            });
        }
        let mut lines: Vec<String> = reply
            .functions
            .iter()
            .map(|f| {
                let name =
                    if f.name.is_empty() { format!("fn_{:08x}", f.start) } else { f.name.clone() };
                format!("{:08x}-{:08x} {name} ({} callers)", f.start, f.end, f.callers)
            })
            .collect();
        if let Some(next) = reply.next {
            lines.push(format!(
                "... {} functions in all; continue with from {next:#010x}",
                reply.total
            ));
        }
        ok(lines.join("\n"))
    }

    #[tool(description = "Symbols: name addresses, find names' addresses, or list symbols \
        whose names contain some text.")]
    async fn ps2_symbols(&self, Parameters(args): Parameters<SymbolsArgs>) -> ToolResult {
        let mut symbols = SymbolsClient::new(self.channel.clone());
        if let Some(needle) = args.contains {
            let request = proto::ListSymbolsRequest {
                from: 0,
                limit: args.limit.unwrap_or(100),
                contains: needle,
            };
            let page = tri!(self, symbols.list(request).await).into_inner();
            let mut lines: Vec<String> = page
                .symbols
                .iter()
                .map(|s| format!("{:08x} {} ({})", s.address, s.name, s.source))
                .collect();
            if page.next.is_some() {
                lines.push("... more".into());
            }
            return ok(if lines.is_empty() { "no symbols match".into() } else { lines.join("\n") });
        }
        let addresses = tri!(
            self,
            args.addresses
                .iter()
                .flatten()
                .map(|a| text::address(a))
                .collect::<Result<Vec<_>, _>>()
        );
        let request = proto::LookupRequest { addresses, names: args.names.unwrap_or_default() };
        let reply = tri!(self, symbols.lookup(request).await).into_inner();
        let mut lines = Vec::new();
        for hit in &reply.symbols {
            lines.push(match &hit.symbol {
                Some(s) if hit.offset == 0 => format!("{:08x}: {}", hit.address, s.name),
                Some(s) => format!("{:08x}: {}+{:#x}", hit.address, s.name, hit.offset),
                None => format!("{:08x}: no symbol", hit.address),
            });
        }
        for name in &reply.names {
            let at: Vec<String> = name.addresses.iter().map(|a| format!("{a:08x}")).collect();
            lines.push(if at.is_empty() {
                format!("{}: not found", name.name)
            } else {
                format!("{}: {}", name.name, at.join(", "))
            });
        }
        if lines.is_empty() {
            return fail("give addresses, names or contains");
        }
        ok(lines.join("\n"))
    }

    #[tool(description = "Name addresses: labels shown in disassembly, xrefs and function \
        lists. They change no game state.")]
    async fn ps2_set_labels(&self, Parameters(args): Parameters<SetLabelsArgs>) -> ToolResult {
        let mut symbols = Vec::new();
        for label in &args.labels {
            symbols.push(proto::SymbolInfo {
                address: tri!(self, text::address(&label.address)),
                name: label.name.clone(),
                size: label.size.unwrap_or(0),
                kind: tri!(self, symbol_kind(label.kind.as_deref())).into(),
                source: String::new(),
            });
        }
        let request = proto::SetSymbolsRequest {
            source: args.source.unwrap_or_else(|| "mcp".into()),
            replace: args.replace.unwrap_or(false),
            symbols,
        };
        let count =
            tri!(self, SymbolsClient::new(self.channel.clone()).set(request).await).into_inner();
        ok(format!("set {} labels ({} addresses named in all)", count.changed, count.total))
    }

    #[tool(description = "Load an ELF's symbol table (from a path on the emulator's machine) \
        as symbols. Retail games are usually stripped and have none.")]
    async fn ps2_load_elf(&self, Parameters(args): Parameters<LoadElfArgs>) -> ToolResult {
        let request = proto::LoadElfRequest { file: Some(load_elf_request::File::Path(args.path)) };
        let count = tri!(self, SymbolsClient::new(self.channel.clone()).load_elf(request).await)
            .into_inner();
        ok(format!("loaded {} ELF symbols ({} addresses named in all)", count.changed, count.total))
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
                 watchpoints slow emulation while they exist; remove them when done. \
                 Memory cards and hard disk images (ps2_card_*, ps2_hdd_*) are read from \
                 their files, so those tools work without an emulator."
            ))
    }
}
