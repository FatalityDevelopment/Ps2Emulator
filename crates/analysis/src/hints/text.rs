//! One row's hint text, worded as Code Designer's analyzer words it, from
//! the registers before the row ran and the CPU after it.

use ps2_ee::Ee;
use ps2_ee::disasm::GPR_NAMES;

use super::names;
use super::sim::{CC, Effects, HI, Known, LO, Outcome, SA};
use crate::usage::{Flow, branch_target, jump_target};

/// The registers a hint reads from before its row runs.
pub(super) struct Regs {
    pub(super) gpr: [u128; 32],
    pub(super) fpr: [u32; 32],
}

impl Regs {
    pub(super) fn of(ee: &Ee) -> Self {
        let fpu = ee.fpu();
        Self { gpr: std::array::from_fn(|n| ee.gpr(n)), fpr: std::array::from_fn(|n| fpu.reg(n)) }
    }

    fn word(&self, reg: u32) -> u32 {
        self.gpr[reg as usize] as u32
    }

    fn dword(&self, reg: u32) -> u64 {
        self.gpr[reg as usize] as u64
    }
}

/// A row's hint: what it does, and what the registers it was simulated
/// with say about which way a branch goes (shown only when they are real).
#[derive(Default)]
pub(super) struct Text {
    pub(super) text: String,
    pub(super) state: &'static str,
}

impl From<String> for Text {
    fn from(text: String) -> Self {
        Self { text, state: "" }
    }
}

/// What a row knows going in and what came out of running it.
pub(super) struct Row<'a> {
    pub(super) word: u32,
    pub(super) pc: u32,
    pub(super) effects: &'a Effects,
    /// Registers and knowledge before the row ran.
    pub(super) before: &'a Regs,
    pub(super) known: Known,
    /// The CPU after it ran, and how it went.
    pub(super) after: &'a Ee,
    pub(super) outcome: Outcome,
}

fn reg(r: u32) -> &'static str {
    GPR_NAMES[r as usize & 31]
}

fn hex8(value: u64) -> String {
    format!("0x{:08X}", value as u32)
}

fn hex16(value: u64) -> String {
    format!("0x{value:016X}")
}

/// IEEE single `bits` as hints print them: `1.5f (0x3FC00000)`.
pub(super) fn float_hint(bits: u32) -> String {
    let value = f32::from_bits(bits);
    let text = if value.is_finite() { format!("{}f", fixed(value)) } else { short_float(value) };
    format!("{text} (0x{bits:08X})")
}

/// `value` to at most 7 decimals, as .NET formats a float with
/// `0.0######`: rounded to 7 significant digits first, then to the
/// decimals, at least one of them shown (`100.0`, `0.0000091`,
/// `340282300000000000000000000000000000000.0`, `-0.0`).
fn fixed(value: f32) -> String {
    const DECIMALS: usize = 7;
    let scientific = format!("{:.6e}", value.abs());
    let (mantissa, exponent) = scientific.split_once('e').unwrap_or(("0", "0"));
    let exponent: i32 = exponent.parse().unwrap_or(0);
    let digits: Vec<u8> = mantissa.bytes().filter(u8::is_ascii_digit).map(|b| b - b'0').collect();
    // The digits are 0.d1d2…d7 times 10^point.
    let point = exponent + 1;
    let (mut whole, mut fraction): (Vec<u8>, Vec<u8>) = if point <= 0 {
        (vec![0], std::iter::repeat_n(0, point.unsigned_abs() as usize).chain(digits).collect())
    } else if point as usize >= digits.len() {
        let zeros = point as usize - digits.len();
        (digits.into_iter().chain(std::iter::repeat_n(0, zeros)).collect(), Vec::new())
    } else {
        let (whole, fraction) = digits.split_at(point as usize);
        (whole.to_vec(), fraction.to_vec())
    };
    if fraction.len() > DECIMALS {
        let up = fraction[DECIMALS] >= 5;
        fraction.truncate(DECIMALS);
        if up {
            let carry = fraction.iter_mut().rev().chain(whole.iter_mut().rev()).all(|digit| {
                *digit = (*digit + 1) % 10;
                *digit == 0
            });
            if carry {
                whole.insert(0, 1);
            }
        }
    }
    while fraction.len() > 1 && fraction.last() == Some(&0) {
        fraction.pop();
    }
    if fraction.is_empty() {
        fraction.push(0);
    }
    let sign = if value.is_sign_negative() { "-" } else { "" };
    let text = |part: &[u8]| part.iter().map(|d| char::from(b'0' + d)).collect::<String>();
    format!("{sign}{}.{}", text(&whole), text(&fraction))
}

