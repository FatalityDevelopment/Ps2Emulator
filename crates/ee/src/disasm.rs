//! R5900 disassembler for traces and debuggers.
//!
//! Output uses ABI register names and absolute branch targets, e.g.
//! `addiu   sp, sp, -16` or `bne     v0, zero, 0x80001234`.

use crate::Instruction;

/// GPR ABI names.
pub const GPR_NAMES: [&str; 32] = [
    "zero", "at", "v0", "v1", "a0", "a1", "a2", "a3", "t0", "t1", "t2", "t3", "t4", "t5", "t6",
    "t7", "s0", "s1", "s2", "s3", "s4", "s5", "s6", "s7", "t8", "t9", "k0", "k1", "gp", "sp", "fp",
    "ra",
];

/// COP0 register names.
pub const COP0_NAMES: [&str; 32] = [
    "Index", "Random", "EntryLo0", "EntryLo1", "Context", "PageMask", "Wired", "$7", "BadVAddr",
    "Count", "EntryHi", "Compare", "Status", "Cause", "EPC", "PRId", "Config", "$17", "$18", "$19",
    "$20", "$21", "$22", "BadPAddr", "Debug", "Perf", "$26", "$27", "TagLo", "TagHi", "ErrorEPC",
    "$31",
];

#[rustfmt::skip]
const PRIMARY: [&str; 64] = [
    "", "", "j", "jal", "beq", "bne", "blez", "bgtz",
    "addi", "addiu", "slti", "sltiu", "andi", "ori", "xori", "lui",
    "", "", "", "", "beql", "bnel", "blezl", "bgtzl",
    "daddi", "daddiu", "ldl", "ldr", "", "", "lq", "sq",
    "lb", "lh", "lwl", "lw", "lbu", "lhu", "lwr", "lwu",
    "sb", "sh", "swl", "sw", "sdl", "sdr", "swr", "cache",
    "", "lwc1", "", "pref", "", "", "lqc2", "ld",
    "", "swc1", "", "", "", "", "sqc2", "sd",
];

#[rustfmt::skip]
const SPECIAL: [&str; 64] = [
    "sll", "", "srl", "sra", "sllv", "", "srlv", "srav",
    "jr", "jalr", "movz", "movn", "syscall", "break", "", "sync",
    "mfhi", "mthi", "mflo", "mtlo", "dsllv", "", "dsrlv", "dsrav",
    "mult", "multu", "div", "divu", "", "", "", "",
    "add", "addu", "sub", "subu", "and", "or", "xor", "nor",
    "mfsa", "mtsa", "slt", "sltu", "dadd", "daddu", "dsub", "dsubu",
    "tge", "tgeu", "tlt", "tltu", "teq", "", "tne", "",
    "dsll", "", "dsrl", "dsra", "dsll32", "", "dsrl32", "dsra32",
];

#[rustfmt::skip]
const REGIMM: [&str; 32] = [
    "bltz", "bgez", "bltzl", "bgezl", "", "", "", "",
    "tgei", "tgeiu", "tlti", "tltiu", "teqi", "", "tnei", "",
    "bltzal", "bgezal", "bltzall", "bgezall", "", "", "", "",
    "mtsab", "mtsah", "", "", "", "", "", "",
];

#[rustfmt::skip]
const MMI0: [&str; 32] = [
    "paddw", "psubw", "pcgtw", "pmaxw", "paddh", "psubh", "pcgth", "pmaxh",
    "paddb", "psubb", "pcgtb", "", "", "", "", "",
    "paddsw", "psubsw", "pextlw", "ppacw", "paddsh", "psubsh", "pextlh", "ppach",
    "paddsb", "psubsb", "pextlb", "ppacb", "", "", "pext5", "ppac5",
];

#[rustfmt::skip]
const MMI1: [&str; 32] = [
    "", "pabsw", "pceqw", "pminw", "padsbh", "pabsh", "pceqh", "pminh",
    "", "", "pceqb", "", "", "", "", "",
    "padduw", "psubuw", "pextuw", "", "padduh", "psubuh", "pextuh", "",
    "paddub", "psubub", "pextub", "qfsrv", "", "", "", "",
];

#[rustfmt::skip]
const MMI2: [&str; 32] = [
    "pmaddw", "", "psllvw", "psrlvw", "pmsubw", "", "", "",
    "pmfhi", "pmflo", "pinth", "", "pmultw", "pdivw", "pcpyld", "",
    "pmaddh", "phmadh", "pand", "pxor", "pmsubh", "phmsbh", "", "",
    "", "", "pexeh", "prevh", "pmulth", "pdivbw", "pexew", "prot3w",
];

