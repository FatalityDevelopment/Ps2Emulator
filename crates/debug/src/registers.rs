//! Register files: whole-file snapshots for display and analysis, and
//! single-register writes for editing.

use ps2_system::System;

use crate::Processor;

/// MIPS general-purpose register names, `r0` to `r31`.
pub const GPR_NAMES: [&str; 32] = [
    "zero", "at", "v0", "v1", "a0", "a1", "a2", "a3", "t0", "t1", "t2", "t3", "t4", "t5", "t6",
    "t7", "s0", "s1", "s2", "s3", "s4", "s5", "s6", "s7", "t8", "t9", "k0", "k1", "gp", "sp", "fp",
    "ra",
];

/// R5900 COP0 register names; reserved ones are empty.
pub const EE_COP0_NAMES: [&str; 32] = [
    "index", "random", "entrylo0", "entrylo1", "context", "pagemask", "wired", "", "badvaddr",
    "count", "entryhi", "compare", "status", "cause", "epc", "prid", "config", "", "", "", "", "",
    "", "badpaddr", "debug", "perf", "", "", "taglo", "taghi", "errorepc", "",
];

/// R3000A (IOP) COP0 register names; reserved ones are empty.
pub const IOP_COP0_NAMES: [&str; 32] = [
    "", "", "", "bpc", "", "bda", "jumpdest", "dcic", "badvaddr", "bdam", "", "bpcm", "sr",
    "cause", "epc", "prid", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "",
];

/// Every EE register a debugger shows, captured at one moment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EeRegisters {
    /// Program counter.
    pub pc: u32,
    /// The 32 general-purpose registers, 128 bits each.
    pub gpr: [u128; 32],
    /// `HI` (bits 0..64) and `HI1` (bits 64..128).
    pub hi: u128,
    /// `LO` and `LO1`, as `hi`.
    pub lo: u128,
    /// Shift amount register (`SA`).
    pub sa: u32,
    /// COP0 registers as `MFC0` reads them.
    pub cop0: [u32; 32],
    /// FPU registers, raw bits.
    pub fpr: [u32; 32],
    /// FPU accumulator, raw bits.
    pub fpu_acc: u32,
    /// FPU control registers 0 (revision) and 31 (status).
    pub fcr: [u32; 2],
    /// VU0 float registers (`x, y, z, w`).
    pub vu0_vf: [[u32; 4]; 32],
    /// VU0 integer registers.
    pub vu0_vi: [u16; 16],
    /// VU0 accumulator.
    pub vu0_acc: [u32; 4],
    /// Whether the next instruction is a branch delay slot.
    pub in_delay_slot: bool,
    /// EE cycles executed.
    pub cycles: u64,
}

impl EeRegisters {
    /// Captures the EE's registers.
    pub fn capture(system: &System) -> Self {
        let ee = &system.ee;
        let fpu = ee.fpu();
        let vu0 = &system.bus.vu0;
        Self {
            pc: ee.pc(),
            gpr: std::array::from_fn(|i| ee.gpr(i)),
            hi: ee.hi(),
            lo: ee.lo(),
            sa: ee.sa(),
            cop0: std::array::from_fn(|i| ee.cop0().read(i)),
            fpr: std::array::from_fn(|i| fpu.reg(i)),
            fpu_acc: fpu.acc(),
            fcr: [fpu.control(0), fpu.control(31)],
            vu0_vf: vu0.vf,
            vu0_vi: vu0.vi,
            vu0_acc: vu0.acc,
            in_delay_slot: ee.in_branch_delay(),
            cycles: ee.cycles(),
        }
    }
}

/// Every IOP register a debugger shows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IopRegisters {
    /// Program counter.
    pub pc: u32,
    /// The 32 general-purpose registers.
    pub gpr: [u32; 32],
    /// `HI`.
    pub hi: u32,
    /// `LO`.
    pub lo: u32,
    /// COP0 registers.
    pub cop0: [u32; 32],
    /// IOP cycles executed.
    pub cycles: u64,
}

impl IopRegisters {
    /// Captures the IOP's registers.
    pub fn capture(system: &System) -> Self {
        let iop = &system.iop;
        Self {
            pc: iop.pc(),
            gpr: std::array::from_fn(|i| iop.gpr(i)),
            hi: iop.hi(),
            lo: iop.lo(),
            cop0: std::array::from_fn(|i| iop.cop0().read(i)),
            cycles: iop.cycles(),
        }
    }
}

/// One register to write.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Register {
    /// EE program counter.
    EePc,
    /// EE general-purpose register (all 128 bits).
    EeGpr(u8),
    /// EE `HI`/`HI1`.
    EeHi,
    /// EE `LO`/`LO1`.
    EeLo,
    /// EE COP0 register, written as `MTC0` does (with its side effects).
    EeCop0(u8),
    /// EE FPU register, raw bits.
    EeFpr(u8),
    /// EE FPU control register 31.
    EeFcr31,
    /// VU0 float register (`x, y, z, w` from the low bits up).
    Vu0Vf(u8),
    /// VU0 integer register.
    Vu0Vi(u8),
    /// IOP program counter.
    IopPc,
    /// IOP general-purpose register.
    IopGpr(u8),
    /// IOP COP0 register.
    IopCop0(u8),
}

