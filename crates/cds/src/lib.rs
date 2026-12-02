//! Code Designer Script (CDS): the PS2 patch language Code Designer
//! defined, compiled here to what it was compiled to there: cheat codes
//! (32-bit writes for the assembled words, raw codes as written, `freeze`,
//! `cond` and `timer` blocks for the cheat engine), patch words (address and
//! word, for writing straight to memory) and sidecars (`assert`,
//! `breakpoint`, `watchpoint`, `log`), with Code Designer's diagnostics and
//! their codes (`CDS0002`...).
//!
//! The source goes through the [`preprocess`] pass (constants, aliases,
//! macros, includes, `if`/`while`/`repeat`, functions), then the two-pass
//! [`parse`]: label addresses first, then each line. Instructions are
//! assembled by [`ps2_ee::asm`]. A line in error never stops a compile.

mod parse;
mod preprocess;
mod text;

use std::collections::HashMap;
use std::path::{Path, PathBuf};

pub use parse::Access;

/// How bad a diagnostic is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Severity {
    /// The line did not compile as written.
    Error,
    /// It compiled, but probably not as meant (a clobbered register, an
    /// empty delay slot...).
    Warning,
}

/// Something about a line, with Code Designer's code for it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Diagnostic {
    /// Error or warning.
    pub severity: Severity,
    /// `CDS0002`..., when it has one.
    pub code: Option<String>,
    /// 1-based source line (for what a macro, include, function or block
    /// made: the line that made it).
    pub line: usize,
    /// 1-based column of the token it is about (1 for the whole line).
    pub column: usize,
    /// What is wrong.
    pub message: String,
}

impl Diagnostic {
    /// A diagnostic about `token` in `text` (found ignoring case; the whole
    /// line when absent), as Code Designer places them.
    pub(crate) fn at(
        severity: Severity,
        line: usize,
        message: String,
        text: &str,
        token: Option<&str>,
        code: Option<&str>,
    ) -> Self {
        let column = token
            .filter(|t| !t.is_empty())
            .and_then(|t| text.to_lowercase().find(&t.to_lowercase()))
            .map_or(1, |byte| text[..byte].chars().count() + 1);
        Self { severity, code: code.map(str::to_owned), line: line.max(1), column, message }
    }
}

/// A cheat code, in source order: `code value` (`2AAAAAAA VVVVVVVV` for an
/// assembled word), and the line it came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Code {
    /// The code word (`2AAAAAAA`, `E...`, raw).
    pub code: u32,
    /// Its value word.
    pub value: u32,
    /// The source line it came from.
    pub line: usize,
}

/// What the bridge does when a patch is applied, besides writing it.
#[allow(missing_docs)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Sidecar {
    /// `assert`: memory must (or must not) hold `value` before applying.
    Assert { address: u32, equal: bool, value: u32, line: usize },
    /// `breakpoint`: break on execution at `address`.
    Breakpoint { address: u32, line: usize },
    /// `watchpoint`: break on accesses to `size` bytes at `address`.
    Watchpoint { address: u32, size: u32, access: Access, line: usize },
    /// `log` / `print`: a message to show.
    Log { message: String, line: usize },
}

/// A compiled script.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Compiled {
    /// The cheat codes, in source order.
    pub codes: Vec<Code>,
    /// The words to write: (address, word), in source order. Raw codes and
    /// cheat-engine blocks are not among them.
    pub words: Vec<(u32, u32)>,
    /// What to do besides writing, in source order.
    pub sidecars: Vec<Sidecar>,
    /// Errors and warnings, preprocessor's first.
    pub diagnostics: Vec<Diagnostic>,
}

impl Compiled {
    /// Whether any diagnostic is an error.
    pub fn has_errors(&self) -> bool {
        self.diagnostics.iter().any(|d| d.severity == Severity::Error)
    }

    /// The codes as text, one `XXXXXXXX YYYYYYYY` a line.
    pub fn code_text(&self) -> String {
        self.codes.iter().map(|c| format!("{:08X} {:08X}\n", c.code, c.value)).collect()
    }
}

/// How to compile.
#[derive(Clone, Debug, Default)]
pub struct Options {
    /// Where `include` paths are relative to (the script's folder).
    pub base_dir: Option<PathBuf>,
    /// Labels from outside the script (a game's label sets): `:name`
    /// resolves to them unless the script defines the name itself. Names
    /// are matched ignoring case.
    pub labels: HashMap<String, u32>,
}

fn read_file(path: &Path) -> Option<String> {
    std::fs::read_to_string(path).ok()
}

/// Compiles a script, reading included files from the disk.
pub fn compile(source: &str, options: &Options) -> Compiled {
    compile_with(source, options, &read_file)
}