#[rustfmt::skip]
const MMI3: [&str; 32] = [
    "pmadduw", "", "", "psravw", "", "", "", "",
    "pmthi", "pmtlo", "pinteh", "", "pmultuw", "pdivuw", "pcpyud", "",
    "", "", "por", "pnor", "", "", "", "",
    "", "", "pexch", "pcpyh", "", "", "pexcw", "",
];

#[rustfmt::skip]
const FPU_S: [&str; 64] = [
    "add.s", "sub.s", "mul.s", "div.s", "sqrt.s", "abs.s", "mov.s", "neg.s",
    "", "", "", "", "", "", "", "",
    "", "", "", "", "", "", "rsqrt.s", "",
    "adda.s", "suba.s", "mula.s", "", "madd.s", "msub.s", "madda.s", "msuba.s",
    "", "", "", "", "cvt.w.s", "", "", "",
    "max.s", "min.s", "", "", "", "", "", "",
    "c.f.s", "", "c.eq.s", "", "c.lt.s", "", "c.le.s", "",
    "", "", "", "", "", "", "", "",
];

/// Operand layouts (the assembler encodes the same ones).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Ops {
    None,
    RdRsRt,
    RdRtRs,
    RdRtSa,
    RdRt,
    RdRs,
    Rd,
    Rs,
    RsRt,
    RtRsSimm,
    RtRsUimm,
    RtUimm,
    RsSimm,
    Memory,
    FpuMemory,
    VuMemory,
    Branch2,
    Branch1,
    Jump,
    Cop0Move,
    Cop1Move,
    Cop1Control,
    FdFsFt,
    FdFs,
    FdFt,
    FsFt,
}

/// Disassembles one instruction located at `pc`.
pub fn disassemble(i: Instruction, pc: u32) -> String {
    if i.0 == 0 {
        return "nop".into();
    }
    match decode(i) {
        Some((name, Ops::None)) => name.into(),
        Some((name, ops)) => format!("{name:<7} {}", operands(i, pc, ops)),
        None => format!(".word   {:#010x}", i.0),
    }
}

fn named(table: &'static [&'static str], index: usize, ops: Ops) -> Option<(&'static str, Ops)> {
    table.get(index).filter(|name| !name.is_empty()).map(|&name| (name, ops))
}

/// The mnemonic and operand layout of an instruction, if it is one.
pub(crate) fn decode(i: Instruction) -> Option<(&'static str, Ops)> {
    let op = i.opcode() as usize;
    let ops = match op {
        0x00 => return special(i),
        0x01 => return regimm(i),
        0x10 => return cop0(i),
        0x11 => return cop1(i),
        0x12 => return Some(("cop2", Ops::None)),
        0x1c => return mmi(i),
        0x02 | 0x03 => Ops::Jump,
        0x04 | 0x05 | 0x14 | 0x15 => Ops::Branch2,
        0x06 | 0x07 | 0x16 | 0x17 => Ops::Branch1,
        0x08..=0x0b | 0x18 | 0x19 => Ops::RtRsSimm,
        0x0c..=0x0e => Ops::RtRsUimm,
        0x0f => Ops::RtUimm,
        0x31 | 0x39 => Ops::FpuMemory,
        0x36 | 0x3e => Ops::VuMemory,
        _ => Ops::Memory,
    };
    named(&PRIMARY, op, ops)
}

fn special(i: Instruction) -> Option<(&'static str, Ops)> {
    let funct = i.funct() as usize;
    let ops = match funct {
        0x00..=0x03 | 0x38..=0x3f => Ops::RdRtSa,
        0x04..=0x07 | 0x14..=0x17 => Ops::RdRtRs,
        0x08 | 0x11 | 0x13 | 0x29 => Ops::Rs,
        0x09 if i.rd() == 31 => Ops::Rs,
        0x09 => Ops::RdRs,
        0x0c | 0x0d | 0x0f => Ops::None,
        0x10 | 0x12 | 0x28 => Ops::Rd,
        0x18 | 0x19 if i.rd() != 0 => Ops::RdRsRt,
        0x18..=0x1b | 0x30..=0x36 => Ops::RsRt,
        _ => Ops::RdRsRt,
    };
    named(&SPECIAL, funct, ops)
}

fn regimm(i: Instruction) -> Option<(&'static str, Ops)> {
    let ops = if i.rt() & 0x08 != 0 { Ops::RsSimm } else { Ops::Branch1 };
    named(&REGIMM, i.rt(), ops)
}

