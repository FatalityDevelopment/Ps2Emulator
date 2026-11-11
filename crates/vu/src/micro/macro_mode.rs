//! VU0 macro mode: COP2 instructions issued by the EE, and the VU0
//! control registers (`CFC2`/`CTC2`).
//!
//! Macro operations are the upper FMAC operations and a subset of the
//! lower ones (`VMOVE`, `VLQI`, `VDIV`, `VIADD`, ...) with the same
//! encodings, plus `VCALLMS`/`VCALLMSR`, which start a VU0 microprogram.
//! Microprograms run to their end at once, so VU0 is never busy when the
//! EE looks (`VPU_STAT` reads 0, `BC2T` never branches). Control register
//! semantics follow PCSX2 (`VU0.cpp`).

use super::{MICRO_BUDGET, Vu, field_mask, lower::Fields};
use crate::VuMemory;

/// VU0 control register numbers (`CFC2`/`CTC2` `id`); 0..16 are VI0..VI15.
pub mod control {
    #![allow(missing_docs)]
    pub const STATUS: usize = 16;
    pub const MAC: usize = 17;
    pub const CLIP: usize = 18;
    pub const R: usize = 20;
    pub const I: usize = 21;
    pub const Q: usize = 22;
    pub const TPC: usize = 26;
    pub const CMSAR0: usize = 27;
    pub const FBRST: usize = 28;
    pub const VPU_STAT: usize = 29;
    pub const CMSAR1: usize = 31;
}

/// Opcode of the micro-mode lower operations whose low 25 bits the macro
/// encodings share (for their pipeline information).
const MICRO_SPECIAL: u32 = 0x40 << 25;

/// A VU0 control write that concerns VU1 (the caller owns VU1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Vu1Request {
    /// `CMSAR1`: start a VU1 microprogram (instruction units).
    Start(u32),
    /// `FBRST.RS1`: reset VU1.
    Reset,
}

impl Vu {
    /// Executes a COP2 macro instruction (`CO` set) on VU0.
    pub fn execute_macro(&mut self, op: u32, memory: &mut VuMemory) {
        let function = op & 0x3f;
        match function {
            0x00..=0x2f => {
                let result = self.upper(op);
                self.commit(result);
                self.settle_macro(op, true);
            }
            0x30..=0x35 => {
                self.integer_arithmetic(Fields::decode(op));
                self.settle_macro(MICRO_SPECIAL | (op & 0x01ff_ffff), false);
            }
            0x38 => self.call_microprogram(Some((op >> 6) & 0x7fff), memory),
            0x39 => self.call_microprogram(Some(u32::from(self.cmsar0)), memory),
            0x3c..=0x3f => {
                let index = ((op >> 4) & 0x7c) | (op & 3);
                if index < 0x30 {
                    let result = self.upper(op);
                    self.commit(result);
                    self.settle_macro(op, true);
                } else {
                    self.lower_special(index, Fields::decode(op), field_mask(op), memory);
                    // VU0 has no XGKICK.
                    self.kick = None;
                    self.settle_macro(MICRO_SPECIAL | (op & 0x01ff_ffff), false);
                }
            }
            _ => {}
        }
        self.vf[0] = [0, 0, 0, super::ONE];
        self.vi[0] = 0;
    }

    /// `VCALLMS`/`VCALLMSR`: runs a VU0 microprogram to its end.
    fn call_microprogram(&mut self, pc: Option<u32>, memory: &mut VuMemory) {
        self.start(pc);
        self.run(memory, MICRO_BUDGET, &mut Vec::new());
    }

    /// `CFC2`: reads control register `id` (zero-extended VI, sign-extended
    /// 32-bit registers as the EE sees them, `R` without its exponent).
    pub fn read_control(&self, id: usize) -> u64 {
        let word = match id & 0x1f {
            n @ 0..=15 => return u64::from(self.vi[n]),
            control::STATUS => u32::from(self.status),
            control::MAC => u32::from(self.mac),
            control::CLIP => self.clip,
            control::R => return u64::from(self.r & 0x7f_ffff),
            control::I => self.i,
            control::Q => self.q,
            control::TPC => self.pc / 8,
            control::CMSAR0 => u32::from(self.cmsar0),
            control::FBRST => self.fbrst,
            // VBS0/VBS1 and friends: microprograms never outlive a call.
            control::VPU_STAT => 0,
            _ => 0,
        };
        i64::from(word as i32) as u64
    }

