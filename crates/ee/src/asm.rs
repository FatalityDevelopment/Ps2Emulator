//! R5900 (and R3000A) assembler: one line of assembly to one instruction
//! word, the inverse of [`crate::disasm`].
//!
//! The mnemonics and their operand layouts are read from the disassembler's
//! own decoder, so the two directions share one table: every selector field
//! of every decoder (the primary opcode, SPECIAL's function, REGIMM's `rt`,
//! the coprocessors' `rs`, MMI's function and sub-function) is decoded once,
//! and each mnemonic keeps the word that selects it with its operand fields
//! cleared. Encoding a line fills in those fields.
//!
//! The syntax is Code Designer's: registers as `t0`, `$t0`, `$8` or `r8`;
//! numbers in decimal, or hex with `0x` or `$` (`$0010`); `offset(base)` and
//! `(base)`; absolute branch and jump targets; and its single-word
//! pseudo-instructions (`nop`, `move`, `not`, `neg`, `negu`, `b`, `bal`,
//! `beqz`, `bnez`, `beqzl`, `bnezl`, `li`, `sync.p`, `jalr rs`).

use std::collections::HashMap;
use std::sync::OnceLock;

use crate::{
    Instruction,
    disasm::{self, COP0_NAMES, GPR_NAMES, Ops},
};

/// Why a line did not assemble, and where (1-based column of the operand, or
/// of the mnemonic; 0 when it is about the whole line).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AsmError {
    /// 1-based column in the line.
    pub column: usize,
    /// What is wrong, for people.
    pub message: String,
}

impl std::fmt::Display for AsmError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.column > 0 {
            write!(f, "column {}: {}", self.column, self.message)
        } else {
            f.write_str(&self.message)
        }
    }
}

impl std::error::Error for AsmError {}

/// Which CPU a line is assembled for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cpu {
    /// The EE's R5900: everything the disassembler decodes.
    R5900,
    /// The IOP's R3000A: MIPS I, without the R5900's 64-bit, MMI, FPU,
    /// branch-likely and trap instructions.
    R3000,
}

const RS: u32 = 0x1f << 21;
const RT: u32 = 0x1f << 16;
const RD: u32 = 0x1f << 11;
const SA: u32 = 0x1f << 6;
const IMM: u32 = 0xffff;
const TARGET: u32 = 0x03ff_ffff;

/// The fields a layout's operands fill.
fn fields(ops: Ops, base: u32) -> u32 {
    match ops {
        Ops::None => 0,
        Ops::RdRsRt | Ops::RdRtRs => RD | RS | RT,
        Ops::RdRtSa => RD | RT | SA,
        Ops::RdRt => RD | RT,
        Ops::RdRs => RD | RS,
        Ops::Rd => RD,
        Ops::Rs => RS,
        Ops::RsRt => RS | RT,
        Ops::RtRsSimm | Ops::RtRsUimm | Ops::Memory | Ops::FpuMemory | Ops::VuMemory => {
            RT | RS | IMM
        }
        Ops::RtUimm => RT | IMM,
        Ops::RsSimm | Ops::Branch1 => RS | IMM,
        Ops::Branch2 => RS | RT | IMM,
        Ops::Jump if base >> 26 <= 3 => TARGET,
        Ops::Jump => IMM,
        Ops::Cop0Move | Ops::Cop1Move | Ops::Cop1Control => RT | RD,
        Ops::FdFsFt => SA | RD | RT,
        Ops::FdFs => SA | RD,
        Ops::FdFt => SA | RT,
        Ops::FsFt => RD | RT,
    }
}

/// How many operands a layout takes.
fn arity(ops: Ops) -> usize {
    match ops {
        Ops::None => 0,
        Ops::Rd | Ops::Rs | Ops::Jump => 1,
        Ops::RdRsRt | Ops::RdRtRs | Ops::RdRtSa | Ops::RtRsSimm | Ops::RtRsUimm | Ops::Branch2 => 3,
        Ops::FdFsFt => 3,
        _ => 2,
    }
}

