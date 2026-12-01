//! The preprocessor: CDS's high-level constructs expanded into plain CDS
//! before the parser sees the source, as Code Designer's does.
//!
//! - `const NAME = VALUE` and `alias NAME = $REG`: substituted as text,
//!   whole words, everywhere below their definition (bodies and included
//!   files too).
//! - `macro NAME(p, …) … endmacro` and calls, with or without parentheses.
//! - `include "file.cds"`: inlined once per compile.
//! - `if` with numbers (compile time) or a register (run time: an inverted
//!   branch, `$t8`/`$t9` as scratch), `else`, `while`, `repeat N` (`$t9`
//!   counts).
//! - `extern function NAME(p…) at :label` and `function NAME(p…) { … }`:
//!   calls move arguments into `$a0..$a3` and `jal`; definitions get a
//!   prologue and epilogue saving `$ra` and the `$s` registers they use.
//!
//! Generated labels start with `__cds_`.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::{Captures, Regex};

use crate::text::{
    GPR_NAMES, first_word, gpr_index, gpr_tokens, is_callee_saved, normalize_gpr, parse_hex32,
    replace_whole_word, split_args, strip_inline_comments,
};
use crate::{Diagnostic, Severity};

fn re(pattern: &str) -> Regex {
    Regex::new(pattern).expect("a valid pattern")
}

static CONST: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)^const\s+([A-Za-z_]\w*)(?:\s*=\s*|\s+)(.+)$"));
static ALIAS: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)^alias\s+([A-Za-z_]\w*)(?:\s*=\s*|\s+)(\$?\w+)$"));
static MACRO_DEF: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)^macro\s+([A-Za-z_]\w*)\s*(?:\(([^)]*)\)|\s+([^()]*))?$"));
static CALL: LazyLock<Regex> = LazyLock::new(|| re(r"^([A-Za-z_]\w*)\s*\(([^)]*)\)$"));
static CONST_IF: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r"(?i)^if\s+(-?\d+|0x[0-9a-fA-F]+|\$[0-9a-fA-F]+)\s*(?:(==|!=|<=|>=|<|>)\s*(-?\d+|0x[0-9a-fA-F]+|\$[0-9a-fA-F]+))?$",
    )
});
static EXTERN: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r"(?i)^extern\s+function\s+([A-Za-z_]\w*)\s*\(\s*([^)]*)\s*\)\s+at\s+:([a-zA-Z_][a-zA-Z0-9_.]*)$",
    )
});
static FUNCTION_DEF: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)^function\s+([A-Za-z_]\w*)\s*\(\s*([^)]*)\s*\)\s*\{$"));
static CALL_IN_BODY: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)\b(jal|jalr)\b"));
static INCLUDE: LazyLock<Regex> = LazyLock::new(|| re(r#"(?i)^include\s+"([^"]+)"$"#));
static IF: LazyLock<Regex> = LazyLock::new(|| {
    re(r"(?i)^if\s+(\$?\w+)\s*(==|!=|<=u|>=u|<u|>u|<=|>=|<|>)\s*(\$?\w+|0x[0-9a-fA-F]+|\d+)$")
});
static WHILE: LazyLock<Regex> = LazyLock::new(|| {
    re(r"(?i)^while\s+(\$?\w+)\s*(==|!=|<=u|>=u|<u|>u|<=|>=|<|>)\s*(\$?\w+|0x[0-9a-fA-F]+|\d+)$")
});
static REPEAT: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)^repeat\s+(\d+)$"));
static BLOCK_OPEN: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)^(if|while|repeat)\b"));

/// Includes nest this deep at most (a cycle stops here).
const MAX_DEPTH: usize = 32;

fn is_block_close(t: &str) -> bool {
    ["endif", "endwhile", "endrepeat"].iter().any(|k| t.eq_ignore_ascii_case(k))
}

#[derive(Clone)]
struct Macro {
    name: String,
    params: Vec<String>,
    body: Vec<String>,
}

#[derive(Clone)]
struct Function {
    name: String,
    params: Vec<String>,
    /// The label a call jumps to.
    target: String,
}

struct FunctionDef {
    name: String,
    params: Vec<String>,
    body: Vec<String>,
}

