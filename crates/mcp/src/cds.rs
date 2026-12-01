//! Tools for writing code: the assembler, and Code Designer Script (CDS)
//! compiled and applied. Assembling and compiling need no emulator.

use std::{collections::HashMap, path::PathBuf};

use ps2_cds::{Access, Compiled, Options, Severity, Sidecar};
use ps2_debug_server::proto::{
    self, AddressSpace, breakpoints_client::BreakpointsClient, memory_client::MemoryClient,
    patches_client::PatchesClient,
};
use ps2_ee::asm::{Cpu, assemble_source};
use rmcp::{handler::server::wrapper::Parameters, tool, tool_router};
use schemars::JsonSchema;
use serde::Deserialize;

use crate::{Ps2Tools, ToolResult, devices::patch_text, fail, ok, text};

/// `ps2_asm`.
#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct AsmArgs {
    /// Instructions, one a line, in Code Designer's syntax (`addiu v0,
    /// zero, 5`, `lw $t0, $10($sp)`; branch and jump operands are
    /// absolute targets). `name:` lines define labels other lines use.
    pub(crate) source: String,
    /// Address of the first line (default 0).
    pub(crate) at: Option<String>,
    /// `ee` (R5900, the default) or `iop` (R3000A).
    pub(crate) cpu: Option<String>,
}

/// `ps2_cds_compile` and `ps2_cds_apply`.
#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct CdsArgs {
    /// The script's text; or give `path`.
    pub(crate) source: Option<String>,
    /// A `.cds` file to compile (its `include`s are relative to it).
    pub(crate) path: Option<String>,
    /// A folder of Code Designer label sets (Studio's `labels/<serial>`)
    /// whose names `:refs` may use.
    pub(crate) labels: Option<String>,
    /// ps2_cds_apply: the patch's name (default: the file's name, or `cds`).
    /// Applying again under the same name replaces it.
    pub(crate) name: Option<String>,
    /// ps2_cds_apply: `patch` (default) applies every code at the start of
    /// every field, as Code Designer's cheat engine would, so code the game
    /// reloads stays patched; `write` writes the assembled words once and
    /// patches only the cheat-engine codes (raw codes, freeze, cond,
    /// timer).
    pub(crate) mode: Option<String>,
}

impl CdsArgs {
    fn compile(&self) -> Result<Compiled, String> {
        let labels = self.labels.as_deref().map(|d| ps2_cds::load_labels(d.as_ref()));
        let labels: HashMap<String, u32> = labels.unwrap_or_default();
        match (&self.source, &self.path) {
            (Some(source), None) => {
                Ok(ps2_cds::compile(source, &Options { base_dir: None, labels }))
            }
            (None, Some(path)) => {
                ps2_cds::compile_file(path.as_ref(), labels).map_err(|e| format!("{path}: {e}"))
            }
            _ => Err("give the script as `source` or as `path`, not both".into()),
        }
    }

    fn patch_name(&self) -> String {
        if let Some(name) = &self.name {
            return name.clone();
        }
        let stem = self.path.as_deref().map(PathBuf::from);
        stem.and_then(|p| p.file_stem().map(|s| s.to_string_lossy().into_owned()))
            .unwrap_or_else(|| "cds".into())
    }
}

fn cpu(name: Option<&str>) -> Result<Cpu, String> {
    match name.unwrap_or("ee") {
        "ee" => Ok(Cpu::R5900),
        "iop" => Ok(Cpu::R3000),
        other => Err(format!("cpu is ee or iop, not `{other}`")),
    }
}

/// Diagnostics as `line:column: severity CODE: message` lines.
fn diagnostics_text(compiled: &Compiled) -> String {
    let mut text = String::new();
    for d in &compiled.diagnostics {
        let severity = match d.severity {
            Severity::Error => "error",
            Severity::Warning => "warning",
        };
        let code = d.code.as_deref().map(|c| format!(" {c}")).unwrap_or_default();
        text += &format!("{}:{}: {severity}{code}: {}\n", d.line, d.column, d.message);
    }
    text
}

fn sidecar_text(s: &Sidecar) -> String {
    match s {
        Sidecar::Assert { address, equal, value, line } => {
            let op = if *equal { "==" } else { "!=" };
            format!("line {line}: assert mem[{address:08X}] {op} {value:08X}")
        }
        Sidecar::Breakpoint { address, line } => format!("line {line}: breakpoint {address:08X}"),
        Sidecar::Watchpoint { address, size, access, line } => {
            format!("line {line}: watchpoint {access:?} {address:08X}, {size} bytes")
        }
        Sidecar::Log { message, line } => format!("line {line}: log {message:?}"),
    }
}