/// Every word that selects a mnemonic, as the decoders read them.
fn selector_words() -> Vec<u32> {
    let mut words = Vec::new();
    for op in 0..64u32 {
        let base = op << 26;
        match op {
            0x00 => {
                for funct in 0..64 {
                    // `rd` picks a layout for jalr (31: `jalr rs`) and for
                    // mult and multu (non-zero: three operands).
                    words.extend([base | funct, base | 1 << 11 | funct, base | 31 << 11 | funct]);
                }
            }
            0x01 => words.extend((0..32).map(|rt| base | rt << 16)),
            0x10 => {
                words.extend([base, base | 4 << 21]);
                words.extend((0..4).map(|rt| base | 8 << 21 | rt << 16));
                words.extend((0..64).map(|funct| base | 0x10 << 21 | funct));
            }
            0x11 => {
                words.extend([0, 2, 4, 6].map(|rs| base | rs << 21));
                words.extend((0..4).map(|rt| base | 8 << 21 | rt << 16));
                words.extend((0..64).map(|funct| base | 0x10 << 21 | funct));
                words.push(base | 0x14 << 21 | 0x20);
            }
            0x1c => {
                for funct in 0..64 {
                    words.extend((0..32).map(|sub| base | sub << 6 | funct));
                }
            }
            _ => words.push(base),
        }
    }
    words
}

type Table = HashMap<&'static str, Vec<(u32, Ops)>>;

/// Each mnemonic's selecting words with their operand fields cleared, one
/// per operand layout.
fn table() -> &'static Table {
    static TABLE: OnceLock<Table> = OnceLock::new();
    TABLE.get_or_init(|| {
        let mut table: Table = HashMap::new();
        for word in selector_words() {
            let Some((name, ops)) = disasm::decode(Instruction(word)) else { continue };
            let base = word & !fields(ops, word);
            let forms = table.entry(name).or_default();
            if !forms.iter().any(|&(_, o)| o == ops) {
                forms.push((base, ops));
            }
        }
        table
    })
}

/// R5900 instructions the R3000A does not have: 64-bit integer, MMI and
/// quadword, FPU, branch-likely, trap, conditional-move and SA ones.
fn r3000_lacks(word: u32) -> bool {
    let op = word >> 26;
    let funct = word & 0x3f;
    let rt = (word >> 16) & 0x1f;
    match op {
        0x00 => {
            matches!(funct, 0x0a | 0x0b | 0x0f | 0x14..=0x17 | 0x1c..=0x1f | 0x28 | 0x29 | 0x2c..=0x3f)
        }
        0x01 => !matches!(rt, 0x00 | 0x01 | 0x10 | 0x11),
        0x11
        | 0x14..=0x1f
        | 0x27
        | 0x2c
        | 0x2d
        | 0x2f
        | 0x31
        | 0x33
        | 0x36
        | 0x37
        | 0x39
        | 0x3e
        | 0x3f => true,
        _ => false,
    }
}

/// One operand and the column it starts at.
#[derive(Clone, Copy)]
struct Operand<'a> {
    text: &'a str,
    column: usize,
}

fn error(column: usize, message: impl Into<String>) -> AsmError {
    AsmError { column, message: message.into() }
}

fn gpr(o: Operand) -> Result<u32, AsmError> {
    let name = o.text.strip_prefix('$').unwrap_or(o.text).to_ascii_lowercase();
    if let Some(k) = GPR_NAMES.iter().position(|&n| n == name) {
        return Ok(k as u32);
    }
    if name == "s8" {
        return Ok(30);
    }
    let digits = name.strip_prefix('r').unwrap_or(&name);
    match digits.parse::<u32>() {
        Ok(n) if n < 32 => Ok(n),
        _ => Err(error(o.column, format!("{:?} is not a register", o.text))),
    }
}

/// A numbered register with a prefix: `$f12`/`f12`, `vf1`, `$fcr31`/`fcr31`.
fn numbered(o: Operand, prefixes: &[&str], what: &str) -> Result<u32, AsmError> {
    let text = o.text.strip_prefix('$').unwrap_or(o.text).to_ascii_lowercase();
    for p in prefixes {
        if let Some(n) = text.strip_prefix(p).and_then(|d| d.parse::<u32>().ok()) {
            if n < 32 {
                return Ok(n);
            }
        }
    }
    Err(error(o.column, format!("{:?} is not {what}", o.text)))
}

