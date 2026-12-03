//! The two-pass parse of preprocessed CDS, as Code Designer's: the first
//! pass finds where each label is (measuring what every line takes), the
//! second turns each line into words, cheat-engine entries or sidecars.
//! Then the words become codes and patch words.

use std::collections::HashMap;
use std::sync::LazyLock;

use ps2_ee::asm::{self, Cpu};
use regex::Regex;

use crate::text::{
    normalize_gpr, parse_hex32, parse_offset16, parse_signed32, parse_value32,
    strip_inline_comments,
};
use crate::{Code, Diagnostic, Severity, Sidecar};

fn re(pattern: &str) -> Regex {
    Regex::new(pattern).expect("a valid pattern")
}

static INCLUDE: LazyLock<Regex> = LazyLock::new(|| re(r#"(?i)^include\s+"([^"]+)"$"#));
static ADDRESS: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)^address\s+(\S+)$"));
static HEXCODE: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)^hexcode\s+(\S+)$"));
static RAW: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)^([0-9a-f]{8})\s+([0-9a-f]{8})$"));
static SETREG: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)^setreg\s+\$?(\w+)\s*,\s*(\S+)$"));
static LI: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)^li\s+\$?(\w+)\s*,\s*(\S+)$"));
static LA: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)^la\s+\$?(\w+)\s*,\s*:?([a-zA-Z_$0-9][a-zA-Z0-9_.]*)$"));
static LABEL_DEF: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)^:?([a-zA-Z_][a-zA-Z0-9_]*):$"));
static STRING: LazyLock<Regex> = LazyLock::new(|| re(r#"(?i)^string\s+"(.*?)"$"#));
static MEM: LazyLock<Regex> = LazyLock::new(|| {
    re(r"(?i)^mem(?:\.(b|h|w|d))?\[\s*(\S+?)\s*\]\s+\$?(\w+)\s*(\+=|-=|\*=|/=|=)\s*(\S+)$")
});
static LOAD: LazyLock<Regex> = LazyLock::new(|| {
    re(r"(?i)^load(?:\.(b|h|w|d))?\s+\$?(\w+)\s*,\s*mem\[\s*(\S+?)\s*\]\s+\$?(\w+)$")
});
static STORE: LazyLock<Regex> = LazyLock::new(|| {
    re(r"(?i)^store(?:\.(b|h|w|d))?\s+\$?(\w+)\s*,\s*mem\[\s*(\S+?)\s*\]\s+\$?(\w+)$")
});
static POINTER: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)^pointer\s+(.+?)\s*=\s*(.+)$"));
static SCOPE: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)^scope\s+([a-zA-Z_][a-zA-Z0-9_]*)\s*\{$"));
static ASSERT: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)^assert\s+(?:mem\[\s*(\S+?)\s*\]|(\S+))\s*(==|!=)\s*(\S+)$"));
static BREAKPOINT: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)^breakpoint(?:\s+(\S+))?$"));
static WATCHPOINT: LazyLock<Regex> = LazyLock::new(|| {
    re(r"(?i)^watchpoint(?:\s+(write|read|rw|readwrite))?(?:\s+(\S+))?(?:\s+(\d+))?$")
});
static LOG: LazyLock<Regex> = LazyLock::new(|| re(r#"(?i)^(log|print)\s+"(.*?)"$"#));
static LOG_PREFIX: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)^(log|print)\b"));
static FREEZE: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)^freeze(?:\s+(byte|half|word))?\s+(\S+)\s*=\s*(\S+)$"));
static COND: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)^cond\s+(?:mem\[\s*(\S+?)\s*\]|(\S+))\s*==\s*(\S+)$"));
static END_COND: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)^endcond$"));
static TIMER: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)^timer\s+(\d+)$"));
static END_TIMER: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)^endtimer$"));
static HI_LO: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)%?\b(hi|lo)\(\s*:?([a-zA-Z_][a-zA-Z0-9_.]*)\s*\)"));
static LABEL_CANDIDATE: LazyLock<Regex> = LazyLock::new(|| re(r"^[a-zA-Z_][a-zA-Z0-9_.]*$"));

/// Branches whose operand is a 16-bit offset (labels resolve to one).
const BRANCHES: [&str; 23] = [
    "beq", "bne", "blez", "bgtz", "bltz", "bgez", "beql", "bnel", "blezl", "bgtzl", "bltzl",
    "bgezl", "bltzal", "bgezal", "bltzall", "bgezall", "bc1t", "bc1f", "bc1tl", "bc1fl", "b",
    "beqz", "bnez",
];
/// Two-word branches through `$at`.
const BRANCH_PSEUDOS: [&str; 8] = ["blt", "bgt", "ble", "bge", "bltu", "bgtu", "bleu", "bgeu"];
const JUMPS: [&str; 2] = ["j", "jal"];
/// Instructions whose immediate is sign-extended (a label's low half
/// above 0x7FFF needs a compensated high half).
const SIGN_EXTENDING: [&str; 32] = [
    "addi", "addiu", "daddi", "daddiu", "slti", "sltiu", "lb", "lbu", "lh", "lhu", "lw", "lwu",
    "ld", "lq", "lwl", "lwr", "ldl", "ldr", "sb", "sh", "sw", "sd", "sq", "swl", "swr", "sdl",
    "sdr", "lwc1", "swc1", "ldc1", "sdc1", "sdc2",
];
/// Instructions with a delay slot.
const DELAY_SLOT: [&str; 27] = [
    "j", "jal", "jr", "jalr", "beq", "bne", "blez", "bgtz", "bltz", "bgez", "beql", "bnel",
    "blezl", "bgtzl", "bltzl", "bgezl", "bltzal", "bgezal", "bltzall", "bgezall", "bc1t", "bc1f",
    "bc1tl", "bc1fl", "b", "beqz", "bnez",
];

/// What a watchpoint watches.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    /// Loads.
    Read,
    /// Stores.
    Write,
    /// Both.
    ReadWrite,
}

/// One instruction word.
#[derive(Clone, Debug)]
struct Op {
    address: u32,
    word: u32,
    mnemonic: String,
}

/// A parsed line, as the code and word lists need it.
enum Item {
    /// One instruction (an `OperationSyntaxItem`).
    Op {
        line: usize,
        text: String,
        op: Op,
    },
    /// Words a directive makes (`hexcode`, `setreg`, `la`, `mem[]`, `load`,
    /// `store`, `pointer`, `string`), starting at `address`.
    Words {
        line: usize,
        address: u32,
        words: Vec<(u32, u32)>,
    },
    Raw {
        line: usize,
        code: u32,
        value: u32,
    },
    Freeze {
        line: usize,
        kind: u32,
        address: u32,
        value: u32,
    },
    Cond {
        line: usize,
        address: u32,
        value: u32,
        body: Vec<Item>,
    },
    Timer {
        line: usize,
        interval: u32,
        body: Vec<Item>,
    },
    Scope {
        body: Vec<Item>,
    },
    Sidecar(Sidecar),
}