/// The compile result an assistant reads: diagnostics, then the codes.
fn compiled_text(compiled: &Compiled) -> String {
    let errors = compiled.diagnostics.iter().filter(|d| d.severity == Severity::Error).count();
    let mut text = format!(
        "{} codes, {} words; {errors} errors, {} warnings\n",
        compiled.codes.len(),
        compiled.words.len(),
        compiled.diagnostics.len() - errors
    );
    text += &diagnostics_text(compiled);
    for s in &compiled.sidecars {
        text += &sidecar_text(s);
        text.push('\n');
    }
    text += &compiled.code_text();
    text
}

/// Whether a code is one the assembled words made (`2AAAAAAA` at a word's
/// address), rather than a cheat-engine code.
fn is_word_code(code: &ps2_cds::Code, words: &[(u32, u32)]) -> bool {
    code.code >> 28 == 2
        && words.iter().any(|&(a, w)| a & 0x0fff_ffff == code.code & 0x0fff_ffff && w == code.value)
}

/// Words grouped into runs of consecutive addresses, as bytes.
fn runs(words: &[(u32, u32)]) -> Vec<(u32, Vec<u8>)> {
    let mut runs: Vec<(u32, Vec<u8>)> = Vec::new();
    for &(address, word) in words {
        match runs.last_mut() {
            Some((start, bytes)) if *start as usize + bytes.len() == address as usize => {
                bytes.extend(word.to_le_bytes());
            }
            _ => runs.push((address, word.to_le_bytes().to_vec())),
        }
    }
    runs
}

#[tool_router(router = cds_router, vis = "pub(crate)")]
impl Ps2Tools {
    #[tool(description = "Assemble MIPS instructions (no emulator needed): each line's address, \
        word and disassembly, or why it does not assemble. Code Designer's syntax: registers \
        as `t0`/`$t0`/`$8`, numbers as decimal, `0x`/`$` hex; pseudo-instructions li, la, move, \
        b, beqz, bnez, nop. Words go into memory little-endian.")]
    async fn ps2_asm(&self, Parameters(args): Parameters<AsmArgs>) -> ToolResult {
        let at = tri!(self, args.at.as_deref().map_or(Ok(0), text::address));
        let cpu = tri!(self, cpu(args.cpu.as_deref()));
        let mut out = String::new();
        let mut failed = false;
        for line in assemble_source(&args.source, at, cpu, &HashMap::new()) {
            match line.word {
                Ok(word) => {
                    let text = ps2_ee::disassemble(ps2_ee::Instruction(word), line.address);
                    out += &format!("{:08x}  {word:08x}  {text}\n", line.address);
                }
                Err(e) => {
                    failed = true;
                    out += &format!("line {}, column {}: {}\n", line.line, e.column, e.message);
                }
            }
        }
        if failed { fail(out) } else { ok(out) }
    }