fn cop0(o: Operand) -> Result<u32, AsmError> {
    if let Some(k) = COP0_NAMES.iter().position(|n| n.eq_ignore_ascii_case(o.text)) {
        return Ok(k as u32);
    }
    match o.text.strip_prefix('$').unwrap_or(o.text).parse::<u32>() {
        Ok(n) if n < 32 => Ok(n),
        _ => Err(error(o.column, format!("{:?} is not a COP0 register", o.text))),
    }
}

/// A number: decimal, or hex with `0x` or `$`, with an optional sign.
fn number(o: Operand) -> Result<i64, AsmError> {
    let text = o.text.trim();
    let (negative, body) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text.strip_prefix('+').unwrap_or(text)),
    };
    let lower = body.to_ascii_lowercase();
    let parsed = if let Some(hex) = lower.strip_prefix("0x").or_else(|| lower.strip_prefix('$')) {
        if hex.len() > 8 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(error(
                o.column,
                format!("{:?} has {} hex digits; at most 8", o.text, hex.len()),
            ));
        }
        i64::from_str_radix(hex, 16)
    } else {
        lower.parse::<i64>()
    };
    let value = parsed.map_err(|_| error(o.column, format!("{:?} is not a number", o.text)))?;
    Ok(if negative { -value } else { value })
}

/// A 16-bit immediate: -32768 to 65535, or a negative one spelled as its
/// sign-extended 32-bit value ($FFFFFFF0).
fn imm16(o: Operand) -> Result<u32, AsmError> {
    let v = number(o)?;
    if (-0x8000..=0xffff).contains(&v) || (0xffff_8000..=0xffff_ffff).contains(&v) {
        Ok(v as u32 & IMM)
    } else {
        Err(error(o.column, format!("{} does not fit in 16 bits", o.text)))
    }
}

fn shift(o: Operand) -> Result<u32, AsmError> {
    match number(o)? {
        v @ 0..=31 => Ok(v as u32),
        _ => Err(error(o.column, format!("a shift is 0 to 31, not {}", o.text))),
    }
}

fn address(o: Operand) -> Result<u32, AsmError> {
    let v = number(o)?;
    u32::try_from(v).map_err(|_| error(o.column, format!("{} is not a 32-bit address", o.text)))
}

/// `offset(base)` or `(base)`: the base register and the 16-bit offset.
fn memory(o: Operand) -> Result<(u32, u32), AsmError> {
    let (offset, rest) = o
        .text
        .split_once('(')
        .ok_or_else(|| error(o.column, format!("{:?} is not offset(base)", o.text)))?;
    let base = rest
        .strip_suffix(')')
        .ok_or_else(|| error(o.column, format!("{:?} is missing its )", o.text)))?;
    let base_column = o.column + offset.len() + 1;
    let base = gpr(Operand { text: base.trim(), column: base_column })?;
    let offset = offset.trim();
    let offset =
        if offset.is_empty() { 0 } else { imm16(Operand { text: offset, column: o.column })? };
    Ok((base, offset))
}

/// A branch's 16-bit offset to an absolute target, from the delay slot.
fn branch(o: Operand, pc: u32) -> Result<u32, AsmError> {
    let target = address(o)?;
    let delta = i64::from(target) - i64::from(pc.wrapping_add(4));
    if delta % 4 != 0 {
        return Err(error(o.column, format!("branch target {} is not word-aligned", o.text)));
    }
    if !(-0x2_0000..0x2_0000).contains(&delta) {
        return Err(error(
            o.column,
            format!("branch target {} is out of range (±128 KiB)", o.text),
        ));
    }
    Ok((delta >> 2) as u32 & IMM)
}

/// A jump's 26-bit target, which must be in the delay slot's 256 MiB region.
fn jump(o: Operand, pc: u32) -> Result<u32, AsmError> {
    let target = address(o)?;
    if target % 4 != 0 {
        return Err(error(o.column, format!("jump target {} is not word-aligned", o.text)));
    }
    if target & 0xf000_0000 != pc.wrapping_add(4) & 0xf000_0000 {
        return Err(error(
            o.column,
            format!("jump target {} is in another 256 MiB region", o.text),
        ));
    }
    Ok(target >> 2 & TARGET)
}

