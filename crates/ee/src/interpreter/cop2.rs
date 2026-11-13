//! COP2: VU0 macro mode and the EE↔VU0 transfers.
//!
//! The VU side lives in `ps2-vu` ([`ps2_vu::Vu::execute_macro`] and the
//! control registers); this module decodes the COP2 group and moves data
//! between GPRs, memory and VU0. VU0 microprograms finish within the
//! instruction that starts them, so the interlock bit of `QMFC2`/`CFC2`
//! never waits and `BC2T` (VU0 busy) never branches.

use super::ExecResult;
use crate::{Bus, Ee, Exception, Instruction};

/// `CO`: the instruction is a macro operation.
const CO: u32 = 1 << 25;

impl Ee {
    /// COP2 (opcode 0x12).
    pub(super) fn cop2_group<B: Bus>(&mut self, bus: &mut B, i: Instruction) -> ExecResult {
        if !self.require_coprocessor(2) {
            return Ok(());
        }
        if i.rs() == 0x08 {
            // BC2F/BC2T/BC2FL/BC2TL on "VU0 busy".
            match i.rt() {
                0x00 => self.branch(true, i),
                0x01 => self.branch(false, i),
                0x02 => self.branch_likely(true, i),
                0x03 => self.branch_likely(false, i),
                _ => self.raise(Exception::ReservedInstruction),
            }
            return Ok(());
        }
        let Some((vu, memory)) = bus.vu0() else {
            return Err(self.unimplemented(i, "COP2 without a VU0"));
        };
        let (rt, id) = (i.rt(), i.rd());
        if i.0 & CO != 0 {
            vu.execute_macro(i.0, memory);
            return Ok(());
        }
        match i.rs() {
            0x01 => self.set_gpr128(rt, to_u128(vu.vf[id])),
            0x02 => self.set_gpr64(rt, vu.read_control(id)),
            0x05 => {
                if id != 0 {
                    vu.vf[id] = from_u128(self.gpr128(rt));
                }
            }
            0x06 => {
                if let Some(request) = vu.write_control(id, self.gpr32(rt)) {
                    bus.vu1_request(request);
                }
            }
            _ => self.raise(Exception::ReservedInstruction),
        }
        Ok(())
    }

    /// `LQC2`: loads a VF register (the low four address bits are ignored).
    pub(super) fn op_lqc2<B: Bus>(&mut self, bus: &mut B, i: Instruction) -> ExecResult {
        if !self.require_coprocessor(2) {
            return Ok(());
        }
        let address = self.gpr32(i.rs()).wrapping_add(i.simm() as u32) & !0xf;
        if let Some(value) = self.load::<u128, B>(bus, address) {
            let Some((vu, _)) = bus.vu0() else {
                return Err(self.unimplemented(i, "LQC2 without a VU0"));
            };
            if i.rt() != 0 {
                vu.vf[i.rt()] = from_u128(value);
            }
        }
        Ok(())
    }

    /// `SQC2`: stores a VF register.
    pub(super) fn op_sqc2<B: Bus>(&mut self, bus: &mut B, i: Instruction) -> ExecResult {
        if !self.require_coprocessor(2) {
            return Ok(());
        }
        let Some((vu, _)) = bus.vu0() else {
            return Err(self.unimplemented(i, "SQC2 without a VU0"));
        };
        let value = to_u128(vu.vf[i.rt()]);
        let address = self.gpr32(i.rs()).wrapping_add(i.simm() as u32) & !0xf;
        self.store(bus, address, value);
        Ok(())
    }
}

/// A VF register as a quadword (x in the low word).
fn to_u128(words: [u32; 4]) -> u128 {
    words.iter().rev().fold(0, |q, &w| (q << 32) | u128::from(w))
}

fn from_u128(value: u128) -> [u32; 4] {
    std::array::from_fn(|k| (value >> (32 * k)) as u32)
}