/// A block being parsed: a scope, `cond` or `timer`, with its items so far.
struct Frame {
    kind: &'static str,
    head: Option<Item>,
    items: Vec<Item>,
}

pub(crate) struct Parsed {
    pub(crate) codes: Vec<Code>,
    pub(crate) words: Vec<(u32, u32)>,
    pub(crate) sidecars: Vec<Sidecar>,
    pub(crate) diagnostics: Vec<Diagnostic>,
}

/// Assembles a line at `pc` the way Code Designer's assembler reads CDS:
/// a branch's number is its 16-bit offset (not a target), and `j`/`jal`
/// keep the target's own 256 MiB region.
fn assemble(line: &str, pc: u32) -> Result<u32, String> {
    let line = line.trim();
    let mnemonic =
        line.split(|c: char| c.is_whitespace()).next().unwrap_or("").to_ascii_lowercase();
    let last = line.rsplit(',').next().map(str::trim).unwrap_or("");
    let last = if line.contains(',') { last } else { line[mnemonic.len()..].trim() };
    let number = |text: &str| -> Option<i64> {
        let t = text.trim();
        let (neg, body) = t.strip_prefix('-').map_or((false, t), |r| (true, r));
        let v = if let Some(h) = body
            .strip_prefix('$')
            .or_else(|| body.strip_prefix("0x"))
            .or_else(|| body.strip_prefix("0X"))
        {
            i64::from_str_radix(h, 16).ok()?
        } else {
            body.parse().ok()?
        };
        Some(if neg { -v } else { v })
    };
    let fixed;
    let (text, at) = if BRANCHES.contains(&mnemonic.as_str()) && !last.is_empty() {
        match number(last).filter(|v| (-0x8000..=0xffff).contains(v)) {
            Some(offset) => {
                let words = i64::from((offset as u32 & 0xffff) as u16 as i16);
                let target = (i64::from(pc) + 4 + words * 4) as u32;
                fixed = format!("{} {:#010x}", &line[..line.len() - last.len()], target);
                (fixed.as_str(), pc)
            }
            None => (line, pc),
        }
    } else if JUMPS.contains(&mnemonic.as_str()) {
        match number(last) {
            Some(target) => (line, (target as u32) & 0xf000_0000),
            None => (line, pc),
        }
    } else {
        (line, pc)
    };
    asm::assemble_for(text, at, Cpu::R5900).map_err(|e| e.message)
}

/// [`assemble`], 0 when the line does not assemble (as Code Designer's
/// builders do).
fn assemble_or_zero(line: &str, pc: u32) -> u32 {
    assemble(line, pc).unwrap_or(0)
}

fn setreg_words(reg: &str, value: u32, address: u32) -> [(u32, u32); 2] {
    let lui = assemble_or_zero(&format!("lui {reg}, ${:04X}", value >> 16), address);
    let ori = assemble_or_zero(&format!("ori {reg}, {reg}, ${:04X}", value & 0xffff), address + 4);
    [(address, lui), (address + 4, ori)]
}

fn fits_signed16(v: i64) -> bool {
    (-0x8000..=0x7fff).contains(&v)
}

fn li_words(v: i64) -> u32 {
    if (-0x8000..=0xffff).contains(&v) { 1 } else { 2 }
}