/// A float in the shortest form that reads back as it (`1.5`, `1E+20`,
/// `1E-05`, `NaN`, `∞`), as .NET prints one.
fn short_float(value: f32) -> String {
    if value.is_nan() {
        return "NaN".to_owned();
    }
    if value.is_infinite() {
        return if value < 0.0 { "-∞" } else { "∞" }.to_owned();
    }
    if value == 0.0 {
        return if value.is_sign_negative() { "-0" } else { "0" }.to_owned();
    }
    let scientific = format!("{value:e}");
    let (mantissa, exponent) = scientific.split_once('e').unwrap_or((&scientific, "0"));
    let exponent: i32 = exponent.parse().unwrap_or(0);
    if (-5..15).contains(&exponent) {
        format!("{value}")
    } else {
        let sign = if exponent < 0 { '-' } else { '+' };
        format!("{mantissa}E{sign}{:02}", exponent.abs())
    }
}

impl Row<'_> {
    fn rs(&self) -> u32 {
        (self.word >> 21) & 0x1f
    }

    fn rt(&self) -> u32 {
        (self.word >> 16) & 0x1f
    }

    fn rd(&self) -> u32 {
        (self.word >> 11) & 0x1f
    }

    fn imm(&self) -> i32 {
        i32::from(self.word as u16 as i16)
    }

    /// `rd` after the row, 32 or 64 bits wide, when the row produced it.
    fn result(&self, dest: u32, wide: bool) -> String {
        if !self.outcome.produced || dest == 0 {
            return String::new();
        }
        let value = self.after.gpr(dest as usize) as u64;
        let value = if wide { hex16(value) } else { hex8(value) };
        format!("{} = {value}", reg(dest))
    }

    /// `base + offset`: the address when the base is known.
    fn address(&self) -> Option<u32> {
        let base = self.rs();
        self.known.gpr(base).then(|| self.before.word(base).wrapping_add(self.imm() as u32))
    }

    /// The memory operand: `0x00301234`, or `a0 + 0x0010` without a known base.
    fn reference(&self) -> String {
        match self.address() {
            Some(address) => format!("0x{address:08X}"),
            None => {
                let offset = self.imm();
                let sign = if offset < 0 { '-' } else { '+' };
                format!("{} {sign} 0x{:04X}", reg(self.rs()), offset.unsigned_abs())
            }
        }
    }

    fn load(&self, size: u32) -> String {
        let mut text = format!("{} ← [{}]", reg(self.rt()), self.reference());
        if size > 0 && self.outcome.produced {
            let value = self.after.gpr(self.rt() as usize) as u64;
            text += " = ";
            text += &if size == 8 { hex16(value) } else { hex8(value) };
        }
        text
    }

    fn store(&self) -> String {
        let rt = self.rt();
        let reference = self.reference();
        if self.known.gpr(rt) {
            format!("[{reference}] ← {} = {}", reg(rt), hex8(self.before.dword(rt)))
        } else {
            format!("[{reference}] ← {}", reg(rt))
        }
    }

    /// `→ target`, with which way the branch goes.
    fn branch(&self, loop_hint: bool) -> Text {
        let target = branch_target(self.pc, self.word);
        let state = match (self.outcome.taken, loop_hint && target < self.pc) {
            (true, true) => " [TAKEN] [loop]",
            (true, false) => " [TAKEN]",
            (false, true) => " [NOT TAKEN] [loop]",
            (false, false) => " [NOT TAKEN]",
        };
        Text { text: format!("→ 0x{target:08X}"), state }
    }

    /// A call: `prefix (a0 = … | a1 = … | t0 = …)` with the known
    /// arguments, and the temporaries that are known and not zero.
    fn call(&self, prefix: String) -> String {
        let mut parts = Vec::new();
        for r in 4..=15 {
            let value = self.before.dword(r);
            if self.known.gpr(r) && (r <= 7 || value != 0) {
                parts.push(format!("{} = {}", reg(r), hex8(value)));
            }
        }
        if parts.is_empty() { prefix } else { format!("{prefix} ({})", parts.join(" | ")) }
    }

    fn known_state(&self, state: u8) -> bool {
        self.known.state & state == state
    }

    /// The row's hint.
    pub(super) fn text(&self) -> Text {
        let (rs, rt, rd) = (self.rs(), self.rt(), self.rd());
        let funct = self.word & 0x3f;
        match self.word >> 26 {
            0x00 if self.word == 0 => Text::default(),
            0x00 => self.special(funct).into(),
            0x01 => match rt {
                0x00..=0x03 => self.branch(true),
                0x10..=0x13 => self.branch(false),
                _ => Text::default(),
            },
            0x02 => format!("→ 0x{:08X}", jump_target(self.pc, self.word)).into(),
            0x03 => self.call(format!("→ 0x{:08X}", jump_target(self.pc, self.word))).into(),
            0x04..=0x07 | 0x14..=0x17 => self.branch(true),
            0x08 | 0x0c | 0x0d | 0x0e => self.result(rt, false).into(), // addi, andi, ori, xori
            0x09 => self.addiu().into(),
            0x0a | 0x0b => self.set_less_immediate().into(),
            0x0f => format!("{} = 0x{:08X}", reg(rt), (self.word & 0xffff) << 16).into(),
            0x10 => self.cop0(rs, rd, funct),
            0x11 => self.cop1(rs, rt, rd, funct),
            0x18 | 0x19 => self.result(rt, true).into(), // daddi, daddiu
            0x1c => self.mmi(funct).into(),
            0x20 | 0x24 => self.load(1).into(),
            0x21 | 0x25 => self.load(2).into(),
            0x23 | 0x27 => self.load(4).into(),
            0x37 => self.load(8).into(),
            0x1a | 0x1b | 0x1e | 0x22 | 0x26 => self.load(0).into(),
            0x1f | 0x28..=0x2e | 0x3f => self.store().into(),
            0x31 => self.load_float().into(),
            0x33 => format!("prefetch [{}]", self.reference()).into(),
            0x36 => format!("vf{rt} ← [{}]", self.reference()).into(),
            0x39 => self.store_float().into(),
            0x3e => format!("[{}] ← vf{rt}", self.reference()).into(),
            _ => Text::default(),
        }
    }

    fn special(&self, funct: u32) -> String {
        let (rs, rt, rd) = (self.rs(), self.rt(), self.rd());
        let produced = self.outcome.produced;
        match funct {
            // sll, srl, sra and their variable forms; 32-bit add, sub, logic
            0x00 | 0x02..=0x04 | 0x06 | 0x07 | 0x20..=0x27 => self.result(rd, false),
            // doubleword shifts, add and sub
            0x14 | 0x16 | 0x17 | 0x2c..=0x2f | 0x38 | 0x3a..=0x3c | 0x3e | 0x3f => {
                self.result(rd, true)
            }
            0x08 => {
                if self.known.gpr(rs) {
                    format!("→ {}", hex8(self.before.dword(rs)))
                } else if rs == 31 {
                    "return".to_owned()
                } else {
                    format!("→ {}", reg(rs))
                }
            }
            0x09 => {
                let prefix = if self.known.gpr(rs) {
                    format!("→ {}", hex8(self.before.dword(rs)))
                } else {
                    format!("→ {}", reg(rs))
                };
                self.call(prefix)
            }
            0x0a | 0x0b if produced => {
                let zero = self.before.dword(rt) == 0;
                if zero == (funct == 0x0a) {
                    format!("{} ← {}={}  [MOVED]", reg(rd), reg(rs), hex8(self.before.dword(rs)))
                } else if zero {
                    format!("skip  ({} = 0)", reg(rt))
                } else {
                    format!("skip  ({} ≠ 0)", reg(rt))
                }
            }
            0x0c => self.syscall(),
            0x0d => "Breakpoint exception - for debugging purposes".to_owned(),
            0x10 if self.known_state(HI) => {
                format!("{} = HI={}", reg(rd), hex8(self.after.hi() as u64))
            }
            0x12 if self.known_state(LO) => {
                format!("{} = LO={}", reg(rd), hex8(self.after.lo() as u64))
            }
            0x11 | 0x13 if self.known.gpr(rs) => {
                let which = if funct == 0x11 { "HI" } else { "LO" };
                format!("{which} = {}={}", reg(rs), hex8(self.before.dword(rs)))
            }
            0x18 | 0x19 if produced => {
                format!("HI={}, LO={}", hex8(self.after.hi() as u64), hex8(self.after.lo() as u64))
            }
            0x1a | 0x1b if produced => {
                if self.before.word(rt) == 0 {
                    "LO=?, HI=?  (div by 0)".to_owned()
                } else {
                    format!(
                        "LO={}, HI={}",
                        hex8(self.after.lo() as u64),
                        hex8(self.after.hi() as u64)
                    )
                }
            }
            0x28 if self.known_state(SA) => format!("{} = SA=0x{:X}", reg(rd), self.after.sa()),
            0x29 if self.known.gpr(rs) => {
                format!("SA = {}={}", reg(rs), hex8(self.before.dword(rs)))
            }
            0x2a | 0x2b if produced => format!(
                "{} = {}  ({} < {})",
                reg(rd),
                self.after.gpr(rd as usize) as u64,
                reg(rs),
                reg(rt)
            ),
            _ => String::new(),
        }
    }

    fn addiu(&self) -> String {
        let (rs, rt, imm) = (self.rs(), self.rt(), self.imm());
        if rs == 29 && rt == 29 && imm != 0 {
            let value = if self.outcome.produced {
                format!(" → $sp = {}", hex8(self.after.gpr(29) as u64))
            } else {
                String::new()
            };
            let (verb, size) = if imm < 0 { ("allocate", -imm) } else { ("free", imm) };
            return format!("{verb} {size}-byte stack frame{value}");
        }
        self.result(rt, false)
    }

    fn set_less_immediate(&self) -> String {
        if !self.outcome.produced {
            return String::new();
        }
        let (rs, rt, imm) = (self.rs(), self.rt(), self.imm());
        let bound = if self.word >> 26 == 0x0a {
            imm.to_string()
        } else {
            format!("0x{:08X}", i64::from(imm) as u64)
        };
        let result = self.after.gpr(rt as usize) as u64;
        format!("{} = {result}  ({} < {bound})", reg(rt), reg(rs))
    }

    fn syscall(&self) -> String {
        let code = (self.word >> 6) & 0xf_ffff;
        if code == 0 && self.known.gpr(3) {
            let v1 = self.before.word(3);
            let number = if (v1 as i32) < 0 { (v1 as i32).unsigned_abs() } else { v1 & 0xff };
            let name = names::syscall(number).map(|n| format!(" ({n})")).unwrap_or_default();
            return format!("syscall $v1=0x{v1:04X}{name} — OS exception");
        }
        let code_part = if code != 0 { format!(" #{code}") } else { String::new() };
        let name = names::syscall(code).map(|n| format!(" ({n})")).unwrap_or_default();
        format!("syscall{code_part}{name} — OS exception")
    }

    fn cop0(&self, rs: u32, rd: u32, funct: u32) -> Text {
        let rt = self.rt();
        match rs {
            0x00 => format!("{} ← COP0[{rd}]={}", reg(rt), names::cop0(rd)).into(),
            0x04 if self.known.gpr(rt) => format!(
                "COP0[{rd}]={} ← {} = {}",
                names::cop0(rd),
                reg(rt),
                hex8(self.before.dword(rt))
            )
            .into(),
            0x04 => format!("COP0[{rd}]={} ← {}", names::cop0(rd), reg(rt)).into(),
            0x08 if rt <= 0x03 => {
                Text { text: format!("→ 0x{:08X}", branch_target(self.pc, self.word)), state: "" }
            }
            0x10 => match funct {
                0x01 => "Read indexed TLB entry into COP0 registers",
                0x02 => "Write indexed TLB entry from COP0 registers",
                0x06 => "Write random TLB entry from COP0 registers",
                0x08 => "Probe TLB for matching entry based on EntryHi",
                0x18 => "Return from exception, restore PC from EPC",
                _ => "",
            }
            .to_owned()
            .into(),
            _ => Text::default(),
        }
    }

    fn cop1(&self, rs: u32, rt: u32, fs: u32, funct: u32) -> Text {
        let fd = (self.word >> 6) & 0x1f;
        let (d, s, t) = (format!("$f{fd}"), format!("$f{fs}"), format!("$f{rt}"));
        // Moves have nothing in their low bits.
        if rs <= 0x07 && self.word & 0x7ff != 0 {
            return Text::default();
        }
        let control = match fs {
            0 => "FCR0 (FIR - FPU Implementation)".to_owned(),
            31 => "FCR31 (FCSR - Control/Status)".to_owned(),
            n => format!("FCR{n}"),
        };
        let text = match rs {
            0x00 => format!("{} = FPR[{s}]", reg(rt)),
            0x02 => format!("{} = FCR[${fs}] => read {control}", reg(rt)),
            0x04 if self.known.gpr(rt) => {
                format!("{s} ← {} = {}", reg(rt), float_hint(self.before.word(rt)))
            }
            0x04 => format!("{s} ← {}", reg(rt)),
            0x06 => format!("FCR[${fs}] = {}[31:0] => write to {control}", reg(rt)),
            0x08 if rt > 0x03 => String::new(),
            0x08 => {
                let mut text = self.branch(false);
                if !self.known_state(CC) {
                    text.state = "";
                }
                return text;
            }
            0x10 => match funct {
                0x00 => format!("{d} = {s} + {t}"),
                0x01 => format!("{d} = {s} - {t}"),
                0x02 => format!("{d} = {s} * {t}"),
                0x03 => format!("{d} = {s} / {t}"),
                0x04 => format!("{d} = sqrt({t})"),
                0x05 => format!("{d} = abs({s})"),
                0x06 => format!("{d} = {s}"),
                0x07 => format!("{d} = -{s}"),
                0x16 => format!("{d} = {s} / sqrt(|{t}|)"),
                0x18 => format!("ACC = {s} + {t}"),
                0x19 => format!("ACC = {s} - {t}"),
                0x1a => format!("ACC = {s} * {t}"),
                0x1c => format!("{d} = ACC + {s} * {t}"),
                0x1d => format!("{d} = ACC - {s} * {t}"),
                0x1e => format!("ACC = ACC + {s} * {t}"),
                0x1f => format!("ACC = ACC - {s} * {t}"),
                0x24 => format!("{d} = (int){s}"),
                0x28 => format!("{d} = max({s}, {t})"),
                0x29 => format!("{d} = min({s}, {t})"),
                0x30 => "CC = false".to_owned(),
                0x32 => format!("CC = ({s} == {t})"),
                0x34 => format!("CC = ({s} < {t})"),
                0x36 => format!("CC = ({s} <= {t})"),
                _ => String::new(),
            },
            0x14 if funct == 0x20 => format!("{d} = (float){s}"),
            _ => String::new(),
        };
        text.into()
    }

    fn load_float(&self) -> String {
        let rt = self.rt();
        let mut text = format!("$f{rt} ← [{}]", self.reference());
        if self.outcome.produced {
            text += " = ";
            text += &float_hint(self.after.fpu().reg(rt as usize));
        }
        text
    }

    fn store_float(&self) -> String {
        let rt = self.rt();
        let reference = self.reference();
        if self.known.fpr & (1 << rt) != 0 {
            let bits = self.before.fpr[rt as usize];
            format!("[{reference}] ← $f{rt} = 0x{bits:08X} ({})", short_float(f32::from_bits(bits)))
        } else {
            format!("[{reference}] ← $f{rt}")
        }
    }

    /// The parallel (MMI) operations: the 128-bit result when it is known.
    fn mmi(&self, funct: u32) -> String {
        let rd = self.rd();
        let writes_rd = self.effects.gpr.writes & (1 << rd) != 0;
        let hilo_only = matches!(funct, 0x00 | 0x01 | 0x18..=0x1b | 0x20 | 0x21);
        if !self.outcome.produced || !writes_rd || hilo_only {
            return String::new();
        }
        let value = self.after.gpr(rd as usize);
        format!("{} = 0x{:016X}_{:016X}", reg(rd), (value >> 64) as u64, value as u64)
    }
}