/// The operands filled into a layout.
fn encode(base: u32, ops: Ops, a: &[Operand], pc: u32) -> Result<u32, AsmError> {
    let (rs, rt, rd, sa) = (|r: u32| r << 21, |r: u32| r << 16, |r: u32| r << 11, |r: u32| r << 6);
    let fpr = |o: Operand| numbered(o, &["f"], "an FPU register");
    Ok(base
        | match ops {
            Ops::None => 0,
            Ops::RdRsRt => rd(gpr(a[0])?) | rs(gpr(a[1])?) | rt(gpr(a[2])?),
            Ops::RdRtRs => rd(gpr(a[0])?) | rt(gpr(a[1])?) | rs(gpr(a[2])?),
            Ops::RdRtSa => rd(gpr(a[0])?) | rt(gpr(a[1])?) | sa(shift(a[2])?),
            Ops::RdRt => rd(gpr(a[0])?) | rt(gpr(a[1])?),
            Ops::RdRs => rd(gpr(a[0])?) | rs(gpr(a[1])?),
            Ops::Rd => rd(gpr(a[0])?),
            Ops::Rs => rs(gpr(a[0])?),
            Ops::RsRt => rs(gpr(a[0])?) | rt(gpr(a[1])?),
            Ops::RtRsSimm | Ops::RtRsUimm => rt(gpr(a[0])?) | rs(gpr(a[1])?) | imm16(a[2])?,
            Ops::RtUimm => rt(gpr(a[0])?) | imm16(a[1])?,
            Ops::RsSimm => rs(gpr(a[0])?) | imm16(a[1])?,
            Ops::Memory | Ops::FpuMemory | Ops::VuMemory => {
                let reg = match ops {
                    Ops::Memory => gpr(a[0])?,
                    Ops::FpuMemory => fpr(a[0])?,
                    _ => numbered(a[0], &["vf"], "a VU0 float register")?,
                };
                let (base, offset) = memory(a[1])?;
                rt(reg) | rs(base) | offset
            }
            Ops::Branch2 => rs(gpr(a[0])?) | rt(gpr(a[1])?) | branch(a[2], pc)?,
            Ops::Branch1 => rs(gpr(a[0])?) | branch(a[1], pc)?,
            Ops::Jump if base >> 26 <= 3 => jump(a[0], pc)?,
            Ops::Jump => branch(a[0], pc)?,
            Ops::Cop0Move => rt(gpr(a[0])?) | rd(cop0(a[1])?),
            Ops::Cop1Move => rt(gpr(a[0])?) | rd(fpr(a[1])?),
            Ops::Cop1Control => {
                rt(gpr(a[0])?) | rd(numbered(a[1], &["fcr", ""], "an FPU control register")?)
            }
            Ops::FdFsFt => sa(fpr(a[0])?) | rd(fpr(a[1])?) | rt(fpr(a[2])?),
            Ops::FdFs => sa(fpr(a[0])?) | rd(fpr(a[1])?),
            Ops::FdFt => sa(fpr(a[0])?) | rt(fpr(a[1])?),
            Ops::FsFt => rd(fpr(a[0])?) | rt(fpr(a[1])?),
        })
}

/// A pseudo-instruction as the instruction it stands for (Code Designer's
/// expansions), or `None` when the mnemonic is not one.
fn expand<'a>(
    mnemonic: &str,
    ops: &[Operand<'a>],
    whole: usize,
) -> Result<Option<(&'static str, Vec<Operand<'a>>)>, AsmError> {
    let zero = Operand { text: "zero", column: 0 };
    let want = |n: usize| -> Result<(), AsmError> {
        if ops.len() == n {
            Ok(())
        } else {
            Err(error(
                whole,
                format!("{mnemonic} takes {n} operand{}", if n == 1 { "" } else { "s" }),
            ))
        }
    };
    Ok(Some(match mnemonic {
        "move" => {
            want(2)?;
            ("addu", vec![ops[0], ops[1], zero])
        }
        "not" => {
            want(2)?;
            ("nor", vec![ops[0], ops[1], zero])
        }
        "neg" => {
            want(2)?;
            ("sub", vec![ops[0], zero, ops[1]])
        }
        "negu" => {
            want(2)?;
            ("subu", vec![ops[0], zero, ops[1]])
        }
        "beqz" => {
            want(2)?;
            ("beq", vec![ops[0], zero, ops[1]])
        }
        "bnez" => {
            want(2)?;
            ("bne", vec![ops[0], zero, ops[1]])
        }
        "beqzl" => {
            want(2)?;
            ("beql", vec![ops[0], zero, ops[1]])
        }
        "bnezl" => {
            want(2)?;
            ("bnel", vec![ops[0], zero, ops[1]])
        }
        "b" => {
            want(1)?;
            ("beq", vec![zero, zero, ops[0]])
        }
        "bal" => {
            want(1)?;
            ("bgezal", vec![zero, ops[0]])
        }
        "li" => {
            want(2)?;
            let v = number(ops[1])?;
            if (-0x8000..=0x7fff).contains(&v) {
                ("addiu", vec![ops[0], zero, ops[1]])
            } else if (0..=0xffff).contains(&v) {
                ("ori", vec![ops[0], zero, ops[1]])
            } else {
                return Err(error(
                    ops[1].column,
                    format!("li {} does not fit in 16 bits; use lui and ori", ops[1].text),
                ));
            }
        }
        _ => return Ok(None),
    }))
}