/// An `if`, `while` or `repeat` body: the lines before an `else`, those
/// after it, how many lines it took, and whether its end was found.
struct Block {
    then: Vec<String>,
    otherwise: Option<Vec<String>>,
    consumed: usize,
    terminated: bool,
}

/// A table keyed by name ignoring case, keeping insertion order (the order
/// substitutions are applied in).
#[derive(Default)]
struct Table(Vec<(String, String)>);

impl Table {
    fn set(&mut self, name: &str, value: &str) {
        match self.0.iter_mut().find(|(n, _)| n.eq_ignore_ascii_case(name)) {
            Some(entry) => entry.1 = value.to_owned(),
            None => self.0.push((name.to_owned(), value.to_owned())),
        }
    }
}

/// What reads an included file (a path to its text), so callers can serve
/// files from somewhere other than the disk.
pub(crate) type ReadFile<'a> = &'a dyn Fn(&Path) -> Option<String>;

/// Output lines, each with the line of the processed text it came from
/// (1-based): its own line, or the line of the construct that made it.
type Mapped = Vec<(String, usize)>;

/// Adds `text`'s lines to `out`, all from line `line`.
fn push_lines(out: &mut Mapped, text: &str, line: usize) {
    out.extend(text.split('\n').map(|l| (l.to_owned(), line)));
}

pub(crate) struct Preprocessor<'a> {
    pub(crate) diagnostics: Vec<Diagnostic>,
    counter: usize,
    extern_scopes: Vec<HashMap<String, Function>>,
    included: HashSet<String>,
    consts: Table,
    aliases: Table,
    read: ReadFile<'a>,
}

fn key(path: &Path) -> String {
    let full = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    full.to_string_lossy().to_lowercase()
}

fn join(base: Option<&Path>, rel: &str) -> PathBuf {
    match base {
        Some(b) => b.join(rel),
        None => PathBuf::from(rel),
    }
}

impl<'a> Preprocessor<'a> {
    pub(crate) fn new(read: ReadFile<'a>) -> Self {
        Self {
            diagnostics: Vec::new(),
            counter: 0,
            extern_scopes: Vec::new(),
            included: HashSet::new(),
            consts: Table::default(),
            aliases: Table::default(),
            read,
        }
    }

    fn diagnostic(
        &mut self,
        severity: Severity,
        line: usize,
        message: String,
        text: &str,
        token: &str,
        code: &str,
    ) {
        self.diagnostics.push(Diagnostic::at(
            severity,
            line,
            message,
            text,
            Some(token),
            Some(code),
        ));
    }

    /// The source with every construct expanded, and for each of its lines
    /// the source line it came from (1-based).
    pub(crate) fn process(
        &mut self,
        source: &str,
        base: Option<&Path>,
        depth: usize,
    ) -> (String, Vec<usize>) {
        let mapped = self.process_mapped(source, base, depth);
        let text = mapped.iter().map(|(l, _)| l.as_str()).collect::<Vec<_>>().join("\n");
        (text, mapped.into_iter().map(|(_, n)| n).collect())
    }

    /// `text` expanded into `out`, its lines and diagnostics renumbered by
    /// `at` (from `text`'s lines to ours).
    fn nested(
        &mut self,
        out: &mut Mapped,
        text: &str,
        base: Option<&Path>,
        depth: usize,
        at: impl Fn(usize) -> usize,
    ) {
        let first = self.diagnostics.len();
        let lines = self.process_mapped(text, base, depth);
        for d in &mut self.diagnostics[first..] {
            d.line = at(d.line);
        }
        out.extend(lines.into_iter().map(|(l, n)| (l, at(n))));
    }