    #[tool(description = "Compile a Code Designer Script (CDS) without applying it (no \
        emulator needed): its diagnostics (line:column: severity CODE: message), sidecars and \
        cheat codes. CDS: `address $00100000` then instructions, `name:` labels and `:name` \
        references, hexcode, string, li/la/setreg, mem[]/load/store/pointer, freeze, \
        cond/endcond, timer/endtimer, assert, breakpoint, watchpoint, log, scope, and the \
        preprocessor (const, alias, macro/endmacro, include, if/else/endif, while, repeat, \
        function). `labels` lets :refs name a game's label sets.")]
    async fn ps2_cds_compile(&self, Parameters(args): Parameters<CdsArgs>) -> ToolResult {
        let compiled = tri!(self, args.compile());
        let text = compiled_text(&compiled);
        if compiled.has_errors() { fail(text) } else { ok(text) }
    }

    #[tool(description = "Compile a CDS script and apply it to the running game: check its \
        asserts against memory (nothing is applied if one fails), set its codes as a named \
        patch (ps2_patches lists it, ps2_enable_patch turns it off, ps2_remove_patch removes \
        it), and add its breakpoints and watchpoints. A script with errors is not applied. \
        Arguments as for ps2_cds_compile, plus `name` and `mode`.")]
    async fn ps2_cds_apply(&self, Parameters(args): Parameters<CdsArgs>) -> ToolResult {
        let write = match args.mode.as_deref().unwrap_or("patch") {
            "patch" => false,
            "write" => true,
            other => return fail(format!("mode is patch or write, not `{other}`")),
        };
        let compiled = tri!(self, args.compile());
        if compiled.has_errors() {
            return fail(format!(
                "not applied: the script has errors\n{}",
                compiled_text(&compiled)
            ));
        }
        let mut report = diagnostics_text(&compiled);
        let mut memory = MemoryClient::new(self.channel.clone());
        for s in &compiled.sidecars {
            let Sidecar::Assert { address, equal, value, line } = *s else { continue };
            let request = proto::ReadRequest {
                space: AddressSpace::EeVirtual.into(),
                offset: address.into(),
                length: 4,
            };
            let data = tri!(self, memory.read(request).await).into_inner().data;
            let Ok(bytes) = <[u8; 4]>::try_from(data.as_slice()) else {
                return fail(format!("not applied: line {line}: nothing mapped at {address:08X}"));
            };
            let found = u32::from_le_bytes(bytes);
            if (found == value) != equal {
                let op = if equal { "==" } else { "!=" };
                return fail(format!(
                    "not applied: line {line}: assert mem[{address:08X}] {op} {value:08X} \
                     failed (it holds {found:08X})"
                ));
            }
            report += &format!("line {line}: assert held ({address:08X} = {found:08X})\n");
        }
        let codes: Vec<_> = if write {
            for (address, bytes) in runs(&compiled.words) {
                let length = bytes.len();
                let request = proto::WriteRequest {
                    space: AddressSpace::EeVirtual.into(),
                    offset: address.into(),
                    data: bytes,
                };
                let reply = tri!(self, memory.write(request).await).into_inner();
                if let Some(at) = reply.unmapped_at {
                    return fail(format!("{report}wrote part of it; nothing mapped at {at:#x}"));
                }
                report += &format!("wrote {length} bytes at {address:08X}\n");
            }
            compiled.codes.iter().filter(|c| !is_word_code(c, &compiled.words)).collect()
        } else {
            compiled.codes.iter().collect()
        };
        if !codes.is_empty() {
            let request = proto::SetPatchRequest {
                name: args.patch_name(),
                codes: codes.iter().map(|c| format!("{:08X} {:08X}\n", c.code, c.value)).collect(),
                enabled: true,
            };
            let info = tri!(self, PatchesClient::new(self.channel.clone()).set(request).await)
                .into_inner();
            report += &patch_text(&info);
            report.push('\n');
        }
        let mut points = BreakpointsClient::new(self.channel.clone());
        for s in &compiled.sidecars {
            match *s {
                Sidecar::Breakpoint { address, line } => {
                    let request = proto::SetBreakpointRequest {
                        client: tri!(self, self.client_id().await),
                        address,
                        condition: None,
                        hit_count: 0,
                        action: proto::Action::Break.into(),
                    };
                    let id = tri!(self, points.set_breakpoint(request).await).into_inner().id;
                    report += &format!("line {line}: breakpoint {id} at {address:08X}\n");
                }
                Sidecar::Watchpoint { address, size, access, line } => {
                    let kind = match access {
                        Access::Read => proto::AccessKind::Read,
                        Access::Write => proto::AccessKind::Write,
                        Access::ReadWrite => proto::AccessKind::ReadWrite,
                    };
                    let request = proto::SetWatchpointRequest {
                        client: tri!(self, self.client_id().await),
                        space: AddressSpace::EeVirtual.into(),
                        offset: address.into(),
                        length: size.into(),
                        kind: kind.into(),
                        value: None,
                        action: proto::Action::Break.into(),
                    };
                    let id = tri!(self, points.set_watchpoint(request).await).into_inner().id;
                    report += &format!("line {line}: watchpoint {id} on {address:08X}\n");
                }
                Sidecar::Log { ref message, line } => {
                    report += &format!("line {line}: {message}\n");
                }
                Sidecar::Assert { .. } => {}
            }
        }
        ok(report)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words_group_into_runs_and_word_codes_are_told_apart() {
        let words = [(0x0010_0000, 1), (0x0010_0004, 2), (0x0010_0010, 3)];
        let runs = runs(&words);
        assert_eq!(runs.len(), 2);
        assert_eq!(runs[0], (0x0010_0000, vec![1, 0, 0, 0, 2, 0, 0, 0]));
        let code = |code, value| ps2_cds::Code { code, value, line: 1 };
        assert!(is_word_code(&code(0x2010_0004, 2), &words));
        assert!(!is_word_code(&code(0x2010_0004, 9), &words));
        assert!(!is_word_code(&code(0x0010_0004, 2), &words));
    }
}