fn load_immediate_words(v: i64) -> u32 {
    if fits_signed16(v) || (0..=0xffff).contains(&v) { 1 } else { 2 }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MemOp {
    Assign,
    Add,
    Subtract,
    Multiply,
    Divide,
}

fn mem_op(text: &str) -> MemOp {
    match text {
        "=" => MemOp::Assign,
        "+=" => MemOp::Add,
        "-=" => MemOp::Subtract,
        "*=" => MemOp::Multiply,
        _ => MemOp::Divide,
    }
}

fn mem_uses_at(op: MemOp, v: i64) -> bool {
    match op {
        MemOp::Assign => false,
        MemOp::Add => !fits_signed16(v),
        MemOp::Subtract => !fits_signed16(-v),
        _ => true,
    }
}

fn mem_words(op: MemOp, v: i64) -> u32 {
    let load = u32::from(op != MemOp::Assign);
    let arith = match op {
        MemOp::Assign => load_immediate_words(v),
        MemOp::Add if fits_signed16(v) => 1,
        MemOp::Subtract if fits_signed16(-v) => 1,
        MemOp::Add | MemOp::Subtract => load_immediate_words(v) + 1,
        _ => load_immediate_words(v) + 2,
    };
    load + arith + 1
}

/// Load and store mnemonics for a size suffix.
fn sized(suffix: &str) -> (&'static str, &'static str) {
    match suffix.to_ascii_lowercase().as_str() {
        "b" => ("lb", "sb"),
        "h" => ("lh", "sh"),
        "d" => ("ld", "sd"),
        _ => ("lw", "sw"),
    }
}

/// Emits the instructions that put `v` in `reg`.
fn load_immediate(ops: &mut Vec<(u32, u32)>, reg: &str, v: i64, cur: &mut u32) {
    let mut add = |text: String| {
        ops.push((*cur, assemble_or_zero(&text, *cur)));
        *cur += 4;
    };
    if fits_signed16(v) {
        add(format!("addiu {reg}, $zero, {v}"));
    } else if (0..=0xffff).contains(&v) {
        add(format!("ori {reg}, $zero, ${v:04X}"));
    } else {
        let u = v as u32;
        add(format!("lui {reg}, ${:04X}", u >> 16));
        add(format!("ori {reg}, {reg}, ${:04X}", u & 0xffff));
    }
}

fn mem_ops(
    offset: u32,
    reg: &str,
    op: MemOp,
    v: i64,
    address: u32,
    suffix: &str,
) -> Vec<(u32, u32)> {
    let off = format!("${:04X}", offset & 0xffff);
    let (load, store) = sized(suffix);
    let mut ops = Vec::new();
    let mut cur = address;
    let add = |ops: &mut Vec<(u32, u32)>, cur: &mut u32, text: String| {
        ops.push((*cur, assemble_or_zero(&text, *cur)));
        *cur += 4;
    };
    if op != MemOp::Assign {
        add(&mut ops, &mut cur, format!("{load} $t9, {off}(${reg})"));
    }
    match op {
        MemOp::Assign => load_immediate(&mut ops, "$t9", v, &mut cur),
        MemOp::Add if fits_signed16(v) => add(&mut ops, &mut cur, format!("addiu $t9, $t9, {v}")),
        MemOp::Add => {
            load_immediate(&mut ops, "$at", v, &mut cur);
            add(&mut ops, &mut cur, "addu $t9, $t9, $at".into());
        }
        MemOp::Subtract if fits_signed16(-v) => {
            add(&mut ops, &mut cur, format!("addiu $t9, $t9, {}", -v));
        }
        MemOp::Subtract => {
            load_immediate(&mut ops, "$at", v, &mut cur);
            add(&mut ops, &mut cur, "subu $t9, $t9, $at".into());
        }
        MemOp::Multiply | MemOp::Divide => {
            load_immediate(&mut ops, "$at", v, &mut cur);
            let what = if op == MemOp::Multiply { "mult" } else { "div" };
            add(&mut ops, &mut cur, format!("{what} $t9, $at"));
            add(&mut ops, &mut cur, "mflo $t9".into());
        }
    }
    add(&mut ops, &mut cur, format!("{store} $t9, {off}(${reg})"));
    ops
}

/// `pointer $BASE + $OFF [+ $OFF ...] = $VALUE`: the base, the offsets and
/// the value, when the line is one.
fn pointer_directive(line: &str) -> Option<(u32, Vec<u16>, u32)> {
    let m = POINTER.captures(line)?;
    let parts: Vec<&str> = m[1].split('+').map(str::trim).filter(|p| !p.is_empty()).collect();
    if parts.len() < 2 {
        return None;
    }
    let number = |s: &str| -> Option<u32> {
        if let Some(h) = s.strip_prefix('$') {
            u32::from_str_radix(h, 16).ok()
        } else if s.to_ascii_lowercase().starts_with("0x") {
            u32::from_str_radix(&s[2..], 16).ok()
        } else {
            s.parse().ok()
        }
    };
    let base = number(parts[0])?;
    let mut offsets = Vec::new();
    for p in &parts[1..] {
        offsets.push(u16::try_from(number(p)?).ok()?);
    }
    let value = number(m[2].trim())?;
    Some((base, offsets, value))
}

fn pointer_words(base: u32, offsets: &[u16], value: u32, address: u32) -> Vec<(u32, u32)> {
    let mut words = setreg_words("t8", base, address).to_vec();
    let mut cur = address + 8;
    words.push((cur, assemble_or_zero("lw t8, $0000(t8)", cur)));
    cur += 4;
    for off in &offsets[..offsets.len() - 1] {
        words.push((cur, assemble_or_zero(&format!("lw t8, ${off:04X}(t8)"), cur)));
        cur += 4;
    }
    words.extend(setreg_words("t9", value, cur));
    cur += 8;
    let last = offsets[offsets.len() - 1];
    words.push((cur, assemble_or_zero(&format!("sw t9, ${last:04X}(t8)"), cur)));
    words
}

fn string_words(text: &str, address: u32) -> Vec<(u32, u32)> {
    // Code Designer encodes as ASCII: anything else becomes '?'.
    let mut bytes: Vec<u8> =
        text.chars().map(|c| if c.is_ascii() { c as u8 } else { b'?' }).collect();
    bytes.push(0);
    while bytes.len() % 4 != 0 {
        bytes.push(0);
    }
    bytes
        .chunks_exact(4)
        .enumerate()
        .map(|(k, b)| (address + 4 * k as u32, u32::from_le_bytes([b[0], b[1], b[2], b[3]])))
        .collect()
}

/// Bytes a line takes, as the second pass will lay it out (so label
/// addresses line up).
fn measure(t: &str) -> u32 {
    if INCLUDE.is_match(t) || RAW.is_match(t) {
        return 0;
    }
    if HEXCODE.is_match(t) {
        return 4;
    }
    if SETREG.is_match(t) {
        return 8;
    }
    if let Some(m) = LI.captures(t) {
        return parse_signed32(&m[2]).map_or(4, |v| li_words(v) * 4);
    }
    if LA.is_match(t) {
        return 8;
    }
    if let Some(m) = MEM.captures(t) {
        let (Ok(_), Ok(v)) = (parse_offset16(&m[2]), parse_signed32(&m[5])) else { return 0 };
        return mem_words(mem_op(&m[4]), v) * 4;
    }
    if let Some(m) = LOAD.captures(t) {
        return if parse_offset16(&m[3]).is_ok() { 4 } else { 0 };
    }
    if let Some(m) = STORE.captures(t) {
        return if parse_offset16(&m[3]).is_ok() { 4 } else { 0 };
    }
    if let Some((_, offsets, _)) = pointer_directive(t) {
        return (offsets.len() as u32 + 5) * 4;
    }
    if t.to_ascii_lowercase().starts_with("pointer") {
        return 0;
    }
    if let Some(m) = STRING.captures(t) {
        return (m[1].chars().count() as u32 + 1).div_ceil(4) * 4;
    }
    let sidecar = ASSERT.is_match(t)
        || BREAKPOINT.is_match(t)
        || WATCHPOINT.is_match(t)
        || LOG_PREFIX.is_match(t)
        || FREEZE.is_match(t)
        || COND.is_match(t)
        || t.to_ascii_lowercase().starts_with("cond ")
        || END_COND.is_match(t)
        || TIMER.is_match(t)
        || END_TIMER.is_match(t);
    if sidecar {
        return 0;
    }
    if BRANCH_PSEUDOS.contains(&first_token(t).as_str()) { 8 } else { 4 }
}

fn first_token(line: &str) -> String {
    line.split(|c: char| c.is_whitespace() || c == ',').next().unwrap_or("").to_ascii_lowercase()
}

/// Whether a line is a comment the parser skips: `//`, `;`, `#`, or one that
/// closes a block comment.
fn is_comment(t: &str) -> bool {
    t.starts_with("//") || t.starts_with(';') || t.starts_with('#') || t.starts_with("*/")
}

/// Where each label is: names lower-case and qualified by their scopes.
fn label_map(lines: &[&str], external: &HashMap<String, u32>) -> HashMap<String, u32> {
    let mut map = external.clone();
    let mut address = 0u32;
    let mut in_block = false;
    let mut scopes: Vec<String> = Vec::new();
    for raw in lines {
        let t = raw.trim();
        if t.is_empty() {
            continue;
        }
        if in_block {
            if t.contains("*/") {
                in_block = false;
            }
            continue;
        }
        if t.starts_with("/*") {
            in_block = !t.contains("*/");
            continue;
        }
        if is_comment(t) {
            continue;
        }
        let t = strip_inline_comments(t);
        if t.trim().is_empty() {
            continue;
        }
        if let Some(m) = SCOPE.captures(&t) {
            scopes.push(m[1].to_lowercase());
            continue;
        }
        if t == "}" {
            scopes.pop();
            continue;
        }
        if let Some(m) = ADDRESS.captures(&t) {
            if let Ok(a) = parse_hex32(&m[1]) {
                address = a;
            }
            continue;
        }
        if let Some(m) = LABEL_DEF.captures(&t) {
            map.insert(qualified(&scopes, &m[1].to_lowercase()), address);
            continue;
        }
        address = address.wrapping_add(measure(&t));
    }
    map
}

fn qualified(scopes: &[String], name: &str) -> String {
    if scopes.is_empty() { name.to_owned() } else { format!("{}.{name}", scopes.join(".")) }
}

/// A label reference resolved through the scopes it is written in,
/// innermost first.
fn resolve(name: &str, scopes: &[String], labels: &HashMap<String, u32>) -> Option<String> {
    if labels.contains_key(name) {
        return Some(name.to_owned());
    }
    (0..scopes.len())
        .map(|keep| format!("{}.{name}", scopes[..scopes.len() - keep].join(".")))
        .find(|c| labels.contains_key(c))
}

struct Parser<'a> {
    labels: &'a HashMap<String, u32>,
    diagnostics: Vec<Diagnostic>,
    address: u32,
    frames: Vec<Frame>,
    scopes: Vec<String>,
}