    fn process_mapped(&mut self, source: &str, base: Option<&Path>, depth: usize) -> Mapped {
        if depth > MAX_DEPTH {
            self.diagnostics.push(Diagnostic {
                severity: Severity::Error,
                code: None,
                line: 1,
                column: 1,
                message: "include nesting depth exceeded (possible cycle)".into(),
            });
            return Vec::new();
        }
        let normalized = source.replace("\r\n", "\n");
        let lines: Vec<String> = normalized.split('\n').map(str::to_owned).collect();

        let macros = collect_macros(&lines);
        let mut externs = self.collect_externs(&lines, base, depth);
        if let Some(outer) = self.extern_scopes.last() {
            for (k, v) in outer {
                externs.entry(k.clone()).or_insert_with(|| v.clone());
            }
        }
        let functions = collect_functions(&lines);
        for f in functions.values() {
            externs.insert(
                f.name.to_lowercase(),
                Function { name: f.name.clone(), params: f.params.clone(), target: f.name.clone() },
            );
        }
        self.extern_scopes.push(externs);

        let mut output: Mapped = Vec::new();
        let mut i = 0;
        while i < lines.len() {
            let number = i + 1;
            let raw = lines[i].clone();
            let trimmed = raw.trim();
            i += 1;
            if trimmed.is_empty()
                || trimmed.starts_with("//")
                || trimmed.starts_with("/*")
                || trimmed.starts_with("*/")
            {
                output.push((raw.clone(), number));
                continue;
            }
            let mut clean = strip_inline_comments(trimmed);

            if let Some(m) = CONST.captures(&clean) {
                self.consts.set(&m[1], m[2].trim());
                continue;
            }
            if let Some(m) = ALIAS.captures(&clean) {
                self.aliases.set(&m[1], &m[2]);
                continue;
            }
            if MACRO_DEF.is_match(&clean) {
                while i < lines.len() && !lines[i].trim().eq_ignore_ascii_case("endmacro") {
                    i += 1;
                }
                if i < lines.len() {
                    i += 1;
                }
                continue;
            }
            if EXTERN.is_match(&clean) {
                continue;
            }
            if let Some(m) = FUNCTION_DEF.captures(&clean) {
                let name = m[1].to_owned();
                skip_to_matching_brace(&lines, &mut i);
                let Some(def) = functions.get(&name.to_lowercase()) else { continue };
                if def.params.len() > 4 {
                    self.diagnostic(
                        Severity::Error,
                        number,
                        format!("function '{name}' has {} parameters; the calling convention supports at most 4", def.params.len()),
                        &raw,
                        &name,
                        "CDS2011",
                    );
                    continue;
                }
                let expanded = expand_function(def);
                self.nested(&mut output, &expanded, base, depth + 1, |_| number);
                continue;
            }
            if let Some(m) = INCLUDE.captures(&clean) {
                let rel = m[1].to_owned();
                let full = join(base, &rel);
                match (self.read)(&full) {
                    None => self.diagnostics.push(Diagnostic {
                        severity: Severity::Error,
                        code: None,
                        line: number,
                        column: 1,
                        message: format!("include file not found: '{}'", full.display()),
                    }),
                    Some(text) => {
                        if !self.included.insert(key(&full)) {
                            let note = format!("// include \"{rel}\" skipped: already included");
                            output.push((note, number));
                            continue;
                        }
                        let parent = full.parent().map(Path::to_path_buf);
                        self.nested(&mut output, &text, parent.as_deref(), depth + 1, |_| number);
                    }
                }
                continue;
            }

            clean = self.substitute(&clean);

            if let Some(m) = CONST_IF.captures(&clean) {
                let block = collect_block(&lines, i);
                i += block.consumed;
                if !block.terminated {
                    self.diagnostic(
                        Severity::Error,
                        number,
                        "unterminated if block — missing 'endif'".into(),
                        &raw,
                        "if",
                        "CDS1001",
                    );
                    continue;
                }
                // The `else` body starts after the `then` lines and `else`.
                let else_at = number + 1 + block.then.len();
                let (chosen, first) = if constant_condition(&m) {
                    (Some(block.then), number)
                } else {
                    (block.otherwise, else_at)
                };
                if let Some(lines) = chosen.filter(|l| !l.is_empty()) {
                    self.nested(&mut output, &lines.join("\n"), base, depth + 1, |k| first + k);
                }
                continue;
            }
            if let Some(m) = IF.captures(&clean) {
                let (lhs, op, rhs) = (m[1].to_owned(), m[2].to_owned(), m[3].to_owned());
                let block = collect_block(&lines, i);
                i += block.consumed;
                if !block.terminated {
                    self.diagnostic(
                        Severity::Error,
                        number,
                        "unterminated if block — missing 'endif'".into(),
                        &raw,
                        "if",
                        "CDS1001",
                    );
                    continue;
                }
                let id = self.counter;
                self.counter += 1;
                let end = format!("__cds_if_{id}_end");
                let otherwise = format!("__cds_if_{id}_else");
                let target = if block.otherwise.is_some() { &otherwise } else { &end };
                let mut branch = Vec::new();
                self.emit_branch(&mut branch, &lhs, &op, &rhs, target, number, &clean);
                push_lines(&mut output, &branch.join("\n"), number);
                let then = block.then.join("\n");
                self.nested(&mut output, &then, base, depth + 1, |k| number + k);
                if let Some(lines) = block.otherwise {
                    let else_at = number + 1 + block.then.len();
                    push_lines(&mut output, &format!("j :{end}\nnop\n{otherwise}:"), else_at);
                    self.nested(&mut output, &lines.join("\n"), base, depth + 1, |k| else_at + k);
                }
                output.push((format!("{end}:"), number + block.consumed));
                continue;
            }
            if let Some(m) = WHILE.captures(&clean) {
                let (lhs, op, rhs) = (m[1].to_owned(), m[2].to_owned(), m[3].to_owned());
                let block = collect_block(&lines, i);
                i += block.consumed;
                if gpr_index(&lhs).is_none() {
                    self.diagnostic(
                        Severity::Error,
                        number,
                        format!("'while' needs a register on the left-hand side (got '{lhs}'); use 'repeat N' for a fixed count"),
                        &raw,
                        "while",
                        "CDS1009",
                    );
                    continue;
                }
                if !block.terminated {
                    self.diagnostic(
                        Severity::Error,
                        number,
                        "unterminated while block — missing 'endwhile'".into(),
                        &raw,
                        "while",
                        "CDS1002",
                    );
                    continue;
                }
                let id = self.counter;
                self.counter += 1;
                let top = format!("__cds_while_{id}_top");
                let end = format!("__cds_while_{id}_end");
                let mut branch = vec![format!("{top}:")];
                self.emit_branch(&mut branch, &lhs, &op, &rhs, &end, number, &clean);
                push_lines(&mut output, &branch.join("\n"), number);
                let then = block.then.join("\n");
                self.nested(&mut output, &then, base, depth + 1, |k| number + k);
                let close = number + block.consumed;
                push_lines(&mut output, &format!("j :{top}\nnop\n{end}:"), close);
                continue;
            }
            if let Some(m) = REPEAT.captures(&clean) {
                let count: u64 = m[1].parse().unwrap_or(0);
                let block = collect_block(&lines, i);
                i += block.consumed;
                if !block.terminated {
                    self.diagnostic(
                        Severity::Error,
                        number,
                        "unterminated repeat block — missing 'endrepeat'".into(),
                        &raw,
                        "repeat",
                        "CDS1003",
                    );
                    continue;
                }
                let id = self.counter;
                self.counter += 1;
                let top = format!("__cds_repeat_{id}_top");
                if count == 0 || count > 0x7fff {
                    let note = format!(
                        "// repeat count {count} is out of range (must be 1–32767); block skipped"
                    );
                    output.push((note, number));
                    continue;
                }
                self.diagnostic(
                    Severity::Warning,
                    number,
                    "register $t9 is clobbered by repeat expansion".into(),
                    &clean,
                    "$t9",
                    "CDS1004",
                );
                push_lines(&mut output, &format!("addiu $t9, $zero, ${count:X}\n{top}:"), number);
                let then = block.then.join("\n");
                self.nested(&mut output, &then, base, depth + 1, |k| number + k);
                let close = number + block.consumed;
                let tail = format!("addiu $t9, $t9, $FFFF\nbne $t9, $zero, :{top}\nnop");
                push_lines(&mut output, &tail, close);
                continue;
            }
            if ["else", "endif", "endwhile", "endrepeat"]
                .iter()
                .any(|k| clean.eq_ignore_ascii_case(k))
            {
                self.diagnostic(
                    Severity::Error,
                    number,
                    format!("unexpected block terminator '{clean}'"),
                    &raw,
                    &clean.clone(),
                    "CDS1005",
                );
                continue;
            }
            if let Some(m) = CALL.captures(&clean) {
                let name = m[1].to_owned();
                let args = split_args(&m[2]);
                if let Some(mac) = macros.get(&name.to_lowercase()) {
                    if args.len() != mac.params.len() {
                        self.plain_error(
                            number,
                            format!(
                                "macro '{name}' expects {} argument(s) but got {}",
                                mac.params.len(),
                                args.len()
                            ),
                        );
                    } else {
                        let expanded = expand_macro(mac, &args);
                        self.nested(&mut output, &expanded, base, depth + 1, |_| number);
                    }
                    continue;
                }
                let function =
                    self.extern_scopes.last().and_then(|t| t.get(&name.to_lowercase())).cloned();
                if let Some(f) = function {
                    if args.len() != f.params.len() {
                        self.diagnostic(
                            Severity::Error,
                            number,
                            format!(
                                "function '{}' expects {} argument(s) but got {}",
                                f.name,
                                f.params.len(),
                                args.len()
                            ),
                            &raw,
                            &f.name,
                            "CDS2002",
                        );
                        continue;
                    }
                    let expanded = self.expand_call(&f, &args, number, &raw);
                    push_lines(&mut output, &expanded, number);
                    continue;
                }
            }
            let word = first_word(&clean).to_owned();
            if let Some(mac) = macros.get(&word.to_lowercase()).filter(|_| !word.is_empty()) {
                let args = split_args(clean[word.len()..].trim());
                if args.len() != mac.params.len() {
                    self.plain_error(
                        number,
                        format!(
                            "macro '{}' expects {} argument(s) but got {}",
                            mac.name,
                            mac.params.len(),
                            args.len()
                        ),
                    );
                } else {
                    let expanded = expand_macro(mac, &args);
                    self.nested(&mut output, &expanded, base, depth + 1, |_| number);
                }
                continue;
            }
            let indent = &raw[..raw.len() - raw.trim_start().len()];
            output.push((format!("{indent}{clean}"), number));
        }
        self.extern_scopes.pop();
        output
    }