fn cop0(i: Instruction) -> Option<(&'static str, Ops)> {
    match i.rs() {
        0x00 => Some(("mfc0", Ops::Cop0Move)),
        0x04 => Some(("mtc0", Ops::Cop0Move)),
        0x08 => named(&["bc0f", "bc0t", "bc0fl", "bc0tl"], i.rt(), Ops::Jump),
        0x10 => match i.funct() {
            0x01 => Some(("tlbr", Ops::None)),
            0x02 => Some(("tlbwi", Ops::None)),
            0x06 => Some(("tlbwr", Ops::None)),
            0x08 => Some(("tlbp", Ops::None)),
            0x18 => Some(("eret", Ops::None)),
            0x38 => Some(("ei", Ops::None)),
            0x39 => Some(("di", Ops::None)),
            _ => None,
        },
        _ => None,
    }
}

fn cop1(i: Instruction) -> Option<(&'static str, Ops)> {
    match i.rs() {
        0x00 => Some(("mfc1", Ops::Cop1Move)),
        0x02 => Some(("cfc1", Ops::Cop1Control)),
        0x04 => Some(("mtc1", Ops::Cop1Move)),
        0x06 => Some(("ctc1", Ops::Cop1Control)),
        0x08 => named(&["bc1f", "bc1t", "bc1fl", "bc1tl"], i.rt(), Ops::Jump),
        0x10 => {
            let ops = match i.funct() {
                0x04 => Ops::FdFt,
                0x05..=0x07 | 0x24 => Ops::FdFs,
                0x18..=0x1a | 0x1e | 0x1f | 0x30..=0x36 => Ops::FsFt,
                _ => Ops::FdFsFt,
            };
            named(&FPU_S, i.funct() as usize, ops)
        }
        0x14 if i.funct() == 0x20 => Some(("cvt.s.w", Ops::FdFs)),
        _ => None,
    }
}

fn mmi(i: Instruction) -> Option<(&'static str, Ops)> {
    let sub = i.sa() as usize;
    match i.funct() {
        0x00 => Some(("madd", Ops::RdRsRt)),
        0x01 => Some(("maddu", Ops::RdRsRt)),
        0x04 => Some(("plzcw", Ops::RdRs)),
        0x08 => named(&MMI0, sub, if sub >= 0x1e { Ops::RdRt } else { Ops::RdRsRt }),
        0x09 => named(&MMI2, sub, mmi2_ops(sub)),
        0x10 => Some(("mfhi1", Ops::Rd)),
        0x11 => Some(("mthi1", Ops::Rs)),
        0x12 => Some(("mflo1", Ops::Rd)),
        0x13 => Some(("mtlo1", Ops::Rs)),
        0x18 => Some(("mult1", Ops::RdRsRt)),
        0x19 => Some(("multu1", Ops::RdRsRt)),
        0x1a => Some(("div1", Ops::RsRt)),
        0x1b => Some(("divu1", Ops::RsRt)),
        0x20 => Some(("madd1", Ops::RdRsRt)),
        0x21 => Some(("maddu1", Ops::RdRsRt)),
        0x28 => named(&MMI1, sub, if matches!(sub, 0x01 | 0x05) { Ops::RdRt } else { Ops::RdRsRt }),
        0x29 => named(&MMI3, sub, mmi3_ops(sub)),
        0x30 => named(&["pmfhl.lw", "pmfhl.uw", "pmfhl.slw", "pmfhl.lh", "pmfhl.sh"], sub, Ops::Rd),
        0x31 if sub == 0 => Some(("pmthl.lw", Ops::Rs)),
        0x34 => Some(("psllh", Ops::RdRtSa)),
        0x36 => Some(("psrlh", Ops::RdRtSa)),
        0x37 => Some(("psrah", Ops::RdRtSa)),
        0x3c => Some(("psllw", Ops::RdRtSa)),
        0x3e => Some(("psrlw", Ops::RdRtSa)),
        0x3f => Some(("psraw", Ops::RdRtSa)),
        _ => None,
    }
}

fn mmi2_ops(sub: usize) -> Ops {
    match sub {
        0x02 | 0x03 => Ops::RdRtRs,
        0x08 | 0x09 => Ops::Rd,
        0x0d | 0x1d => Ops::RsRt,
        0x1a | 0x1b | 0x1e | 0x1f => Ops::RdRt,
        _ => Ops::RdRsRt,
    }
}