    /// `CTC2`: writes control register `id`. Returns what VU1 must do.
    pub fn write_control(&mut self, id: usize, value: u32) -> Option<Vu1Request> {
        match id & 0x1f {
            0 | control::MAC | control::TPC | control::VPU_STAT => {}
            n @ 1..=15 => self.vi[n] = value as u16,
            // Only the sticky bits are writable.
            control::STATUS => {
                let status = (self.status & 0x3f) | (value & 0xfc0) as u16;
                self.set_flags(status, self.clip, self.q);
            }
            control::CLIP => self.set_flags(self.status, value & 0xff_ffff, self.q),
            control::R => self.r = (value & 0x7f_ffff) | super::ONE,
            control::I => self.i = value,
            control::Q => self.set_flags(self.status, self.clip, value),
            control::CMSAR0 => self.cmsar0 = value as u16,
            control::FBRST => {
                if value & 2 != 0 {
                    *self = Self::default();
                }
                self.fbrst = value & 0x0c0c;
                if value & 0x200 != 0 {
                    return Some(Vu1Request::Reset);
                }
            }
            control::CMSAR1 => return Some(Vu1Request::Start(value & 0xffff)),
            _ => {}
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bits(value: f32) -> u32 {
        value.to_bits()
    }

    /// A macro op word: `CO` set, then dest/ft/fs/fd/function.
    fn op(dest: u32, ft: u32, fs: u32, fd: u32, function: u32) -> u32 {
        (1 << 25) | (dest << 21) | (ft << 16) | (fs << 11) | (fd << 6) | function
    }

    #[test]
    fn upper_and_lower_macro_ops_share_micro_semantics() {
        let (mut vu, mut memory) = (Vu::default(), VuMemory::vu0());
        vu.vf[1] = [1.0, 2.0, 3.0, 4.0].map(bits);
        vu.execute_macro(op(0xf, 1, 1, 2, 0x28), &mut memory); // VADD vf2 = vf1 + vf1
        assert_eq!(vu.vf[2], [2.0, 4.0, 6.0, 8.0].map(bits));
        // VMR32 (special 0x31): fd field 0x0c, function 0x3d.
        vu.execute_macro(op(0xf, 3, 1, 0x0c, 0x3d), &mut memory);
        assert_eq!(vu.vf[3], [2.0, 3.0, 4.0, 1.0].map(bits));
        // VIADDI vi1 = vi0 + 5, then VSQI vf2, (vi1++).
        vu.execute_macro(op(0, 1, 0, 5, 0x32), &mut memory);
        vu.execute_macro(op(0xf, 1, 2, 0x0d, 0x3d), &mut memory);
        assert_eq!((memory.read_qword(5), vu.vi[1]), (vu.vf[2], 6));
        // VDIV Q = vf1.w / vf1.y.
        vu.execute_macro(op((1 << 2) | 3, 1, 1, 0x0e, 0x3c), &mut memory);
        assert_eq!(f32::from_bits(vu.q), 2.0);
    }

    #[test]
    fn vcallms_runs_a_microprogram_to_its_end() {
        let (mut vu, mut memory) = (Vu::default(), VuMemory::vu0());
        // Pair 4: IADDIU vi7 = vi0 + 9 with the E bit, then a NOP pair.
        memory.write_micro_word(32, (0x08 << 25) | (7 << 16) | 9);
        memory.write_micro_word(36, 0x0000_02ff | (1 << 30));
        memory.write_micro_word(40, 0x8000_033c);
        memory.write_micro_word(44, 0x0000_02ff);
        vu.execute_macro((1 << 25) | (4 << 6) | 0x38, &mut memory);
        assert_eq!((vu.vi[7], vu.running(), vu.read_control(control::TPC)), (9, false, 6));
        vu.vi[7] = 0;
        vu.write_control(control::CMSAR0, 4);
        vu.execute_macro((1 << 25) | 0x39, &mut memory);
        assert_eq!(vu.vi[7], 9, "VCALLMSR uses CMSAR0");
    }

    #[test]
    fn control_registers_follow_pcsx2() {
        let mut vu = Vu::default();
        vu.write_control(control::STATUS, 0xfff);
        assert_eq!(vu.read_control(control::STATUS), 0xfc0, "only sticky bits");
        vu.write_control(control::R, 0x1234_5678);
        assert_eq!((vu.r, vu.read_control(control::R)), (0x3fb4_5678, 0x34_5678));
        vu.write_control(control::I, 0x8000_0000);
        assert_eq!(vu.read_control(control::I), 0xffff_ffff_8000_0000, "sign-extended");
        vu.write_control(3, 0x1_8001);
        assert_eq!(vu.read_control(3), 0x8001, "VI zero-extended");
        vu.write_control(control::MAC, 0xffff);
        assert_eq!(vu.read_control(control::MAC), 0, "read-only");
        assert_eq!(vu.write_control(control::CMSAR1, 0x10), Some(Vu1Request::Start(0x10)));
        assert_eq!(vu.write_control(control::FBRST, 0x20e), Some(Vu1Request::Reset));
        assert_eq!((vu.read_control(control::FBRST), vu.vi[3]), (0x0c, 0), "VU0 reset");
    }
}