impl Parser<'_> {
    fn diag(
        &mut self,
        severity: Severity,
        line: usize,
        message: String,
        text: &str,
        token: Option<&str>,
        code: Option<&str>,
    ) {
        self.diagnostics.push(Diagnostic::at(severity, line, message, text, token, code));
    }

    fn push(&mut self, item: Item) {
        self.frames.last_mut().expect("the root frame").items.push(item);
    }

    fn open(&mut self, kind: &'static str, head: Item) {
        self.frames.push(Frame { kind, head: Some(head), items: Vec::new() });
    }

    /// Closes the innermost block, putting it in its parent.
    fn close(&mut self) {
        let frame = self.frames.pop().expect("an open block");
        let item = match frame.head {
            Some(Item::Cond { line, address, value, .. }) => {
                Item::Cond { line, address, value, body: frame.items }
            }
            Some(Item::Timer { line, interval, .. }) => {
                Item::Timer { line, interval, body: frame.items }
            }
            _ => Item::Scope { body: frame.items },
        };
        self.push(item);
    }

    fn top_kind(&self) -> &'static str {
        self.frames.last().map_or("root", |f| f.kind)
    }

    fn gpr(&mut self, token: &str, line: usize, text: &str) -> Option<String> {
        match normalize_gpr(token) {
            Some(r) => Some(r.trim_start_matches('$').to_owned()),
            None => {
                self.diag(
                    Severity::Error,
                    line,
                    format!("unrecognized GPR register '{token}'"),
                    text,
                    Some(token),
                    Some("CDS0013"),
                );
                None
            }
        }
    }

    fn words(&mut self, line: usize, address: u32, words: Vec<(u32, u32)>) {
        self.push(Item::Words { line, address, words });
    }

    fn op(&mut self, line: usize, text: &str, address: u32, word: u32, mnemonic: &str) {
        self.push(Item::Op {
            line,
            text: text.to_owned(),
            op: Op { address, word, mnemonic: mnemonic.to_owned() },
        });
    }

    #[allow(clippy::too_many_lines)]
    fn line(&mut self, t: &str, n: usize) {
        if let Some(m) = SCOPE.captures(t) {
            self.scopes.push(m[1].to_lowercase());
            self.open("scope", Item::Scope { body: Vec::new() });
            return;
        }
        if t == "}" {
            if !self.scopes.is_empty() && self.top_kind() == "scope" {
                self.scopes.pop();
                self.close();
            } else if !self.scopes.is_empty() {
                let kind = self.top_kind();
                self.diag(
                    Severity::Error,
                    n,
                    format!("'}}' closes a scope but a '{kind}' block is still open"),
                    t,
                    Some("}"),
                    None,
                );
            } else {
                self.diag(
                    Severity::Error,
                    n,
                    "unexpected '}' with no open scope".into(),
                    t,
                    Some("}"),
                    None,
                );
            }
            return;
        }
        if INCLUDE.is_match(t) {
            return;
        }
        if let Some(m) = ADDRESS.captures(t) {
            match parse_hex32(&m[1]) {
                Ok(a) => {
                    self.address = a;
                    if a & 3 != 0 {
                        self.diag(
                            Severity::Warning,
                            n,
                            format!("address ${a:08X} is not word-aligned; instructions must start on a 4-byte boundary"),
                            t,
                            Some(&m[1]),
                            Some("CDS0015"),
                        );
                    }
                }
                Err(e) => self.diag(
                    Severity::Error,
                    n,
                    format!("invalid address: {e}"),
                    t,
                    Some(&m[1]),
                    Some("CDS0014"),
                ),
            }
            return;
        }
        if let Some(m) = RAW.captures(t) {
            let code = u32::from_str_radix(&m[1], 16).unwrap_or(0);
            let value = u32::from_str_radix(&m[2], 16).unwrap_or(0);
            self.push(Item::Raw { line: n, code, value });
            return;
        }
        if let Some(m) = HEXCODE.captures(t) {
            match parse_hex32(&m[1]) {
                Ok(v) => self.words(n, self.address, vec![(self.address, v)]),
                Err(e) => self.diag(
                    Severity::Error,
                    n,
                    format!("invalid hexcode value: {e}"),
                    t,
                    Some(&m[1]),
                    Some("CDS0014"),
                ),
            }
            self.address += 4;
            return;
        }
        if let Some(m) = SETREG.captures(t) {
            if let Some(reg) = self.gpr(&m[1], n, t) {
                match parse_value32(&m[2]) {
                    Ok(v) => {
                        self.words(n, self.address, setreg_words(&reg, v, self.address).to_vec());
                    }
                    Err(e) => self.diag(
                        Severity::Error,
                        n,
                        format!("invalid setreg value: {e}"),
                        t,
                        Some(&m[2]),
                        Some("CDS0014"),
                    ),
                }
            }
            self.address += 8;
            return;
        }
        if let Some(m) = LI.captures(t) {
            let reg = self.gpr(&m[1], n, t);
            let v = match parse_signed32(&m[2]) {
                Ok(v) => v,
                Err(e) => {
                    self.diag(
                        Severity::Error,
                        n,
                        format!("invalid li value: {e}"),
                        t,
                        Some(&m[2]),
                        Some("CDS0014"),
                    );
                    self.address += 4;
                    return;
                }
            };
            let words = li_words(v);
            if let Some(reg) = reg {
                if words == 1 {
                    let text = if v < 0 || v <= 0x7fff {
                        format!("addiu ${reg}, $zero, {v}")
                    } else {
                        format!("ori ${reg}, $zero, ${v:04X}")
                    };
                    let mnemonic = text.split(' ').next().unwrap_or("").to_owned();
                    let word = assemble_or_zero(&text, self.address);
                    self.op(n, t, self.address, word, &mnemonic);
                } else {
                    self.words(
                        n,
                        self.address,
                        setreg_words(&reg, v as u32, self.address).to_vec(),
                    );
                }
            }
            self.address += words * 4;
            return;
        }
        if let Some(m) = LA.captures(t) {
            let target = m[2].to_owned();
            if let Some(reg) = self.gpr(&m[1], n, t) {
                let numeric = target.starts_with('$')
                    || target.to_ascii_lowercase().starts_with("0x")
                    || target.starts_with(|c: char| c.is_ascii_digit());
                if numeric {
                    match parse_hex32(&target) {
                        Ok(a) => self.words(
                            n,
                            self.address,
                            setreg_words(&reg, a, self.address).to_vec(),
                        ),
                        Err(e) => self.diag(
                            Severity::Error,
                            n,
                            format!("invalid la address: {e}"),
                            t,
                            Some(&target),
                            Some("CDS0014"),
                        ),
                    }
                } else {
                    let name = target.to_lowercase();
                    let a = match resolve(&name, &self.scopes, self.labels) {
                        Some(q) => self.labels[&q],
                        None => {
                            self.diag(
                                Severity::Error,
                                n,
                                format!("unresolved label reference ':{name}' in '{t}'"),
                                t,
                                Some(&format!(":{name}")),
                                Some("CDS0012"),
                            );
                            0
                        }
                    };
                    self.words(n, self.address, setreg_words(&reg, a, self.address).to_vec());
                }
            }
            self.address += 8;
            return;
        }
        if let Some(m) = MEM.captures(t) {
            let offset = match parse_offset16(&m[2]) {
                Ok(o) => o,
                Err(e) => {
                    self.diag(
                        Severity::Error,
                        n,
                        format!("invalid mem[] offset: {e}"),
                        t,
                        Some(&m[2]),
                        Some("CDS0014"),
                    );
                    return;
                }
            };
            let v = match parse_signed32(&m[5]) {
                Ok(v) => v,
                Err(e) => {
                    self.diag(
                        Severity::Error,
                        n,
                        format!("invalid mem[] operand: {e}"),
                        t,
                        Some(&m[5]),
                        Some("CDS0014"),
                    );
                    return;
                }
            };
            let op = mem_op(&m[4]);
            let count = mem_words(op, v);
            if let Some(reg) = self.gpr(&m[3], n, t) {
                let suffix = m.get(1).map_or("", |g| g.as_str());
                self.words(n, self.address, mem_ops(offset, &reg, op, v, self.address, suffix));
                let message = if mem_uses_at(op, v) {
                    "registers $t9 and $at are clobbered by mem[] expansion"
                } else {
                    "register $t9 is clobbered by mem[] expansion"
                };
                self.diag(Severity::Warning, n, message.into(), t, Some("mem"), Some("CDS0003"));
            }
            self.address += count * 4;
            return;
        }
        for (pattern, is_load) in [(&LOAD, true), (&STORE, false)] {
            if let Some(m) = pattern.captures(t) {
                let reg = self.gpr(&m[2], n, t);
                let base = self.gpr(&m[4], n, t);
                let what = if is_load { "load" } else { "store" };
                match parse_offset16(&m[3]) {
                    Err(e) => self.diag(
                        Severity::Error,
                        n,
                        format!("invalid {what} offset: {e}"),
                        t,
                        Some(&m[3]),
                        Some("CDS0014"),
                    ),
                    Ok(offset) => {
                        if let (Some(reg), Some(base)) = (reg, base) {
                            let (load, store) = sized(m.get(1).map_or("", |g| g.as_str()));
                            let mnemonic = if is_load { load } else { store };
                            let word = assemble_or_zero(
                                &format!("{mnemonic} ${reg}, ${offset:04X}(${base})"),
                                self.address,
                            );
                            self.words(n, self.address, vec![(self.address, word)]);
                        }
                    }
                }
                self.address += 4;
                return;
            }
        }
        if let Some((base, offsets, value)) = pointer_directive(t) {
            let words = pointer_words(base, &offsets, value, self.address);
            let count = words.len() as u32;
            self.words(n, self.address, words);
            self.diag(
                Severity::Warning,
                n,
                "pointer directive clobbers scratch registers $t8 and $t9".into(),
                t,
                Some("pointer"),
                Some("CDS0009"),
            );
            self.address += count * 4;
            return;
        }
        if t.to_ascii_lowercase().starts_with("pointer") {
            self.diag(
                Severity::Error,
                n,
                "malformed pointer directive; expected pointer $BASE + $OFFSET [+ $OFFSET ...] = $VALUE".into(),
                t,
                Some("pointer"),
                Some("CDS0010"),
            );
            return;
        }
        if let Some(m) = STRING.captures(t) {
            let words = string_words(&m[1], self.address);
            let count = words.len() as u32;
            self.words(n, self.address, words);
            self.address += count * 4;
            return;
        }
        if let Some(m) = LABEL_DEF.captures(t) {
            let local = m[1].to_lowercase();
            let full = qualified(&self.scopes, &local);
            if let Some(&mapped) = self.labels.get(&full) {
                if mapped != self.address {
                    self.diag(
                        Severity::Error,
                        n,
                        format!("label '{full}' is defined more than once (references resolve to the last definition at ${mapped:08X})"),
                        t,
                        Some(&local),
                        Some("CDS0021"),
                    );
                }
            }
            return;
        }
        if let Some(m) = ASSERT.captures(t) {
            let address_text = m.get(1).or_else(|| m.get(2)).map_or("", |g| g.as_str()).to_owned();
            let address = match parse_hex32(&address_text) {
                Ok(a) => a,
                Err(e) => {
                    return self.diag(
                        Severity::Error,
                        n,
                        format!("invalid assert address: {e}"),
                        t,
                        Some(&address_text),
                        Some("CDS0014"),
                    );
                }
            };
            let value = match parse_hex32(&m[4]) {
                Ok(v) => v,
                Err(e) => {
                    return self.diag(
                        Severity::Error,
                        n,
                        format!("invalid assert value: {e}"),
                        t,
                        Some(&m[4]),
                        Some("CDS0014"),
                    );
                }
            };
            self.push(Item::Sidecar(Sidecar::Assert {
                address,
                equal: &m[3] == "==",
                value,
                line: n,
            }));
            return;
        }
        if let Some(m) = BREAKPOINT.captures(t) {
            let mut address = self.address;
            if let Some(g) = m.get(1) {
                match parse_hex32(g.as_str()) {
                    Ok(a) => address = a,
                    Err(e) => {
                        return self.diag(
                            Severity::Error,
                            n,
                            format!("invalid breakpoint address: {e}"),
                            t,
                            Some(g.as_str()),
                            Some("CDS0014"),
                        );
                    }
                }
            }
            self.push(Item::Sidecar(Sidecar::Breakpoint { address, line: n }));
            return;
        }
        if let Some(m) = WATCHPOINT.captures(t) {
            let mut address = self.address;
            if let Some(g) = m.get(2) {
                match parse_hex32(g.as_str()) {
                    Ok(a) => address = a,
                    Err(e) => {
                        return self.diag(
                            Severity::Error,
                            n,
                            format!("invalid watchpoint address: {e}"),
                            t,
                            Some(g.as_str()),
                            Some("CDS0014"),
                        );
                    }
                }
            }
            let mut size = 4;
            if let Some(g) = m.get(3) {
                match g.as_str().parse::<u32>() {
                    Ok(s) if s > 0 => size = s,
                    _ => {
                        return self.diag(
                            Severity::Error,
                            n,
                            format!(
                                "invalid watchpoint size '{}' (expected 1, 2, 4 or 8)",
                                g.as_str()
                            ),
                            t,
                            Some(g.as_str()),
                            Some("CDS0014"),
                        );
                    }
                }
            }
            let access = match m.get(1).map(|g| g.as_str().to_ascii_lowercase()).as_deref() {
                Some("read") => Access::Read,
                Some("rw" | "readwrite") => Access::ReadWrite,
                _ => Access::Write,
            };
            self.push(Item::Sidecar(Sidecar::Watchpoint { address, size, access, line: n }));
            return;
        }
        if let Some(m) = LOG.captures(t) {
            self.push(Item::Sidecar(Sidecar::Log { message: m[2].to_owned(), line: n }));
            return;
        }
        if LOG_PREFIX.is_match(t) {
            let token = if t.to_ascii_lowercase().starts_with("print") { "print" } else { "log" };
            self.diag(
                Severity::Error,
                n,
                "malformed log/print directive; expected log \"message\" or print \"message\""
                    .into(),
                t,
                Some(token),
                Some("CDS0008"),
            );
            return;
        }
        if let Some(m) = FREEZE.captures(t) {
            let size = m.get(1).map_or("word".to_owned(), |g| g.as_str().to_ascii_lowercase());
            let address = match parse_hex32(&m[2]) {
                Ok(a) => a,
                Err(e) => {
                    return self.diag(
                        Severity::Error,
                        n,
                        format!("invalid freeze address: {e}"),
                        t,
                        Some(&m[2]),
                        Some("CDS0014"),
                    );
                }
            };
            let value = match parse_hex32(&m[3]) {
                Ok(v) => v,
                Err(e) => {
                    return self.diag(
                        Severity::Error,
                        n,
                        format!("invalid freeze value: {e}"),
                        t,
                        Some(&m[3]),
                        Some("CDS0014"),
                    );
                }
            };
            let (kind, max) = match size.as_str() {
                "byte" => (0, 0xff),
                "half" => (1, 0xffff),
                _ => (2, u32::MAX),
            };
            if value > max {
                self.diag(
                    Severity::Warning,
                    n,
                    format!("freeze {size} value ${value:X} exceeds the {size} range and will be truncated"),
                    t,
                    Some(&m[3]),
                    Some("CDS0016"),
                );
            }
            self.push(Item::Freeze { line: n, kind, address, value });
            return;
        }
        if let Some(m) = COND.captures(t) {
            let address_text = m.get(1).or_else(|| m.get(2)).map_or("", |g| g.as_str()).to_owned();
            let address = match parse_hex32(&address_text) {
                Ok(a) => a,
                Err(e) => {
                    return self.diag(
                        Severity::Error,
                        n,
                        format!("invalid cond address: {e}"),
                        t,
                        Some(&address_text),
                        Some("CDS0014"),
                    );
                }
            };
            let value = match parse_hex32(&m[3]) {
                Ok(v) => v,
                Err(e) => {
                    return self.diag(
                        Severity::Error,
                        n,
                        format!("invalid cond value: {e}"),
                        t,
                        Some(&m[3]),
                        Some("CDS0014"),
                    );
                }
            };
            self.open("cond", Item::Cond { line: n, address, value, body: Vec::new() });
            return;
        }
        if t.to_ascii_lowercase().starts_with("cond ") {
            self.diag(
                Severity::Error,
                n,
                "malformed cond directive; expected cond mem[$ADDR] == VALUE (only == is supported)".into(),
                t,
                Some("cond"),
                Some("CDS0017"),
            );
            return;
        }
        if let Some(m) = TIMER.captures(t) {
            let Ok(interval) = m[1].parse::<u32>() else {
                return self.diag(
                    Severity::Error,
                    n,
                    format!("timer interval '{}' is out of range", &m[1]),
                    t,
                    Some("timer"),
                    Some("CDS0014"),
                );
            };
            if interval == 0 {
                self.diag(
                    Severity::Warning,
                    n,
                    "timer interval 0 will never execute its body".into(),
                    t,
                    Some("timer"),
                    Some("CDS0012"),
                );
            }
            self.open("timer", Item::Timer { line: n, interval, body: Vec::new() });
            return;
        }
        for (pattern, kind) in [(&END_COND, "cond"), (&END_TIMER, "timer")] {
            if pattern.is_match(t) {
                if self.top_kind() == kind {
                    self.close();
                } else {
                    let end = format!("end{kind}");
                    self.diag(
                        Severity::Error,
                        n,
                        format!("unexpected '{end}' with no open {kind} block"),
                        t,
                        Some(&end),
                        None,
                    );
                }
                return;
            }
        }
        self.operation(t, n);
    }

    /// An instruction line, with its `:label` operand (or `hi`/`lo` halves)
    /// resolved as Code Designer does.
    fn operation(&mut self, line: &str, n: usize) {
        let resolved = self.hi_lo(line, n);
        let mut label = String::new();
        let mut core = resolved.clone();
        let mut comma_operand = false;
        if let Some(colon) = resolved.rfind(':').filter(|&c| c > 0) {
            let candidate = resolved[colon + 1..].trim();
            if LABEL_CANDIDATE.is_match(candidate) {
                label = candidate.to_lowercase();
                core = resolved[..colon].trim_end().to_owned();
                comma_operand = core.ends_with(',');
                if comma_operand {
                    core = core.trim_end_matches(',').trim_end().to_owned();
                }
            }
        }
        let parts: Vec<&str> = core.split([' ', '\t', ',']).filter(|p| !p.is_empty()).collect();
        let Some(first) = parts.first() else { return };
        let mnemonic = first.to_lowercase();
        if BRANCH_PSEUDOS.contains(&mnemonic.as_str()) {
            let parts: Vec<String> = parts.iter().map(|s| (*s).to_owned()).collect();
            self.branch_pseudo(line, n, &mnemonic, &parts, &label);
            return;
        }
        let append = |core: &str, operand: &str| {
            if comma_operand { format!("{core}, {operand}") } else { format!("{core} {operand}") }
        };
        let mut assembly = core.clone();
        if !label.is_empty() {
            match resolve(&label, &self.scopes, self.labels) {
                None => {
                    self.diag(
                        Severity::Warning,
                        n,
                        format!("unresolved label reference ':{label}' in '{line}'"),
                        line,
                        Some(&format!(":{label}")),
                        Some("CDS0001"),
                    );
                }
                Some(q) => {
                    let target = self.labels[&q];
                    if BRANCHES.contains(&mnemonic.as_str()) {
                        if let Some(offset) =
                            self.branch_offset(target, self.address, n, line, &label)
                        {
                            assembly = append(&core, &format!("${offset:04X}"));
                        }
                    } else if JUMPS.contains(&mnemonic.as_str()) {
                        let effective =
                            (self.address.wrapping_add(4) & 0xf000_0000) | (target & 0x0fff_ffff);
                        if effective & 0x1fff_ffff != target & 0x1fff_ffff {
                            self.diag(
                                Severity::Error,
                                n,
                                format!(
                                    "jump target ':{label}' (${target:08X}) is outside the 256 MB region reachable from ${:08X} (the jump would land at ${effective:08X})",
                                    self.address
                                ),
                                line,
                                Some(&format!(":{label}")),
                                Some("CDS0019"),
                            );
                        }
                        assembly = format!("{mnemonic} ${target:08X}");
                    } else if mnemonic == "lui" {
                        assembly = append(&core, &format!("${:04X}", target >> 16));
                    } else {
                        let lo = target & 0xffff;
                        if lo >= 0x8000 && SIGN_EXTENDING.contains(&mnemonic.as_str()) {
                            self.diag(
                                Severity::Warning,
                                n,
                                format!("low half of ':{label}' (${lo:04X}) is sign-extended by {mnemonic}; pair it with lui $(hi+1) or use ori / la instead"),
                                line,
                                Some(&format!(":{label}")),
                                Some("CDS0018"),
                            );
                        }
                        assembly = append(&core, &format!("${lo:04X}"));
                    }
                }
            }
        }
        let word = match assemble(&assembly, self.address) {
            Ok(w) => w,
            Err(e) => {
                self.diag(
                    Severity::Error,
                    n,
                    format!("assembly failed for '{assembly}': {e}"),
                    line,
                    Some(&mnemonic),
                    Some("CDS0002"),
                );
                0
            }
        };
        self.op(n, line, self.address, word, &mnemonic);
        self.address += 4;
    }

    /// `blt/bgt/ble/bge[u] rs, rt, :label`: `slt[u] $at` and a branch on it.
    fn branch_pseudo(
        &mut self,
        line: &str,
        n: usize,
        mnemonic: &str,
        parts: &[String],
        label: &str,
    ) {
        let offset_text = if parts.len() == 4 {
            Some(parts[3].clone())
        } else if parts.len() != 3 || label.is_empty() {
            self.diag(
                Severity::Error,
                n,
                format!("expected '{mnemonic} rs, rt, :label'"),
                line,
                Some(mnemonic),
                Some("CDS0002"),
            );
            self.zero_words(n, line, mnemonic, 2);
            return;
        } else {
            None
        };
        let rs = self.gpr(&parts[1], n, line);
        let rt = self.gpr(&parts[2], n, line);
        let (Some(rs), Some(rt)) = (rs, rt) else {
            self.zero_words(n, line, mnemonic, 2);
            return;
        };
        let unsigned = mnemonic.ends_with('u');
        let base = if unsigned { &mnemonic[..mnemonic.len() - 1] } else { mnemonic };
        let slt = if unsigned { "sltu" } else { "slt" };
        let swap = base == "bgt" || base == "ble";
        let branch = if base == "blt" || base == "bgt" { "bne" } else { "beq" };
        let (a, b) = if swap { (&rt, &rs) } else { (&rs, &rt) };
        let slt_word = assemble_or_zero(&format!("{slt} $at, ${a}, ${b}"), self.address);
        let branch_at = self.address + 4;
        let operand = if label.is_empty() {
            offset_text.unwrap_or_default()
        } else {
            match resolve(label, &self.scopes, self.labels) {
                None => {
                    self.diag(
                        Severity::Error,
                        n,
                        format!("unresolved label reference ':{label}' in '{line}'"),
                        line,
                        Some(&format!(":{label}")),
                        Some("CDS0001"),
                    );
                    "$0000".into()
                }
                Some(q) => {
                    let offset =
                        self.branch_offset(self.labels[&q], branch_at, n, line, label).unwrap_or(0);
                    format!("${offset:04X}")
                }
            }
        };
        let text = format!("{branch} $at, $zero, {operand}");
        let branch_word = match assemble(&text, branch_at) {
            Ok(w) => w,
            Err(e) => {
                self.diag(
                    Severity::Error,
                    n,
                    format!("assembly failed for '{text}': {e}"),
                    line,
                    Some(mnemonic),
                    Some("CDS0002"),
                );
                0
            }
        };
        self.diag(
            Severity::Warning,
            n,
            format!("register $at is clobbered by {mnemonic} expansion"),
            line,
            Some(mnemonic),
            Some("CDS0020"),
        );
        self.op(n, line, self.address, slt_word, slt);
        self.op(n, line, branch_at, branch_word, branch);
        self.address += 8;
    }

    fn zero_words(&mut self, n: usize, line: &str, mnemonic: &str, count: u32) {
        for _ in 0..count {
            self.op(n, line, self.address, 0, mnemonic);
            self.address += 4;
        }
    }

    /// The 16-bit offset a branch at `at` needs to reach `target`.
    fn branch_offset(
        &mut self,
        target: u32,
        at: u32,
        n: usize,
        line: &str,
        label: &str,
    ) -> Option<u16> {
        let delta = i64::from(target) - (i64::from(at) + 4);
        let token = format!(":{label}");
        if delta & 3 != 0 {
            self.diag(
                Severity::Error,
                n,
                format!("branch target ':{label}' (${target:08X}) is not word-aligned"),
                line,
                Some(&token),
                Some("CDS0019"),
            );
            return None;
        }
        let words = delta / 4;
        if !(-0x8000..=0x7fff).contains(&words) {
            self.diag(
                Severity::Error,
                n,
                format!("branch target ':{label}' (${target:08X}) is out of range for a 16-bit branch offset (±128 KB); use j/jal instead"),
                line,
                Some(&token),
                Some("CDS0019"),
            );
            return None;
        }
        Some(words as i16 as u16)
    }

    /// `hi(:label)` and `lo(:label)` replaced by the label's halves.
    fn hi_lo(&mut self, line: &str, n: usize) -> String {
        if !line.contains('(') {
            return line.to_owned();
        }
        let mut errors = Vec::new();
        let out = HI_LO
            .replace_all(line, |c: &regex::Captures| {
                let name = c[2].to_lowercase();
                match resolve(&name, &self.scopes, self.labels) {
                    None => {
                        errors.push((name, c[0].to_owned()));
                        "$0000".to_owned()
                    }
                    Some(q) => {
                        let a = self.labels[&q];
                        if c[1].eq_ignore_ascii_case("hi") {
                            format!("${:04X}", a >> 16)
                        } else {
                            format!("${:04X}", a & 0xffff)
                        }
                    }
                }
            })
            .into_owned();
        for (name, token) in errors {
            self.diag(
                Severity::Error,
                n,
                format!("unresolved label reference ':{name}' in '{line}'"),
                line,
                Some(&token),
                Some("CDS0001"),
            );
        }
        out
    }
}