fn mmi3_ops(sub: usize) -> Ops {
    match sub {
        0x03 => Ops::RdRtRs,
        0x08 | 0x09 => Ops::Rs,
        0x0d => Ops::RsRt,
        0x1a | 0x1b | 0x1e => Ops::RdRt,
        _ => Ops::RdRsRt,
    }
}

fn operands(i: Instruction, pc: u32, ops: Ops) -> String {
    let (rs, rt, rd) = (GPR_NAMES[i.rs()], GPR_NAMES[i.rt()], GPR_NAMES[i.rd()]);
    let (fs, ft, fd) = (i.fs(), i.ft(), i.fd());
    let branch_target = pc.wrapping_add(4).wrapping_add(i.branch_offset());
    match ops {
        Ops::None => String::new(),
        Ops::RdRsRt => format!("{rd}, {rs}, {rt}"),
        Ops::RdRtRs => format!("{rd}, {rt}, {rs}"),
        Ops::RdRtSa => format!("{rd}, {rt}, {}", i.sa()),
        Ops::RdRt => format!("{rd}, {rt}"),
        Ops::RdRs => format!("{rd}, {rs}"),
        Ops::Rd => rd.into(),
        Ops::Rs => rs.into(),
        Ops::RsRt => format!("{rs}, {rt}"),
        Ops::RtRsSimm => format!("{rt}, {rs}, {}", i.simm()),
        Ops::RtRsUimm => format!("{rt}, {rs}, {:#x}", i.imm()),
        Ops::RtUimm => format!("{rt}, {:#x}", i.imm()),
        Ops::RsSimm => format!("{rs}, {}", i.simm()),
        Ops::Memory => format!("{rt}, {}({rs})", i.simm()),
        Ops::FpuMemory => format!("$f{ft}, {}({rs})", i.simm()),
        Ops::VuMemory => format!("vf{}, {}({rs})", i.rt(), i.simm()),
        Ops::Branch2 => format!("{rs}, {rt}, {branch_target:#010x}"),
        Ops::Branch1 => format!("{rs}, {branch_target:#010x}"),
        Ops::Jump if i.opcode() <= 0x03 => {
            format!("{:#010x}", (pc.wrapping_add(4) & 0xf000_0000) | (i.target() << 2))
        }
        Ops::Jump => format!("{branch_target:#010x}"),
        Ops::Cop0Move => format!("{rt}, {}", COP0_NAMES[i.rd()]),
        Ops::Cop1Move => format!("{rt}, $f{fs}"),
        Ops::Cop1Control => format!("{rt}, $fcr{fs}"),
        Ops::FdFsFt => format!("$f{fd}, $f{fs}, $f{ft}"),
        Ops::FdFs => format!("$f{fd}, $f{fs}"),
        Ops::FdFt => format!("$f{fd}, $f{ft}"),
        Ops::FsFt => format!("$f{fs}, $f{ft}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dis(word: u32, pc: u32) -> String {
        disassemble(Instruction(word), pc)
    }

    #[test]
    fn integer_instructions() {
        assert_eq!(dis(0, 0), "nop");
        assert_eq!(dis(0x27bd_fff0, 0), "addiu   sp, sp, -16");
        assert_eq!(dis(0x0085_1021, 0), "addu    v0, a0, a1");
        assert_eq!(dis(0x3c08_1234, 0), "lui     t0, 0x1234");
        assert_eq!(dis(0x8fbf_0010, 0), "lw      ra, 16(sp)");
        assert_eq!(dis(0x03e0_0008, 0), "jr      ra");
        assert_eq!(dis(0x0000_000c, 0), "syscall");
    }

    #[test]
    fn branches_use_absolute_targets() {
        assert_eq!(dis(0x1440_fffe, 0x8000_1000), "bne     v0, zero, 0x80000ffc");
        assert_eq!(dis(0x0c00_0400, 0x8000_0000), "jal     0x80001000");
    }

    #[test]
    fn mmi_cop_and_fpu() {
        assert_eq!(dis(0x7085_1488, 0), "pextlw  v0, a0, a1");
        assert_eq!(dis(0x7000_1030, 0), "pmfhl.lw v0");
        assert_eq!(dis(0x4008_6000, 0), "mfc0    t0, Status");
        assert_eq!(dis(0x4202_0018, 0), "eret");
        assert_eq!(dis(0x4602_0840, 0), "add.s   $f1, $f1, $f2");
        assert_eq!(dis(0x4c00_0000, 0), ".word   0x4c000000");
    }
}
