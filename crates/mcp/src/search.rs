//! Tools for finding where a game keeps a value: scans narrowed down
//! scan by scan, pointer chains to what they find, and snapshots of
//! memory compared with each other. Sessions and copies stay in the
//! emulator; these tools page through them. Save states of the whole
//! machine (CDP's `State` service, on the same port) go back to a moment.

use ps2_debug_server::proto::{
    self, AddressSpace, Compare, ValueKind, search_client::SearchClient,
    snapshots_client::SnapshotsClient,
};
use rmcp::{handler::server::wrapper::Parameters, tool, tool_router};
use schemars::JsonSchema;
use serde::Deserialize;

use ps2_debug_server::cdp_proto::{
    self as cdp, load_state_request, save_state_request, state_client::StateClient,
};

use crate::{Ps2Tools, ToolResult, fail, ok, text};

/// Results a scan shows by itself.
const SHOWN: u32 = 20;

/// `ps2_scan`.
#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct ScanArgs {
    /// A scan to narrow down (from an earlier ps2_scan); without one, a
    /// first scan starts a new session.
    pub(crate) scan: Option<u32>,
    /// exact (default), not, greater, less, between, unknown (first scans);
    /// changed, unchanged, increased, decreased, increased_by,
    /// decreased_by (next scans, against the scan before).
    pub(crate) compare: Option<String>,
    /// The value: decimal or 0x hex; floats equal it when they round to it
    /// as typed; text; or hex bytes with ?? for any byte.
    pub(crate) value: Option<String>,
    /// The upper bound for `between`.
    pub(crate) value2: Option<String>,
    /// First scans: u8, u16, u32 (default), u64, i8, i16, i32, i64, f32,
    /// f64, string or bytes.
    #[serde(rename = "type")]
    pub(crate) value_type: Option<String>,
    /// First scans: ee (main RAM, default), iop or scratchpad.
    pub(crate) region: Option<String>,
    /// First scans: where to scan (default the whole region); EE addresses
    /// in any alias.
    pub(crate) start: Option<String>,
    pub(crate) end: Option<String>,
}

/// `ps2_scan_results`.
#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct ScanResultsArgs {
    pub(crate) scan: u32,
    /// First result to show (default 0).
    pub(crate) from: Option<u64>,
    /// Results to show (default 100, at most 10000).
    pub(crate) limit: Option<u32>,
}

/// `ps2_undo_scan`, `ps2_end_scan`.
#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct ScanRefArgs {
    pub(crate) scan: u32,
}

/// `ps2_find_pointers`.
#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct FindPointersArgs {
    /// EE address of the value.
    pub(crate) target: String,
    /// Pointers per chain, at most (default 4, at most 8).
    pub(crate) max_depth: Option<u32>,
    /// Largest offset after each pointer (default 0x1000).
    pub(crate) max_offset: Option<String>,
    /// Where chains may start (default 0x100000 to the end of RAM): the
    /// game's static data makes the useful bases.
    pub(crate) base_start: Option<String>,
    pub(crate) base_end: Option<String>,
    /// Chains to find, at most (default 100).
    pub(crate) limit: Option<u32>,
}

/// `ps2_check_pointers`.
#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct CheckPointersArgs {
    /// Chains as ps2_find_pointers shows them: `00100010 +20 +8` (hex).
    pub(crate) chains: Vec<String>,
    /// Keep only chains that lead here now.
    pub(crate) target: Option<String>,
}

/// `ps2_snapshot`.
#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct SnapshotArgs {
    /// A name to tell it by.
    pub(crate) name: String,
    /// ee (main RAM, default), iop or scratchpad.
    pub(crate) region: Option<String>,
}

/// `ps2_save_state` and `ps2_load_state`: a slot or a file.
#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct StateArgs {
    /// A slot kept in the emulator for this session, 0 to 9.
    pub(crate) slot: Option<u32>,
    /// Or a file on the emulator's machine.
    pub(crate) path: Option<String>,
}