    fn plain_error(&mut self, line: usize, message: String) {
        self.diagnostics.push(Diagnostic {
            severity: Severity::Error,
            code: None,
            line,
            column: 1,
            message,
        });
    }

    fn substitute(&self, line: &str) -> String {
        let mut out = line.to_owned();
        for (name, value) in &self.consts.0 {
            out = replace_whole_word(&out, name, value);
        }
        for (name, reg) in &self.aliases.0 {
            out = replace_whole_word(&out, name, reg);
        }
        out
    }

    /// `extern function` declarations here and in included files.
    fn collect_externs(
        &self,
        lines: &[String],
        base: Option<&Path>,
        depth: usize,
    ) -> HashMap<String, Function> {
        let mut sink = HashMap::new();
        let mut visited = HashSet::new();
        self.collect_externs_into(lines, base, depth, &mut sink, &mut visited);
        sink
    }

    fn collect_externs_into(
        &self,
        lines: &[String],
        base: Option<&Path>,
        depth: usize,
        sink: &mut HashMap<String, Function>,
        visited: &mut HashSet<String>,
    ) {
        if depth > MAX_DEPTH {
            return;
        }
        for raw in lines {
            let clean = strip_inline_comments(raw.trim());
            if let Some(m) = EXTERN.captures(&clean) {
                sink.insert(
                    m[1].to_lowercase(),
                    Function {
                        name: m[1].to_owned(),
                        params: split_args(&m[2]),
                        target: m[3].to_lowercase(),
                    },
                );
                continue;
            }
            let Some(m) = INCLUDE.captures(&clean) else { continue };
            let full = join(base, &m[1]);
            let Some(text) = (self.read)(&full) else { continue };
            if !visited.insert(key(&full)) {
                continue;
            }
            let inner: Vec<String> =
                text.replace("\r\n", "\n").split('\n').map(str::to_owned).collect();
            let parent = full.parent().map(Path::to_path_buf);
            self.collect_externs_into(&inner, parent.as_deref(), depth + 1, sink, visited);
        }
    }