/// Splits a line into its mnemonic and operands, with their columns, leaving
/// out comments (`//`, `;`, `#`).
fn split(line: &str) -> (Operand<'_>, Vec<Operand<'_>>) {
    let end = ["//", ";", "#"].iter().filter_map(|c| line.find(c)).min().unwrap_or(line.len());
    let code = &line[..end];
    let start = code.len() - code.trim_start().len();
    let rest = &code[start..];
    let name_len = rest.find(char::is_whitespace).unwrap_or(rest.len());
    let mnemonic = Operand { text: &rest[..name_len], column: start + 1 };
    let mut operands = Vec::new();
    let mut at = start + name_len;
    for part in code[at..].split(',') {
        let lead = part.len() - part.trim_start().len();
        let text = part.trim();
        if !text.is_empty() || !operands.is_empty() || code[at..].contains(',') {
            operands.push(Operand { text, column: at + lead + 1 });
        }
        at += part.len() + 1;
    }
    (mnemonic, operands)
}

/// Assembles one line for the EE at `pc` (branch and jump operands are
/// absolute targets).
pub fn assemble(line: &str, pc: u32) -> Result<u32, AsmError> {
    assemble_for(line, pc, Cpu::R5900)
}

/// Assembles one line for a CPU at `pc`.
pub fn assemble_for(line: &str, pc: u32, cpu: Cpu) -> Result<u32, AsmError> {
    let (name, operands) = split(line);
    if name.text.is_empty() {
        return Err(error(0, "there is no instruction"));
    }
    if let Some(empty) = operands.iter().find(|o| o.text.is_empty()) {
        return Err(error(empty.column, "an operand is missing"));
    }
    let mnemonic = name.text.to_ascii_lowercase();
    let word = match mnemonic.as_str() {
        "nop" if operands.is_empty() => 0,
        "sync.p" if operands.is_empty() => 0x0000_040f,
        "jalr" if operands.len() == 1 => {
            let base =
                table()["jalr"].iter().find(|f| f.1 == Ops::Rs).map_or(0x09 | 31 << 11, |f| f.0);
            encode(base, Ops::Rs, &operands, pc)?
        }
        _ => match expand(&mnemonic, &operands, name.column)? {
            Some((real, ops)) => instruction(real, &ops, pc, name.column)?,
            None => instruction(&mnemonic, &operands, pc, name.column)?,
        },
    };
    if cpu == Cpu::R3000 && r3000_lacks(word) {
        return Err(error(name.column, format!("the R3000A (IOP) has no {mnemonic}")));
    }
    Ok(word)
}

/// A real instruction: the first of its layouts taking this many operands.
fn instruction(
    mnemonic: &str,
    operands: &[Operand],
    pc: u32,
    column: usize,
) -> Result<u32, AsmError> {
    let forms = table()
        .get(mnemonic)
        .ok_or_else(|| error(column, format!("{mnemonic:?} is not an instruction")))?;
    let mut last = None;
    for &(base, ops) in forms {
        if arity(ops) != operands.len() {
            continue;
        }
        match encode(base, ops, operands, pc) {
            Ok(word) => return Ok(word),
            Err(e) => last = Some(e),
        }
    }
    Err(last.unwrap_or_else(|| {
        let counts: Vec<String> = forms.iter().map(|&(_, o)| arity(o).to_string()).collect();
        error(
            column,
            format!("{mnemonic} takes {} operands, not {}", counts.join(" or "), operands.len()),
        )
    }))
}