impl StateArgs {
    /// Where the state is, as a slot or a path; exactly one must be given.
    fn place(self) -> Result<Result<u32, String>, String> {
        match (self.slot, self.path) {
            (Some(slot), None) => Ok(Ok(slot)),
            (None, Some(path)) => Ok(Err(path)),
            _ => Err("give a slot (0-9) or a path, one of them".into()),
        }
    }
}

/// `ps2_diff`.
#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct DiffArgs {
    /// The earlier snapshot's id.
    pub(crate) before: u32,
    /// The later one's; memory now when left out.
    pub(crate) after: Option<u32>,
    /// Compare in words of this many bytes (default 4).
    pub(crate) unit: Option<u32>,
    /// First offset to compare (default 0).
    pub(crate) from: Option<String>,
    /// Changed spans to show (default 100).
    pub(crate) limit: Option<u32>,
}

fn compare(name: Option<&str>) -> Result<Compare, String> {
    Ok(match name.unwrap_or("exact") {
        "exact" => Compare::Exact,
        "not" => Compare::Not,
        "greater" => Compare::Greater,
        "less" => Compare::Less,
        "between" => Compare::Between,
        "unknown" => Compare::Unknown,
        "changed" => Compare::Changed,
        "unchanged" => Compare::Unchanged,
        "increased" => Compare::Increased,
        "decreased" => Compare::Decreased,
        "increased_by" => Compare::IncreasedBy,
        "decreased_by" => Compare::DecreasedBy,
        other => return Err(format!("no comparison {other:?}")),
    })
}

/// A type name as kind, size and signedness.
fn value_type(name: Option<&str>) -> Result<(ValueKind, u32, bool), String> {
    Ok(match name.unwrap_or("u32") {
        "u8" => (ValueKind::ValueInt, 1, false),
        "u16" => (ValueKind::ValueInt, 2, false),
        "u32" => (ValueKind::ValueInt, 4, false),
        "u64" => (ValueKind::ValueInt, 8, false),
        "i8" => (ValueKind::ValueInt, 1, true),
        "i16" => (ValueKind::ValueInt, 2, true),
        "i32" => (ValueKind::ValueInt, 4, true),
        "i64" => (ValueKind::ValueInt, 8, true),
        "f32" => (ValueKind::ValueFloat, 4, false),
        "f64" => (ValueKind::ValueDouble, 8, false),
        "string" => (ValueKind::ValueString, 0, false),
        "bytes" => (ValueKind::ValueBytes, 0, false),
        other => return Err(format!("no value type {other:?}")),
    })
}

fn region(name: Option<&str>) -> Result<AddressSpace, String> {
    Ok(match name.unwrap_or("ee") {
        "ee" => AddressSpace::EeRam,
        "iop" => AddressSpace::IopRam,
        "scratchpad" => AddressSpace::Scratchpad,
        other => Err(format!("regions are ee, iop or scratchpad, not {other:?}"))?,
    })
}

/// An address in `space`: EE addresses fold to physical RAM.
fn offset(space: AddressSpace, text: &str) -> Result<u64, String> {
    let address = text::address(text)?;
    Ok(u64::from(match space {
        AddressSpace::EeRam => address & 0x01ff_ffff,
        AddressSpace::IopRam => address & 0x001f_ffff,
        _ => address & 0x3fff,
    }))
}

fn chain_text(chain: &proto::PointerChain) -> String {
    let offsets: String = chain.offsets.iter().map(|o| format!(" +{o:x}")).collect();
    format!("{:08x}{offsets}", chain.base)
}

fn parse_chain(text: &str) -> Result<proto::PointerChain, String> {
    let mut parts =
        text.split(|c: char| c.is_whitespace() || c == '+' || c == ',').filter(|p| !p.is_empty());
    let hex = |p: &str| {
        u32::from_str_radix(p.trim_start_matches("0x"), 16)
            .map_err(|_| format!("{p:?} in {text:?} is not hex"))
    };
    let base = hex(parts.next().ok_or_else(|| format!("{text:?} is not a chain"))?)?;
    let offsets = parts.map(hex).collect::<Result<Vec<_>, _>>()?;
    if offsets.is_empty() {
        return Err(format!("{text:?} has no offsets"));
    }
    Ok(proto::PointerChain { base, offsets, leads_to: None })
}