    /// A call: arguments moved into `$a0..$a3` (a cycle broken through
    /// `$at`), then `jal` and a delay-slot `nop`.
    fn expand_call(&mut self, f: &Function, args: &[String], line: usize, text: &str) -> String {
        if f.params.len() > 4 {
            self.diagnostic(
                Severity::Error,
                line,
                format!(
                    "function '{}' has {} parameters; the calling convention supports at most 4",
                    f.name,
                    f.params.len()
                ),
                text,
                &f.name,
                "CDS2003",
            );
            return String::new();
        }
        let mut moves: Vec<(String, String)> = Vec::new();
        for (k, arg) in args.iter().enumerate() {
            let target = format!("$a{k}");
            let Some(source) = normalize_gpr(arg) else {
                self.diagnostic(
                    Severity::Error,
                    line,
                    format!(
                        "argument {} to '{}' is not a recognised register: '{arg}'",
                        k + 1,
                        f.name
                    ),
                    text,
                    arg,
                    "CDS2004",
                );
                return String::new();
            };
            if !target.eq_ignore_ascii_case(&source) {
                moves.push((target, source));
            }
        }
        let mut out = String::new();
        while !moves.is_empty() {
            let safe = (0..moves.len()).find(|&m| {
                !moves
                    .iter()
                    .enumerate()
                    .any(|(o, other)| o != m && other.1.eq_ignore_ascii_case(&moves[m].0))
            });
            if let Some(m) = safe {
                let (target, source) = moves.remove(m);
                out.push_str(&format!("addu {target}, {source}, $zero\n"));
                continue;
            }
            let first = moves[0].1.clone();
            out.push_str(&format!("addu $at, {first}, $zero\n"));
            for mv in &mut moves {
                if mv.1.eq_ignore_ascii_case(&first) {
                    mv.1 = "$at".into();
                }
            }
        }
        out.push_str(&format!("jal :{}\nnop\n", f.target));
        out
    }