/// A line of source assembled: its 1-based line number, address, and word
/// or error.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceLine {
    /// 1-based, in the source given.
    pub line: u32,
    /// Where its word goes.
    pub address: u32,
    /// The word, or why the line did not assemble.
    pub word: Result<u32, AsmError>,
}

/// The source without a line's comment, trimmed.
fn code(line: &str) -> &str {
    let end = ["//", ";", "#"].iter().filter_map(|c| line.find(c)).min().unwrap_or(line.len());
    line[..end].trim()
}

/// A label definition: `name:` (or `:name:`) alone on its line.
fn label(code: &str) -> Option<&str> {
    let name = code.strip_suffix(':')?.trim_start_matches(':');
    let valid = !name.is_empty()
        && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.'))
        && !name.starts_with(|c: char| c.is_ascii_digit());
    valid.then_some(name)
}

/// Assembles source from `start`, one instruction a line, 4 bytes apart.
/// Labels are Code Designer's: `name:` alone on a line names the address the
/// next instruction gets, and `:name` in an operand is replaced by its address
/// (or by one of `symbols`). Blank and comment lines are skipped; a line in
/// error keeps its place, so the addresses after it stay right.
pub fn assemble_source(
    source: &str,
    start: u32,
    cpu: Cpu,
    symbols: &HashMap<String, u32>,
) -> Vec<SourceLine> {
    let lines: Vec<&str> = source.lines().collect();
    // First pass: where each label is.
    let mut labels = symbols.clone();
    let mut at = start;
    for line in &lines {
        let code = code(line);
        if let Some(name) = label(code) {
            labels.insert(name.to_owned(), at);
        } else if !code.is_empty() {
            at = at.wrapping_add(4);
        }
    }
    // Second pass: the instructions, with `:name` operands replaced by addresses.
    let mut out = Vec::new();
    let mut at = start;
    for (k, line) in lines.iter().enumerate() {
        let code = code(line);
        if code.is_empty() || label(code).is_some() {
            continue;
        }
        let mut text = (*line).to_owned();
        let mut missing = None;
        for (pos, _) in line.match_indices(':').rev() {
            let name: String = line[pos + 1..]
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.'))
                .collect();
            if name.is_empty() {
                continue;
            }
            match labels.get(&name) {
                Some(&address) => {
                    text.replace_range(pos..pos + 1 + name.len(), &format!("{address:#010x}"));
                }
                None => missing = Some((pos + 1, name)),
            }
        }
        let word = match missing {
            Some((column, name)) => Err(error(column, format!("no label named {name}"))),
            None => assemble_for(&text, at, cpu),
        };
        out.push(SourceLine { line: k as u32 + 1, address: at, word });
        at = at.wrapping_add(4);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disassemble;

    #[test]
    fn source_lines_labels_and_errors() {
        let source = "loop:\n  addiu t0, t0, -1   // count down\n  bne t0, zero, :loop\n  nop\n\n  jal :helper\n  frob\n";
        let symbols = HashMap::from([("helper".to_owned(), 0x0010_0400)]);
        let lines = assemble_source(source, 0x0010_0000, Cpu::R5900, &symbols);
        let words: Vec<_> = lines.iter().map(|l| l.word.clone().unwrap_or(0)).collect();
        assert_eq!(words, [0x2508_ffff, 0x1500_fffe, 0, 0x0c04_0100, 0]);
        assert_eq!((lines[1].line, lines[1].address), (3, 0x0010_0004));
        let bad = lines[4].word.clone().unwrap_err();
        assert_eq!((lines[4].line, bad.column), (7, 3));
        let missing = assemble_source("j :nowhere", 0, Cpu::R5900, &HashMap::new());
        assert_eq!(missing[0].word.clone().unwrap_err().message, "no label named nowhere");
    }

    #[test]
    fn code_designer_syntax() {
        let pc = 0x0010_0000;
        assert_eq!(assemble("addiu $v0, $zero, 9999", pc), Ok(0x2402_270f));
        assert_eq!(assemble("sw $v0, 0($a0)", pc), Ok(0xac82_0000));
        assert_eq!(assemble("lw $t0, $0010($sp)", pc), Ok(0x8fa8_0010));
        assert_eq!(assemble("lw t0, (sp)", pc), Ok(0x8fa8_0000));
        assert_eq!(assemble("addiu $sp, $sp, $FFFFFFF0", pc), Ok(0x27bd_fff0));
        assert_eq!(assemble("addiu r29, $29, -16  // a frame", pc), Ok(0x27bd_fff0));
        assert_eq!(assemble("lwc1 $f12, 16($sp)", pc), Ok(0xc7ac_0010));
        assert_eq!(assemble("mfc0 $t0, Status", pc), Ok(0x4008_6000));
        assert_eq!(assemble("ctc1 $t0, fcr31", pc), Ok(0x44c8_f800));
        assert_eq!(assemble("jal 0x00100400", pc), Ok(0x0c04_0100));
        assert_eq!(assemble("bne v0, zero, 0x000ffffc", pc), Ok(0x1440_fffe));
    }

    #[test]
    fn pseudo_instructions_expand_as_code_designer_does() {
        let pc = 0x0010_0000;
        assert_eq!(assemble("nop", pc), Ok(0));
        assert_eq!(assemble("move v0, a0", pc), Ok(0x0080_1021));
        assert_eq!(assemble("not v0, a0", pc), Ok(0x0080_1027));
        assert_eq!(assemble("negu v0, a0", pc), Ok(0x0004_1023));
        assert_eq!(assemble("b 0x00100010", pc), Ok(0x1000_0003));
        assert_eq!(assemble("bal 0x00100010", pc), Ok(0x0411_0003));
        assert_eq!(assemble("beqz t0, 0x00100008", pc), Ok(0x1100_0001));
        assert_eq!(assemble("li v0, 5", pc), Ok(0x2402_0005));
        assert_eq!(assemble("li v0, 0xffff", pc), Ok(0x3402_ffff));
        assert_eq!(assemble("jalr t9", pc), Ok(0x0320_f809));
        assert_eq!(assemble("jalr v0, t9", pc), Ok(0x0320_1009));
        assert_eq!(assemble("sync.p", pc), Ok(0x0000_040f));
    }

    #[test]
    fn errors_say_what_and_where() {
        let err = |line: &str| assemble(line, 0x0010_0000).unwrap_err();
        assert_eq!(err("frob t0").message, "\"frob\" is not an instruction");
        assert_eq!(err("addiu t0, t0, 70000").column, 15);
        assert!(err("addiu t0, t0, 70000").message.contains("16 bits"));
        assert!(err("addu t0, t9x, t1").message.contains("not a register"));
        assert!(err("addu t0, t1").message.contains("takes 3 operands"));
        assert!(err("beq t0, t1, 0x00200000").message.contains("out of range"));
        assert!(err("j 0x10000000").message.contains("256 MiB"));
        assert!(err("lw t0, 0x123456789(sp)").message.contains("at most 8"));
        assert!(err("li v0, 0x12345").message.contains("lui and ori"));
        assert_eq!(err("").column, 0);
        assert!(
            assemble_for("paddw v0, a0, a1", 0, Cpu::R3000).unwrap_err().message.contains("R3000A")
        );
        assert!(assemble_for("addu v0, a0, a1", 0, Cpu::R3000).is_ok());
    }

    /// A small xorshift, so the round trip covers many operand values
    /// without a dependency.
    fn random(state: &mut u64) -> u32 {
        *state ^= *state << 13;
        *state ^= *state >> 7;
        *state ^= *state << 17;
        *state as u32
    }

    #[test]
    fn everything_the_disassembler_writes_assembles_back() {
        let pc = 0x0010_0000;
        let mut state = 0x1234_5678_9abc_def0;
        let mut checked = 0;
        for (&name, forms) in table() {
            for &(base, ops) in forms {
                for _ in 0..64 {
                    let word = base | (random(&mut state) & fields(ops, base));
                    // Only words that decode as this form (some field values
                    // pick another one, as jalr's rd does).
                    if disasm::decode(Instruction(word)) != Some((name, ops)) || word == 0 {
                        continue;
                    }
                    let text = disassemble(Instruction(word), pc);
                    assert_eq!(assemble(&text, pc), Ok(word), "{text:?} ({word:#010x})");
                    checked += 1;
                }
            }
        }
        assert!(checked > 10_000, "only {checked} words checked");
    }
}