fn scan_summary(info: &proto::ScanInfo) -> String {
    format!(
        "scan {}: {} candidates after {} scan{} ({} ms){}",
        info.id,
        info.count,
        info.scans,
        if info.scans == 1 { "" } else { "s" },
        info.millis,
        if info.can_undo { "; ps2_undo_scan goes back one" } else { "" }
    )
}

fn result_lines(page: &proto::ScanResultsPage) -> Vec<String> {
    page.results
        .iter()
        .map(|r| {
            let now = if r.current_text.is_empty() || r.current_text == r.previous_text {
                String::new()
            } else {
                format!("  (now {})", r.current_text)
            };
            format!("{:08x}  {}{now}", r.address, r.previous_text)
        })
        .collect()
}

#[tool_router(router = search_router, vis = "pub(crate)")]
impl Ps2Tools {
    #[tool(description = "Find where a game keeps a value, the way a cheat search does: a first \
        scan of memory for a value (or `unknown`), then scans that narrow the candidates down \
        (`scan` set) by how the value changed since the scan before: decreased_by 10 after \
        taking damage, unchanged, increased... Shows the first candidates; the session and its \
        memory stay in the emulator.")]
    async fn ps2_scan(&self, Parameters(args): Parameters<ScanArgs>) -> ToolResult {
        let compare = tri!(self, compare(args.compare.as_deref()));
        let mut search = SearchClient::new(self.channel.clone());
        let info = match args.scan {
            Some(id) => {
                let request = proto::NextScanRequest {
                    id,
                    compare: compare.into(),
                    value: args.value.unwrap_or_default(),
                    value2: args.value2.unwrap_or_default(),
                    hex: false,
                };
                tri!(self, search.next_scan(request).await).into_inner()
            }
            None => {
                let (kind, size, signed) = tri!(self, value_type(args.value_type.as_deref()));
                let space = tri!(self, region(args.region.as_deref()));
                let start = match args.start.as_deref() {
                    Some(t) => tri!(self, offset(space, t)),
                    None => 0,
                };
                let end = match args.end.as_deref() {
                    Some(t) => tri!(self, offset(space, t)),
                    None => 0,
                };
                let request = proto::NewScanRequest {
                    space: space.into(),
                    start,
                    end,
                    kind: kind.into(),
                    size,
                    signed,
                    hex: false,
                    compare: compare.into(),
                    value: args.value.unwrap_or_default(),
                    value2: args.value2.unwrap_or_default(),
                    step: 0,
                };
                tri!(self, search.new_scan(request).await).into_inner()
            }
        };
        let mut lines = vec![scan_summary(&info)];
        if info.count > 0 {
            let request =
                proto::ScanResultsRequest { id: info.id, from: 0, limit: SHOWN, current: false };
            let page = tri!(self, search.scan_results(request).await).into_inner();
            lines.extend(result_lines(&page));
            if info.count > u64::from(SHOWN) {
                lines.push(format!(
                    "... ps2_scan_results shows the other {}",
                    info.count - u64::from(SHOWN)
                ));
            }
        }
        ok(lines.join("\n"))
    }

    #[tool(description = "A scan's candidates: address, value at the last scan, and now.")]
    async fn ps2_scan_results(&self, Parameters(args): Parameters<ScanResultsArgs>) -> ToolResult {
        let request = proto::ScanResultsRequest {
            id: args.scan,
            from: args.from.unwrap_or(0),
            limit: args.limit.unwrap_or(100),
            current: true,
        };
        let page = tri!(self, SearchClient::new(self.channel.clone()).scan_results(request).await)
            .into_inner();
        let mut lines = vec![format!("{} candidates", page.count)];
        lines.extend(result_lines(&page));
        ok(lines.join("\n"))
    }

    #[tool(description = "Undo a scan's last narrowing (one step).")]
    async fn ps2_undo_scan(&self, Parameters(args): Parameters<ScanRefArgs>) -> ToolResult {
        let request = proto::ScanRef { id: args.scan };
        let info = tri!(self, SearchClient::new(self.channel.clone()).undo_scan(request).await)
            .into_inner();
        ok(scan_summary(&info))
    }