    /// The inverted branch an `if` or `while` condition needs (to `target`
    /// when the condition is false), and its delay-slot `nop`.
    #[allow(clippy::too_many_arguments)]
    fn emit_branch(
        &mut self,
        out: &mut Vec<String>,
        lhs: &str,
        op: &str,
        rhs: &str,
        target: &str,
        line: usize,
        text: &str,
    ) {
        let is_zero = ["0", "0x0", "0x00", "0x0000", "0x00000000"].contains(&rhs)
            || rhs.eq_ignore_ascii_case("$zero")
            || rhs.eq_ignore_ascii_case("zero");
        let is_reg = rhs.starts_with('$') && immediate(rhs).is_none();
        if op == "==" || op == "!=" {
            let branch = if op == "==" { "bne" } else { "beq" };
            if is_zero {
                out.extend([format!("{branch} {lhs}, $zero, :{target}"), "nop".into()]);
            } else if is_reg {
                out.extend([format!("{branch} {lhs}, {rhs}, :{target}"), "nop".into()]);
            } else {
                let Some(value) = immediate(rhs) else {
                    self.diagnostic(
                        Severity::Error,
                        line,
                        format!("cannot parse immediate '{rhs}' in condition"),
                        text,
                        rhs,
                        "CDS1006",
                    );
                    return;
                };
                self.diagnostic(
                    Severity::Warning,
                    line,
                    "register $t9 is clobbered by condition expansion".into(),
                    text,
                    "$t9",
                    "CDS1007",
                );
                out.extend([
                    format!("setreg t9, ${value:08X}"),
                    format!("{branch} {lhs}, $t9, :{target}"),
                    "nop".into(),
                ]);
            }
            return;
        }
        let unsigned = op.to_ascii_lowercase().ends_with('u');
        let base = if unsigned { &op[..op.len() - 1] } else { op };
        let slt = if unsigned { "sltu" } else { "slt" };
        if is_zero && !unsigned {
            let zero_branch = match base {
                "<" => "bgez",
                ">" => "blez",
                "<=" => "bgtz",
                _ => "bltz",
            };
            out.extend([format!("{zero_branch} {lhs}, :{target}"), "nop".into()]);
            return;
        }
        let rhs_first = base == ">" || base == "<=";
        let slt_branch = if base == "<" || base == ">" { "beq" } else { "bne" };
        if is_zero {
            self.diagnostic(
                Severity::Warning,
                line,
                "register $t9 is clobbered by condition expansion".into(),
                text,
                "$t9",
                "CDS1007",
            );
            out.push("setreg t9, $00000000".into());
        }
        if is_reg || is_zero {
            self.diagnostic(
                Severity::Warning,
                line,
                "register $t8 is clobbered by condition expansion".into(),
                text,
                "$t8",
                "CDS1008",
            );
            let rhs_reg = if is_zero { "$t9" } else { rhs };
            let (a, b) = if rhs_first { (rhs_reg, lhs) } else { (lhs, rhs_reg) };
            out.extend([
                format!("{slt} $t8, {a}, {b}"),
                format!("{slt_branch} $t8, $zero, :{target}"),
                "nop".into(),
            ]);
        } else {
            let Some(value) = immediate(rhs) else {
                self.diagnostic(
                    Severity::Error,
                    line,
                    format!("cannot parse immediate '{rhs}' in condition"),
                    text,
                    rhs,
                    "CDS1006",
                );
                return;
            };
            self.diagnostic(
                Severity::Warning,
                line,
                "register $t9 is clobbered by condition expansion".into(),
                text,
                "$t9",
                "CDS1007",
            );
            self.diagnostic(
                Severity::Warning,
                line,
                "register $t8 is clobbered by condition expansion".into(),
                text,
                "$t8",
                "CDS1008",
            );
            let (a, b) = if rhs_first { ("$t9", lhs) } else { (lhs, "$t9") };
            out.extend([
                format!("setreg t9, ${value:08X}"),
                format!("{slt} $t8, {a}, {b}"),
                format!("{slt_branch} $t8, $zero, :{target}"),
                "nop".into(),
            ]);
        }
    }
}

