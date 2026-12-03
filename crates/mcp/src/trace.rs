//! Tools for watching the game run: traces (calls, branches, accesses to
//! chosen addresses, coverage), and the guest kernels' threads, modules
//! and stacks.

use ps2_debug_server::proto::{
    self, Empty, os_client::OsClient, trace_client::TraceClient, trace_record::Kind,
};
use rmcp::{handler::server::wrapper::Parameters, tool, tool_router};
use schemars::JsonSchema;
use serde::Deserialize;

use crate::{Ps2Tools, ToolResult, fail, ok, text};

/// Lines a list shows by default.
const SHOWN: u32 = 50;

/// `ps2_trace_start`.
#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct TraceStartArgs {
    /// Record calls (with their arguments) and returns.
    pub(crate) calls: Option<bool>,
    /// Record taken branches and jumps.
    pub(crate) branches: Option<bool>,
    /// Record every instruction's address (fills the record limit fast).
    pub(crate) instructions: Option<bool>,
    /// Keep which instructions ran (default true, false when only IOP
    /// ranges are given).
    pub(crate) coverage: Option<bool>,
    /// Log stores to these: `address` or `address:length` (EE, any alias;
    /// length default 4). "Who writes this".
    pub(crate) writes: Option<Vec<String>>,
    /// Log loads from these, the same way.
    pub(crate) reads: Option<Vec<String>>,
    /// Log the IOP's stores to device registers here: `address` or
    /// `address:length` (IOP, e.g. "0x1f402016:3" for the CDVD S-command
    /// registers). These do not slow the game down.
    pub(crate) iop_writes: Option<Vec<String>>,
    /// Log the IOP's loads from device registers here, the same way.
    pub(crate) iop_reads: Option<Vec<String>>,
    /// Stop by itself after this many fields (60 a second); default when
    /// ps2_trace_stop is called.
    pub(crate) fields: Option<u32>,
    /// Records to keep (default 65536).
    pub(crate) limit: Option<u32>,
}

/// `ps2_trace_stop`, `ps2_call_graph`.
#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct TraceRefArgs {
    pub(crate) trace: u32,
}

/// `ps2_trace_records`.
#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct TraceRecordsArgs {
    pub(crate) trace: u32,
    /// First record to show (default 0).
    pub(crate) from: Option<u64>,
    /// Records to show (default 50).
    pub(crate) limit: Option<u32>,
}

/// `ps2_coverage`.
#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct CoverageArgs {
    pub(crate) trace: u32,
    /// Leave out what this trace saw run: what runs only in `trace`.
    pub(crate) without: Option<u32>,
}

/// `ps2_threads`.
#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct ThreadsArgs {
    /// `ee` (default) or `iop`.
    pub(crate) cpu: Option<String>,
}

/// `ps2_stack`.
#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct StackArgs {
    /// An EE thread's id (ps2_threads); default the CPU now.
    pub(crate) thread: Option<u32>,
}

/// `address` or `address:length` as an access filter.
fn filter(text: &str, write: bool) -> Result<proto::AccessFilter, String> {
    let (address, length) = match text.split_once(':') {
        Some((a, l)) => (a, text::number(l)? as u32),
        None => (text, 4),
    };
    Ok(proto::AccessFilter {
        address: text::address(address)?,
        length,
        reads: !write,
        writes: write,
    })
}

fn info_text(i: &proto::TraceInfo) -> String {
    format!(
        "trace {}: {}, {} instructions, {} records{}, {} distinct instructions ran (fields {}-{})",
        i.id,
        if i.running { "running" } else { "stopped" },
        i.instructions,
        i.records,
        if i.dropped > 0 { format!(" (+{} past the limit)", i.dropped) } else { String::new() },
        i.covered,
        i.start_field,
        if i.running { "now".to_owned() } else { i.end_field.to_string() },
    )
}

fn record_text(r: &proto::TraceRecord) -> String {
    match &r.kind {
        Some(Kind::Call(c)) => {
            let args: Vec<String> =
                c.args.iter().enumerate().map(|(k, a)| format!("a{k}={a:x}")).collect();
            format!(
                "call   {:08x} -> {:08x}{}  sp={:08x} {}",
                c.from,
                c.to,
                if c.indirect { " (jalr)" } else { "" },
                c.sp,
                args.join(" ")
            )
        }
        Some(Kind::Return(r)) => format!("return {:08x} -> {:08x}", r.from, r.to),
        Some(Kind::Branch(b)) => format!(
            "branch {:08x} -> {:08x}{}",
            b.from,
            b.to,
            if b.indirect { " (jr)" } else { "" }
        ),
        Some(Kind::Instruction(pc)) => format!("pc     {pc:08x}"),
        Some(Kind::Access(a)) => {
            let value = a.value.as_ref().map_or(0, |v| v.lo);
            // The module the code ran in, which may have been unloaded since.
            let module = if a.module.is_empty() {
                String::new()
            } else {
                format!(" ({}+{:#x})", a.module, a.module_offset)
            };
            format!(
                "{}{} {:08x} by {:08x}{module}: {} bytes = {:#x}",
                if a.iop { "IOP " } else { "" },
                if a.write { "write " } else { "read  " },
                a.address,
                a.pc,
                a.size,
                value
            )
        }
        None => "?".to_owned(),
    }
}