    #[tool(description = "End a scan session (the emulator keeps at most 8).")]
    async fn ps2_end_scan(&self, Parameters(args): Parameters<ScanRefArgs>) -> ToolResult {
        let request = proto::ScanRef { id: args.scan };
        tri!(self, SearchClient::new(self.channel.clone()).end_scan(request).await);
        ok(format!("ended scan {}", args.scan))
    }

    #[tool(description = "Pointer chains from static memory to an address in EE main RAM, so a \
        value that moves (a player's health in an object the game allocates) can be found again: \
        `base +o1 +o2` reads the word at base, adds o1, reads there, adds o2, and lands on the \
        target. Check them again with ps2_check_pointers after the value moves.")]
    async fn ps2_find_pointers(
        &self,
        Parameters(args): Parameters<FindPointersArgs>,
    ) -> ToolResult {
        let target = tri!(self, self.resolve(&args.target).await);
        let number = |t: &Option<String>| t.as_deref().map(text::address).transpose();
        let request = proto::FindPointersRequest {
            target,
            max_depth: args.max_depth.unwrap_or(0),
            max_offset: tri!(self, number(&args.max_offset)).unwrap_or(0),
            base_start: tri!(self, number(&args.base_start)).map_or(0, |a| a & 0x1fff_ffff),
            base_end: tri!(self, number(&args.base_end)).map_or(0, |a| a & 0x1fff_ffff),
            limit: args.limit.unwrap_or(100),
            unaligned: false,
        };
        let reply =
            tri!(self, SearchClient::new(self.channel.clone()).find_pointers(request).await)
                .into_inner();
        if reply.chains.is_empty() {
            return ok(format!("no chains to {target:08x} ({} ms)", reply.millis));
        }
        let mut lines = vec![format!(
            "{}{} chains to {target:08x} ({} ms), the shortest first:",
            reply.chains.len(),
            if reply.limited { "+" } else { "" },
            reply.millis
        )];
        lines.extend(reply.chains.iter().map(chain_text));
        ok(lines.join("\n"))
    }

    #[tool(description = "Where pointer chains (from ps2_find_pointers) lead now; with `target`, \
        only the ones that still reach it.")]
    async fn ps2_check_pointers(
        &self,
        Parameters(args): Parameters<CheckPointersArgs>,
    ) -> ToolResult {
        let chains =
            tri!(self, args.chains.iter().map(|c| parse_chain(c)).collect::<Result<Vec<_>, _>>());
        let target = match args.target.as_deref() {
            Some(t) => Some(tri!(self, self.resolve(t).await)),
            None => None,
        };
        let request = proto::CheckPointersRequest { chains, target };
        let reply =
            tri!(self, SearchClient::new(self.channel.clone()).check_pointers(request).await)
                .into_inner();
        if reply.chains.is_empty() {
            return ok("no chain leads there now");
        }
        let lines: Vec<String> = reply
            .chains
            .iter()
            .map(|c| match c.leads_to {
                Some(at) => format!("{} -> {at:08x}", chain_text(c)),
                None => format!("{} -> unreadable", chain_text(c)),
            })
            .collect();
        ok(lines.join("\n"))
    }

    #[tool(description = "Copy a region of memory (kept in the emulator, at most 8) to compare \
        with ps2_diff later.")]
    async fn ps2_snapshot(&self, Parameters(args): Parameters<SnapshotArgs>) -> ToolResult {
        let space = tri!(self, region(args.region.as_deref()));
        let request = proto::TakeSnapshotRequest { name: args.name, space: space.into() };
        let info =
            tri!(self, SnapshotsClient::new(self.channel.clone()).take(request).await).into_inner();
        ok(format!(
            "snapshot {} \"{}\": {:#x} bytes at field {}",
            info.id, info.name, info.size, info.field
        ))
    }

    #[tool(description = "Where memory changed between two snapshots, or since one: offsets, \
        lengths and the first bytes before and after.")]
    async fn ps2_diff(&self, Parameters(args): Parameters<DiffArgs>) -> ToolResult {
        let request = proto::DiffRequest {
            before: args.before,
            after: args.after,
            unit: args.unit.unwrap_or(4),
            from: match args.from.as_deref() {
                Some(t) => tri!(self, text::number(t)),
                None => 0,
            },
            limit: args.limit.unwrap_or(100),
        };
        let reply =
            tri!(self, SnapshotsClient::new(self.channel.clone()).diff(request).await).into_inner();
        if reply.spans.is_empty() {
            return ok("no changes");
        }
        let hex = |b: &[u8]| b.iter().map(|x| format!("{x:02x}")).collect::<Vec<_>>().join(" ");
        let mut lines: Vec<String> = reply
            .spans
            .iter()
            .map(|s| {
                let shown = s.before.len().min(16);
                format!(
                    "{:08x} +{:<4} {} -> {}",
                    s.offset,
                    s.length,
                    hex(&s.before[..shown]),
                    hex(&s.after[..shown.min(s.after.len())])
                )
            })
            .collect();
        if let Some(next) = reply.next {
            lines.push(format!("... more from {next:#x}"));
        }
        ok(lines.join("\n"))
    }

    #[tool(description = "Save the whole machine (both CPUs, all memory, the GS and its video \
        memory, VUs, sound, drives, every device) to a slot (0-9, kept in the emulator for this \
        session) or a file on the emulator's machine; ps2_load_state goes back to that moment. \
        The BIOS, disc, memory cards and hard disk are not in it.")]
    async fn ps2_save_state(&self, Parameters(args): Parameters<StateArgs>) -> ToolResult {
        use save_state_request::Target;
        let target = match tri!(self, args.place()) {
            Ok(slot) => Target::Slot(slot),
            Err(path) => Target::Path(path),
        };
        let request = cdp::SaveStateRequest { target: Some(target), with_screenshot: false };
        let reply =
            tri!(self, StateClient::new(self.channel.clone()).save(request).await).into_inner();
        let state = reply.state.unwrap_or_default();
        let place = state.slot.map_or(state.path, |slot| format!("slot {slot}"));
        ok(format!("saved to {place} ({} MiB)", state.size >> 20))
    }