/// An immediate in a condition: `$`/`0x` hex, decimal, or bare hex.
fn immediate(text: &str) -> Option<u32> {
    let s = text.trim();
    if s.starts_with('$') || s.to_ascii_lowercase().starts_with("0x") {
        return parse_hex32(s).ok();
    }
    if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) {
        if let Ok(v) = s.parse::<u32>() {
            return Some(v);
        }
    }
    parse_hex32(s).ok()
}

fn constant(text: &str) -> i64 {
    let s = text.trim();
    let (negative, s) = match s.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, s),
    };
    let v = if let Some(h) = s.strip_prefix('$') {
        i64::from_str_radix(h, 16).unwrap_or(0)
    } else if let Some(h) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        i64::from_str_radix(h, 16).unwrap_or(0)
    } else {
        s.parse().unwrap_or(0)
    };
    if negative { -v } else { v }
}

fn constant_condition(m: &Captures) -> bool {
    let lhs = constant(&m[1]);
    let Some(op) = m.get(2) else { return lhs != 0 };
    let rhs = constant(&m[3]);
    match op.as_str() {
        "==" => lhs == rhs,
        "!=" => lhs != rhs,
        "<=" => lhs <= rhs,
        ">=" => lhs >= rhs,
        "<" => lhs < rhs,
        _ => lhs > rhs,
    }
}

fn collect_macros(lines: &[String]) -> HashMap<String, Macro> {
    let mut macros = HashMap::new();
    let mut i = 0;
    while i < lines.len() {
        let clean = strip_inline_comments(lines[i].trim());
        if let Some(m) = MACRO_DEF.captures(&clean) {
            let name = m[1].to_owned();
            let params = split_args(m.get(2).or_else(|| m.get(3)).map_or("", |g| g.as_str()));
            i += 1;
            let mut body = Vec::new();
            while i < lines.len() && !lines[i].trim().eq_ignore_ascii_case("endmacro") {
                body.push(lines[i].clone());
                i += 1;
            }
            macros.insert(name.to_lowercase(), Macro { name, params, body });
        }
        i += 1;
    }
    macros
}

fn expand_macro(m: &Macro, args: &[String]) -> String {
    let mut out = String::new();
    for line in &m.body {
        let mut expanded = line.clone();
        for (p, a) in m.params.iter().zip(args) {
            expanded = replace_whole_word(&expanded, p, a);
        }
        out.push_str(&expanded);
        out.push('\n');
    }
    out
}

