//! Register files: whole-file snapshots for display and analysis, and
//! single-register writes for editing.

use ps2_system::System;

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
        let vu0 = &system.bus.vu_core[0];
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
            let vf = &mut system.bus.vu_core[0].vf[index(i, 32)?];
            *vf = std::array::from_fn(|k| (value >> (32 * k)) as u32);
        }
        Register::Vu0Vi(i) => system.bus.vu_core[0].vi[index(i, 16)?] = value as u16,
        Register::IopPc => system.iop.set_pc(value as u32),
        Register::IopGpr(i) => system.iop.set_gpr(index(i, 32)?, value as u32),
        Register::IopCop0(i) => system.iop.cop0_mut().write(index(i, 32)?, value as u32),
    }
    Ok(())
}