/// Executable items in address order, for the delay-slot check: each
/// instruction on its own, each directive as one entry.
fn executables<'a>(items: &'a [Item], out: &mut Vec<(Option<&'a Op>, u32, usize, &'a str)>) {
    for item in items {
        match item {
            Item::Op { op, line, text } => out.push((Some(op), op.address, *line, text)),
            Item::Words { address, line, .. } => out.push((None, *address, *line, "")),
            Item::Scope { body } => executables(body, out),
            _ => {}
        }
    }
}

fn delay_slots(items: &[Item], diagnostics: &mut Vec<Diagnostic>) {
    let mut list = Vec::new();
    executables(items, &mut list);
    for (k, &(op, _, line, text)) in list.iter().enumerate() {
        let Some(op) = op.filter(|op| DELAY_SLOT.contains(&op.mnemonic.as_str())) else { continue };
        match list.get(k + 1) {
            Some(&(next, address, _, _)) if address == op.address.wrapping_add(4) => {
                if let Some(next) = next.filter(|n| DELAY_SLOT.contains(&n.mnemonic.as_str())) {
                    diagnostics.push(Diagnostic::at(
                        Severity::Warning,
                        line,
                        format!("instruction '{}' has an unsafe delay slot containing control-flow instruction '{}'", op.mnemonic, next.mnemonic),
                        text,
                        Some(&op.mnemonic),
                        Some("CDS0007"),
                    ));
                }
            }
            _ => diagnostics.push(Diagnostic::at(
                Severity::Warning,
                line,
                format!(
                    "instruction '{}' has an empty branch delay slot (NOP recommended)",
                    op.mnemonic
                ),
                text,
                Some(&op.mnemonic),
                Some("CDS0006"),
            )),
        }
    }
}