fn collect_block(lines: &[String], from: usize) -> Block {
    let (mut then, mut otherwise, mut in_else) = (Vec::new(), None::<Vec<String>>, false);
    let (mut depth, mut i, mut terminated) = (0usize, from, false);
    while i < lines.len() {
        let clean = strip_inline_comments(lines[i].trim());
        if BLOCK_OPEN.is_match(&clean) {
            depth += 1;
        }
        if is_block_close(&clean) {
            if depth == 0 {
                i += 1;
                terminated = true;
                break;
            }
            depth -= 1;
        }
        if clean.eq_ignore_ascii_case("else") && depth == 0 {
            in_else = true;
            otherwise = Some(Vec::new());
            i += 1;
            continue;
        }
        match (&mut otherwise, in_else) {
            (Some(o), true) => o.push(lines[i].clone()),
            _ => then.push(lines[i].clone()),
        }
        i += 1;
    }
    Block { then, otherwise, consumed: i - from, terminated }
}

fn collect_functions(lines: &[String]) -> HashMap<String, FunctionDef> {
    let mut functions = HashMap::new();
    let mut i = 0;
    while i < lines.len() {
        let clean = strip_inline_comments(lines[i].trim());
        let Some(m) = FUNCTION_DEF.captures(&clean) else {
            i += 1;
            continue;
        };
        let name = m[1].to_owned();
        let params = split_args(&m[2]);
        i += 1;
        let mut body = Vec::new();
        let mut braces = 1i32;
        while i < lines.len() && braces > 0 {
            for c in strip_inline_comments(lines[i].trim()).chars() {
                match c {
                    '{' => braces += 1,
                    '}' => braces -= 1,
                    _ => {}
                }
            }
            if braces > 0 {
                body.push(lines[i].clone());
            }
            i += 1;
        }
        functions.insert(name.to_lowercase(), FunctionDef { name, params, body });
    }
    functions
}

fn skip_to_matching_brace(lines: &[String], i: &mut usize) {
    let mut braces = 1i32;
    while *i < lines.len() && braces > 0 {
        for c in strip_inline_comments(lines[*i].trim()).chars() {
            match c {
                '{' => braces += 1,
                '}' => braces -= 1,
                _ => {}
            }
        }
        *i += 1;
    }
}

/// A function definition as plain CDS: its label, a prologue saving `$ra`
/// (when it calls) and the `$s` registers and `$fp` it uses, its body with
/// parameters as `$a0..$a3`, the epilogue, `jr $ra` and `nop`.
fn expand_function(f: &FunctionDef) -> String {
    let body: Vec<String> = f
        .body
        .iter()
        .map(|line| {
            let mut s = line.clone();
            for (p, param) in f.params.iter().enumerate() {
                s = replace_whole_word(&s, param, &format!("$a{p}"));
            }
            s
        })
        .collect();
    let mut saved: Vec<usize> = Vec::new();
    let mut needs_ra = false;
    for line in &body {
        let text = strip_inline_comments(line);
        if CALL_IN_BODY.is_match(&text) {
            needs_ra = true;
        }
        for k in gpr_tokens(&text) {
            if is_callee_saved(k) && !saved.contains(&k) {
                saved.push(k);
            }
        }
    }
    // $s0..$s7 by number, then $fp.
    saved.sort_by_key(|&k| if k == 30 { 100 } else { k });
    let mut order: Vec<String> = Vec::new();
    if needs_ra {
        order.push("$ra".into());
    }
    order.extend(saved.iter().map(|&k| format!("${}", GPR_NAMES[k])));
    let frame = if order.is_empty() { 0 } else { (order.len() * 4 + 15) & !15 };
    let mut out = format!("// --- function definition: {} ---\n{}:\n", f.name, f.name);
    if frame > 0 {
        out.push_str(&format!("addiu $sp, $sp, -{frame}\n"));
        for (k, reg) in order.iter().enumerate() {
            out.push_str(&format!("sw {reg}, {}($sp)\n", k * 4));
        }
    }
    for line in &body {
        out.push_str(line);
        out.push('\n');
    }
    if frame > 0 {
        for (k, reg) in order.iter().enumerate() {
            out.push_str(&format!("lw {reg}, {}($sp)\n", k * 4));
        }
        out.push_str(&format!("addiu $sp, $sp, {frame}\n"));
    }
    out.push_str(&format!("jr $ra\nnop\n// --- end function: {} ---\n", f.name));
    out
}