/// Compiles a script, reading included files with `read`.
pub fn compile_with(
    source: &str,
    options: &Options,
    read: &dyn Fn(&Path) -> Option<String>,
) -> Compiled {
    let mut pre = preprocess::Preprocessor::new(read);
    let (expanded, origin) = pre.process(source, options.base_dir.as_deref(), 0);
    let mut diagnostics = pre.diagnostics;
    let external: HashMap<String, u32> =
        options.labels.iter().map(|(k, &v)| (k.to_lowercase(), v)).collect();
    let mut parsed = parse::parse(&expanded, &external);
    // The parser numbers lines of the expanded text; report the source lines
    // they came from (Code Designer reports the expanded ones).
    let source_line = |line: usize| origin.get(line.wrapping_sub(1)).copied().unwrap_or(line);
    for d in &mut parsed.diagnostics {
        d.line = source_line(d.line);
    }
    for c in &mut parsed.codes {
        c.line = source_line(c.line);
    }
    for s in &mut parsed.sidecars {
        match s {
            Sidecar::Assert { line, .. }
            | Sidecar::Breakpoint { line, .. }
            | Sidecar::Watchpoint { line, .. }
            | Sidecar::Log { line, .. } => *line = source_line(*line),
        }
    }
    diagnostics.append(&mut parsed.diagnostics);
    Compiled { codes: parsed.codes, words: parsed.words, sidecars: parsed.sidecars, diagnostics }
}

/// Compiles a script file, its includes relative to it.
pub fn compile_file(path: &Path, labels: HashMap<String, u32>) -> std::io::Result<Compiled> {
    let source = std::fs::read_to_string(path)?;
    let options = Options { base_dir: path.parent().map(Path::to_path_buf), labels };
    Ok(compile(&source, &options))
}

impl Compiled {
    /// The result as JSON: `codes` (`[{code, value, line}]` with the codes
    /// as 8-digit hex), `words` (`[{address, word}]`), `sidecars` and
    /// `diagnostics` (`[{severity, code, line, column, message}]`), and
    /// `errors` (whether any diagnostic is an error).
    pub fn to_json(&self) -> serde_json::Value {
        use serde_json::json;
        let hex = |v: u32| format!("{v:08X}");
        let codes: Vec<_> = self
            .codes
            .iter()
            .map(|c| json!({"code": hex(c.code), "value": hex(c.value), "line": c.line}))
            .collect();
        let words: Vec<_> =
            self.words.iter().map(|&(a, w)| json!({"address": hex(a), "word": hex(w)})).collect();
        let sidecars: Vec<_> = self
            .sidecars
            .iter()
            .map(|s| match s {
                Sidecar::Assert { address, equal, value, line } => json!({
                    "kind": "assert", "address": hex(*address), "equal": equal,
                    "value": hex(*value), "line": line,
                }),
                Sidecar::Breakpoint { address, line } => {
                    json!({"kind": "breakpoint", "address": hex(*address), "line": line})
                }
                Sidecar::Watchpoint { address, size, access, line } => json!({
                    "kind": "watchpoint", "address": hex(*address), "size": size,
                    "access": match access {
                        Access::Read => "read",
                        Access::Write => "write",
                        Access::ReadWrite => "readwrite",
                    },
                    "line": line,
                }),
                Sidecar::Log { message, line } => {
                    json!({"kind": "log", "message": message, "line": line})
                }
            })
            .collect();
        let diagnostics: Vec<_> = self
            .diagnostics
            .iter()
            .map(|d| {
                json!({
                    "severity": match d.severity {
                        Severity::Error => "error",
                        Severity::Warning => "warning",
                    },
                    "code": d.code, "line": d.line, "column": d.column, "message": d.message,
                })
            })
            .collect();
        json!({
            "errors": self.has_errors(), "codes": codes, "words": words,
            "sidecars": sidecars, "diagnostics": diagnostics,
        })
    }
}

/// Labels from a folder of Code Designer label sets (`<set>.json`, as
/// Studio keeps them in `labels/<serial>/`): every entry with a plain
/// address and a name. Members (addresses through pointers) are known
/// only at run time and are left out. Files that are not label sets are
/// skipped, and so are sets of another CPU's addresses (scripts patch the
/// EE): those whose `space` is not `"ee"`, and Code Designer's IOP module
/// sets, named `IOP: <module>`.
pub fn load_labels(dir: &Path) -> HashMap<String, u32> {
    let mut labels = HashMap::new();
    let Ok(entries) = std::fs::read_dir(dir) else { return labels };
    let mut files: Vec<PathBuf> = entries
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|x| x.eq_ignore_ascii_case("json")))
        .collect();
    files.sort();
    for file in files {
        let Some(set) = std::fs::read_to_string(&file)
            .ok()
            .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
        else {
            continue;
        };
        let space = set.get("space").and_then(|s| s.as_str()).unwrap_or("");
        let name = set.get("setName").and_then(|s| s.as_str()).unwrap_or("");
        if !(space.is_empty() || space == "ee") || (space.is_empty() && name.starts_with("IOP: ")) {
            continue;
        }
        let Some(list) = set.get("entries").and_then(|e| e.as_array()) else { continue };
        for entry in list {
            let name = entry.get("name").and_then(|n| n.as_str()).unwrap_or("").trim();
            let address = entry.get("address").and_then(|a| a.as_str()).unwrap_or("");
            if name.is_empty() || address.contains(':') {
                continue;
            }
            if let Ok(a) = text::parse_hex32(address) {
                labels.insert(name.to_lowercase(), a);
            }
        }
    }
    labels
}