/// An item's words: what `Compile` writes (cheat-engine blocks have none).
fn item_words(item: &Item, out: &mut Vec<(u32, u32)>) {
    match item {
        Item::Op { op, .. } => out.push((op.address, op.word)),
        Item::Words { words, .. } => out.extend(words),
        Item::Scope { body } => body.iter().for_each(|i| item_words(i, out)),
        _ => {}
    }
}

/// Address bits a raw code carries for EE RAM.
const RAW_MASK: u32 = 0x01ff_ffff;

fn codes(items: &[Item], out: &mut Vec<Code>, diagnostics: &mut Vec<Diagnostic>) {
    for item in items {
        match item {
            Item::Raw { line, code, value } => {
                out.push(Code { code: *code, value: *value, line: *line });
            }
            Item::Freeze { line, kind, address, value } => {
                let mask = match kind {
                    0 => 0xff,
                    1 => 0xffff,
                    _ => u32::MAX,
                };
                out.push(Code {
                    code: kind << 28 | (address & RAW_MASK),
                    value: value & mask,
                    line: *line,
                });
            }
            Item::Cond { line, address, value, body } => {
                let mut inner = Vec::new();
                codes(body, &mut inner, diagnostics);
                if inner.len() + 1 > 0xff {
                    diagnostics.push(Diagnostic {
                        severity: Severity::Error,
                        code: None,
                        line: *line,
                        column: 1,
                        message: format!(
                            "cond block on line {line} guards {} codes; at most 254 fit in a multi-line conditional.",
                            inner.len()
                        ),
                    });
                    continue;
                }
                let at = address & RAW_MASK;
                let count = inner.len() as u32;
                out.push(Code {
                    code: 0xe000_0000 | ((count + 1) << 16) | (value & 0xffff),
                    value: at,
                    line: *line,
                });
                out.push(Code {
                    code: 0xe000_0000 | (count << 16) | (value >> 16),
                    value: (at + 2) & RAW_MASK,
                    line: *line,
                });
                out.extend(inner);
            }
            Item::Timer { line, interval, body } => {
                let mut inner = Vec::new();
                codes(body, &mut inner, diagnostics);
                out.push(Code {
                    code: 0xb000_0000 | (inner.len() as u32 & 0x0fff_ffff),
                    value: *interval,
                    line: *line,
                });
                out.extend(inner);
            }
            Item::Scope { body } => codes(body, out, diagnostics),
            Item::Op { line, .. } | Item::Words { line, .. } => {
                let mut words = Vec::new();
                item_words(item, &mut words);
                for (address, word) in words {
                    out.push(Code {
                        code: 0x2000_0000 | (address & 0x0fff_ffff),
                        value: word,
                        line: *line,
                    });
                }
            }
            Item::Sidecar(_) => {}
        }
    }
}