/// The address a jump, call or branch at `pc` goes to, when the
/// simulation knows it (`jr`/`jalr` only with a known register).
pub(super) fn code_target(word: u32, pc: u32, before: &Regs, known: Known) -> Option<u32> {
    let op = word >> 26;
    if op == 0x00 && matches!(word & 0x3f, 0x08 | 0x09) {
        let rs = (word >> 21) & 0x1f;
        return known.gpr(rs).then(|| before.word(rs));
    }
    crate::usage::static_target(pc, word)
}

/// Whether the row is a control-flow instruction (hints of which name a
/// place at every level).
pub(super) fn is_flow(effects: &Effects) -> bool {
    effects.gpr.flow != Flow::None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn floats_print_as_net_does() {
        assert_eq!(float_hint(0x3fc0_0000), "1.5f (0x3FC00000)");
        assert_eq!(float_hint(0x42c8_0000), "100.0f (0x42C80000)");
        assert_eq!(float_hint(0x3dcc_cccd), "0.1f (0x3DCCCCCD)");
        assert_eq!(float_hint(0x8000_0000), "-0.0f (0x80000000)");
        assert_eq!(float_hint(0x7f80_0000), "∞ (0x7F800000)");
        assert_eq!(float_hint(0x3717_f7d1), "0.0000091f (0x3717F7D1)");
        assert_eq!(float_hint(0x3f31_7180), "0.6931381f (0x3F317180)");
        assert_eq!(float_hint(0xcf00_0000), "-2147484000.0f (0xCF000000)");
        assert_eq!(
            float_hint(0x7f7f_ffff),
            "340282300000000000000000000000000000000.0f (0x7F7FFFFF)"
        );
        assert_eq!(fixed(123.456_79), "123.4568", "7 significant digits");
        assert_eq!(fixed(9.5e-7), "0.000001", "rounding carries");
        assert_eq!(fixed(1e-9), "0.0");
        assert_eq!(short_float(1.5), "1.5");
        assert_eq!(short_float(1e20), "1E+20");
        assert_eq!(short_float(1e-6), "1E-06");
        assert_eq!(short_float(0.25), "0.25");
    }
}