    #[tool(description = "Load a save state from a slot or file (see ps2_save_state): the \
        whole machine goes back to that moment, paused if it is paused. A state that needs \
        another BIOS or disc is refused and nothing changes.")]
    async fn ps2_load_state(&self, Parameters(args): Parameters<StateArgs>) -> ToolResult {
        use load_state_request::Source;
        let (source, place) = match tri!(self, args.place()) {
            Ok(slot) => (Source::Slot(slot), format!("slot {slot}")),
            Err(path) => (Source::Path(path.clone()), path),
        };
        let request = cdp::LoadStateRequest { source: Some(source) };
        tri!(self, StateClient::new(self.channel.clone()).load(request).await);
        ok(format!("loaded {place}"))
    }

    #[tool(description = "The save state slots in use: slot, size and when each was saved.")]
    async fn ps2_list_states(&self) -> ToolResult {
        let request = cdp::ListStatesRequest {};
        let reply =
            tri!(self, StateClient::new(self.channel.clone()).list(request).await).into_inner();
        if reply.states.is_empty() {
            return ok("no slots in use");
        }
        let lines: Vec<String> = reply
            .states
            .iter()
            .map(|s| {
                let slot = s.slot.unwrap_or_default();
                format!(
                    "slot {slot}: {} MiB, saved at {} (Unix ms)",
                    s.size >> 20,
                    s.created_unix_ms
                )
            })
            .collect();
        ok(lines.join("\n"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chains_read_back_as_written() {
        let chain =
            proto::PointerChain { base: 0x10_0010, offsets: vec![0x20, 0x8], leads_to: None };
        assert_eq!(chain_text(&chain), "00100010 +20 +8");
        assert_eq!(parse_chain("00100010 +20 +8").unwrap(), chain);
        assert_eq!(parse_chain("0x00100010+0x20+0x8").unwrap(), chain);
        assert!(parse_chain("00100010").is_err());
    }
}