fn sidecars(items: &[Item], out: &mut Vec<Sidecar>) {
    for item in items {
        match item {
            Item::Sidecar(s) => out.push(s.clone()),
            Item::Scope { body } => sidecars(body, out),
            _ => {}
        }
    }
}

/// Parses preprocessed source.
pub(crate) fn parse(source: &str, external: &HashMap<String, u32>) -> Parsed {
    let normalized = source.replace("\r\n", "\n");
    let lines: Vec<&str> = normalized.split('\n').collect();
    let labels = label_map(&lines, external);
    let mut p = Parser {
        labels: &labels,
        diagnostics: Vec::new(),
        address: 0,
        frames: vec![Frame { kind: "root", head: None, items: Vec::new() }],
        scopes: Vec::new(),
    };
    let mut in_block = false;
    let mut block_start = 0;
    for (k, raw) in lines.iter().enumerate() {
        let n = k + 1;
        let t = raw.trim();
        if t.is_empty() {
            continue;
        }
        if in_block {
            if t.contains("*/") {
                in_block = false;
            }
            continue;
        }
        if t.starts_with("/*") {
            in_block = !t.contains("*/");
            block_start = n;
            continue;
        }
        if is_comment(t) {
            continue;
        }
        let t = strip_inline_comments(t);
        if t.trim().is_empty() {
            continue;
        }
        p.line(t.trim(), n);
    }
    if in_block {
        p.diag(
            Severity::Error,
            block_start,
            "unterminated multi-line comment".into(),
            "/*",
            Some("/*"),
            None,
        );
    }
    let last = lines.len().max(1);
    let last_text = lines.last().map_or("", |l| l.trim());
    while let Some(scope) = p.scopes.pop() {
        p.diag(
            Severity::Error,
            last,
            format!("unterminated scope '{scope}' — missing '}}'"),
            last_text,
            Some(&scope),
            Some("CDS0004"),
        );
    }
    if p.frames.iter().any(|f| f.kind == "cond") {
        p.diag(
            Severity::Error,
            last,
            "unterminated cond block — missing 'endcond'".into(),
            last_text,
            Some("cond"),
            Some("CDS0005"),
        );
    }
    if p.frames.iter().any(|f| f.kind == "timer") {
        p.diag(
            Severity::Error,
            last,
            "unterminated timer block — missing 'endtimer'".into(),
            last_text,
            Some("timer"),
            Some("CDS0011"),
        );
    }
    while p.frames.len() > 1 {
        p.close();
    }
    let items = p.frames.pop().expect("the root frame").items;
    let mut diagnostics = p.diagnostics;
    delay_slots(&items, &mut diagnostics);
    let mut out_codes = Vec::new();
    codes(&items, &mut out_codes, &mut diagnostics);
    let mut words = Vec::new();
    items.iter().for_each(|i| item_words(i, &mut words));
    let mut out_sidecars = Vec::new();
    sidecars(&items, &mut out_sidecars);
    // Columns were found in the trimmed line (as Code Designer finds them);
    // editors want them in the line as written.
    for d in &mut diagnostics {
        let raw = lines.get(d.line.wrapping_sub(1)).copied().unwrap_or("");
        d.column += raw.chars().take_while(|c| c.is_whitespace()).count();
    }
    Parsed { codes: out_codes, words, sidecars: out_sidecars, diagnostics }
}