/// A register index out of range.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NoSuchRegister(pub Register);

impl std::fmt::Display for NoSuchRegister {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "no such register: {:?}", self.0)
    }
}

impl std::error::Error for NoSuchRegister {}

/// Writes `value` (truncated to the register's width) to `register`.
pub fn set_register(
    system: &mut System,
    register: Register,
    value: u128,
) -> Result<(), NoSuchRegister> {
    let index = |i: u8, count: usize| {
        let i = usize::from(i);
        if i < count { Ok(i) } else { Err(NoSuchRegister(register)) }
    };
    let ee = &mut system.ee;
    match register {
        Register::EePc => ee.set_pc(value as u32),
        Register::EeGpr(i) => ee.set_gpr(index(i, 32)?, value),
        Register::EeHi => ee.set_hi(value),
        Register::EeLo => ee.set_lo(value),
        Register::EeCop0(i) => ee.cop0_mut().write(index(i, 32)?, value as u32),
        Register::EeFpr(i) => ee.fpu_mut().set_reg(index(i, 32)?, value as u32),
        Register::EeFcr31 => ee.fpu_mut().set_control(31, value as u32),
        Register::Vu0Vf(i) => {
            let vf = &mut system.bus.vu0.vf[index(i, 32)?];
            *vf = std::array::from_fn(|k| (value >> (32 * k)) as u32);
        }
        Register::Vu0Vi(i) => system.bus.vu0.vi[index(i, 16)?] = value as u16,
        Register::IopPc => system.iop.set_pc(value as u32),
        Register::IopGpr(i) => system.iop.set_gpr(index(i, 32)?, value as u32),
        Register::IopCop0(i) => system.iop.cop0_mut().write(index(i, 32)?, value as u32),
    }
    Ok(())
}

/// The register of `cpu` a debugger calls `name`: a general-purpose one by
/// name or number (`a0`, `r4`, `s8`), `pc`, a COP0 one by name, and the EE's
/// `hi`, `lo`, FPU (`f12`, `fcr31`) and VU0 integer (`vi01`) registers.
pub fn find(cpu: Processor, name: &str) -> Option<Register> {
    let numbered = |prefix: &str, count: u8| {
        let digits = name.strip_prefix(prefix)?;
        // No signs, as `parse` would take, nor other spellings of a number.
        (!digits.is_empty() && digits.len() <= 2 && digits.bytes().all(|b| b.is_ascii_digit()))
            .then(|| digits.parse().ok())?
            .filter(|&n: &u8| n < count)
    };
    let named = |names: &[&str; 32]| {
        names.iter().position(|&n| !n.is_empty() && n == name).map(|n| n as u8)
    };
    let gpr = match name {
        "s8" => Some(30),
        _ => named(&GPR_NAMES).or_else(|| numbered("r", 32)),
    };
    match cpu {
        Processor::Ee => match name {
            "pc" => Some(Register::EePc),
            "hi" => Some(Register::EeHi),
            "lo" => Some(Register::EeLo),
            "fcr31" => Some(Register::EeFcr31),
            _ => gpr
                .map(Register::EeGpr)
                .or_else(|| numbered("f", 32).map(Register::EeFpr))
                .or_else(|| numbered("vi", 16).map(Register::Vu0Vi))
                .or_else(|| named(&EE_COP0_NAMES).map(Register::EeCop0)),
        },
        Processor::Iop => match name {
            "pc" => Some(Register::IopPc),
            _ => {
                gpr.map(Register::IopGpr).or_else(|| named(&IOP_COP0_NAMES).map(Register::IopCop0))
            }
        },
    }
}

/// `register`'s value as conditions compare it: unsigned, and of the EE's
/// 128-bit registers the low 64 bits. The EE keeps 32-bit values
/// sign-extended; those are taken as the 32 bits they are, so that
/// `a0 == 0x80100000` holds where the debugger shows `80100000`.
pub fn value(system: &System, register: Register) -> i64 {
    let ee = &system.ee;
    let word = |v: u128| {
        let v = v as i64;
        if v == i64::from(v as i32) { i64::from(v as u32) } else { v }
    };
    match register {
        Register::EePc => i64::from(ee.pc()),
        Register::EeGpr(i) => word(ee.gpr(usize::from(i))),
        Register::EeHi => word(ee.hi()),
        Register::EeLo => word(ee.lo()),
        Register::EeCop0(i) => i64::from(ee.cop0().read(usize::from(i))),
        Register::EeFpr(i) => i64::from(ee.fpu().reg(usize::from(i))),
        Register::EeFcr31 => i64::from(ee.fpu().control(31)),
        // Wider than a condition compares: the x field.
        Register::Vu0Vf(i) => i64::from(system.bus.vu0.vf[usize::from(i)][0]),
        Register::Vu0Vi(i) => i64::from(system.bus.vu0.vi[usize::from(i)]),
        Register::IopPc => i64::from(system.iop.pc()),
        Register::IopGpr(i) => i64::from(system.iop.gpr(usize::from(i))),
        Register::IopCop0(i) => i64::from(system.iop.cop0().read(usize::from(i))),
    }
}