fn state_name(state: i32) -> &'static str {
    use proto::ThreadState as S;
    match S::try_from(state).unwrap_or(S::ThreadOther) {
        S::ThreadRunning => "running",
        S::ThreadReady => "ready",
        S::ThreadWaiting => "waiting",
        S::ThreadSuspended => "suspended",
        S::ThreadWaitingSuspended => "waiting, suspended",
        S::ThreadDormant => "dormant",
        S::ThreadOther => "?",
    }
}

#[tool_router(router = trace_router, vis = "pub(crate)")]
impl Ps2Tools {
    #[tool(description = "Start recording what the game does: which code runs (coverage), calls \
        with their arguments and returns, branches, and loads or stores to chosen addresses \
        (\"who writes the health value\": writes [\"0x...\"]), and the IOP's loads or stores to \
        device registers (iop_writes [\"0x1f402016:3\"]: who sends CDVD S-commands). The EE is \
        interpreted while a trace records anything of the EE's, so the game slows down; IOP \
        ranges alone do not. Stop with ps2_trace_stop or give `fields`.")]
    async fn ps2_trace_start(&self, Parameters(args): Parameters<TraceStartArgs>) -> ToolResult {
        let mut accesses = Vec::new();
        for (list, write) in [(&args.writes, true), (&args.reads, false)] {
            for t in list.iter().flatten() {
                accesses.push(tri!(self, filter(t, write)));
            }
        }
        let mut iop_accesses = Vec::new();
        for (list, write) in [(&args.iop_writes, true), (&args.iop_reads, false)] {
            for t in list.iter().flatten() {
                iop_accesses.push(tri!(self, filter(t, write)));
            }
        }
        let only_iop = !iop_accesses.is_empty()
            && accesses.is_empty()
            && !args.calls.unwrap_or(false)
            && !args.branches.unwrap_or(false)
            && !args.instructions.unwrap_or(false);
        let request = proto::StartTraceRequest {
            client: tri!(self, self.client_id().await),
            coverage: args.coverage.unwrap_or(!only_iop),
            calls: args.calls.unwrap_or(false),
            branches: args.branches.unwrap_or(false),
            instructions: args.instructions.unwrap_or(false),
            accesses,
            limit: args.limit.unwrap_or(0),
            fields: args.fields.unwrap_or(0),
            iop_accesses,
        };
        let info =
            tri!(self, TraceClient::new(self.channel.clone()).start(request).await).into_inner();
        ok(info_text(&info))
    }

    #[tool(description = "Stop a trace (or see how it is doing, if `fields` stops it) and show \
        what it recorded first. Its calls through registers join ps2_xrefs (kind observed).")]
    async fn ps2_trace_stop(&self, Parameters(args): Parameters<TraceRefArgs>) -> ToolResult {
        let mut trace = TraceClient::new(self.channel.clone());
        let info = tri!(self, trace.stop(proto::TraceRef { id: args.trace }).await).into_inner();
        let mut lines = vec![info_text(&info)];
        let page = proto::TraceRecordsRequest { id: args.trace, from: 0, limit: SHOWN };
        let page = tri!(self, trace.records(page).await).into_inner();
        lines.extend(page.records.iter().map(record_text));
        if page.total > u64::from(SHOWN) {
            lines.push(format!(
                "... ps2_trace_records shows the other {}",
                page.total - u64::from(SHOWN)
            ));
        }
        ok(lines.join("\n"))
    }

    #[tool(description = "A stopped trace's records, in order.")]
    async fn ps2_trace_records(
        &self,
        Parameters(args): Parameters<TraceRecordsArgs>,
    ) -> ToolResult {
        let request = proto::TraceRecordsRequest {
            id: args.trace,
            from: args.from.unwrap_or(0),
            limit: args.limit.unwrap_or(SHOWN),
        };
        let page =
            tri!(self, TraceClient::new(self.channel.clone()).records(request).await).into_inner();
        let mut lines = vec![format!("{} records", page.total)];
        lines.extend(page.records.iter().map(record_text));
        ok(lines.join("\n"))
    }

    #[tool(description = "The code a stopped trace saw run, as address ranges and the indexed \
        functions in them; with `without`, only what did not run in that other trace (\"what \
        runs when I fire\": a trace while firing, without one while not).")]
    async fn ps2_coverage(&self, Parameters(args): Parameters<CoverageArgs>) -> ToolResult {
        let request = proto::CoverageRequest { id: args.trace, without: args.without };
        let reply =
            tri!(self, TraceClient::new(self.channel.clone()).coverage(request).await).into_inner();
        if reply.ranges.is_empty() {
            return ok("no code");
        }
        let mut lines = vec![format!(
            "{} instructions in {} ranges, {} indexed functions start in them",
            reply.instructions,
            reply.ranges.len(),
            reply.functions.len()
        )];
        if !reply.functions.is_empty() {
            let shown: Vec<String> =
                reply.functions.iter().take(SHOWN as usize).map(|f| format!("{f:08x}")).collect();
            lines.push(format!("functions: {}", shown.join(" ")));
        }
        lines.extend(
            reply
                .ranges
                .iter()
                .take(SHOWN as usize)
                .map(|r| format!("{:08x}-{:08x}", r.start, r.start + r.length - 4)),
        );
        if reply.ranges.len() > SHOWN as usize {
            lines.push(format!("... {} more ranges", reply.ranges.len() - SHOWN as usize));
        }
        ok(lines.join("\n"))
    }

    #[tool(description = "Who called whom in a stopped trace (traced with calls), by function, \
        most calls first.")]
    async fn ps2_call_graph(&self, Parameters(args): Parameters<TraceRefArgs>) -> ToolResult {
        let request = proto::TraceRef { id: args.trace };
        let reply = tri!(self, TraceClient::new(self.channel.clone()).call_graph(request).await)
            .into_inner();
        if reply.edges.is_empty() {
            return ok("no calls (was the trace started with calls?)");
        }
        let name = |address: u32, name: &str| {
            if name.is_empty() {
                format!("{address:08x}")
            } else {
                format!("{name} ({address:08x})")
            }
        };
        let lines: Vec<String> = reply
            .edges
            .iter()
            .take(200)
            .map(|e| {
                format!(
                    "{:>6}x {} -> {}",
                    e.count,
                    name(e.caller, &e.caller_name),
                    name(e.callee, &e.callee_name)
                )
            })
            .collect();
        ok(lines.join("\n"))
    }

    #[tool(description = "The EE's or the IOP's threads, as their kernels keep them: state, \
        where each runs or will resume, its stack and priority.")]
    async fn ps2_threads(&self, Parameters(args): Parameters<ThreadsArgs>) -> ToolResult {
        let mut os = OsClient::new(self.channel.clone());
        let threads = match args.cpu.as_deref().unwrap_or("ee") {
            "ee" => tri!(self, os.ee_threads(Empty {}).await),
            "iop" => tri!(self, os.iop_threads(Empty {}).await),
            other => return fail(format!("cpu is ee or iop, not {other:?}")),
        }
        .into_inner()
        .threads;
        if threads.is_empty() {
            return ok("no threads (is the kernel up?)");
        }
        let lines: Vec<String> = threads
            .iter()
            .map(|t| {
                format!(
                    "thread {:>3} {:<10} pc {:08x} sp {:08x} entry {:08x} priority {} stack {:08x}+{:#x}{}",
                    t.id,
                    state_name(t.state),
                    t.pc,
                    t.sp,
                    t.entry,
                    t.priority,
                    t.stack,
                    t.stack_size,
                    if t.wait_kind != 0 { format!(" waits ({}) on {}", t.wait_kind, t.wait_id) } else { String::new() }
                )
            })
            .collect();
        ok(lines.join("\n"))
    }

    #[tool(description = "The IOP's loaded modules: name, version, where their code is.")]
    async fn ps2_modules(&self) -> ToolResult {
        let modules = tri!(self, OsClient::new(self.channel.clone()).iop_modules(Empty {}).await)
            .into_inner()
            .modules;
        if modules.is_empty() {
            return ok("no modules (is the IOP kernel up?)");
        }
        let lines: Vec<String> = modules
            .iter()
            .map(|m| {
                format!(
                    "{:<24} {}.{:02} text {:08x}+{:#x} entry {:08x}",
                    m.name,
                    m.version >> 8,
                    m.version & 0xff,
                    m.text,
                    m.text_size,
                    m.entry
                )
            })
            .collect();
        ok(lines.join("\n"))
    }

    #[tool(description = "The calls the EE is in (or an EE thread is), innermost first: each \
        frame's PC or return address, its function and stack. Function starts come from \
        ps2_build_index when built.")]
    async fn ps2_stack(&self, Parameters(args): Parameters<StackArgs>) -> ToolResult {
        let request = proto::StackWalkRequest { thread: args.thread };
        let frames = tri!(self, OsClient::new(self.channel.clone()).stack_walk(request).await)
            .into_inner()
            .frames;
        let lines: Vec<String> = frames
            .iter()
            .enumerate()
            .map(|(k, f)| {
                let function = match (f.entry, f.function.as_str()) {
                    (_, name) if !name.is_empty() => format!(" in {name}"),
                    (Some(entry), _) => format!(" in fn_{entry:08x}"),
                    (None, _) => String::new(),
                };
                format!("#{k:<2} {:08x}{function}  sp {:08x} frame {:#x}", f.pc, f.sp, f.stack_size)
            })
            .collect();
        ok(lines.join("\n"))
    }
}
