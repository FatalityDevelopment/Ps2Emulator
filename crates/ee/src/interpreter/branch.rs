//! Jumps and linking branches.

use crate::{Ee, Instruction};

/// Return address register.
const RA: usize = 31;

impl Ee {
    pub(super) fn op_j(&mut self, i: Instruction) {
        self.jump(self.jump_target(i));
    }

    pub(super) fn op_jal(&mut self, i: Instruction) {
        self.set_gpr64(RA, u64::from(self.next_pc));
        self.jump(self.jump_target(i));
    }

    pub(super) fn op_jalr(&mut self, i: Instruction) {
        let target = self.gpr32(i.rs());
        self.set_gpr64(i.rd(), u64::from(self.next_pc));
        self.jump(target);
    }

    /// `BLTZAL`/`BGEZAL` and their likely forms. The link is always written.
    pub(super) fn branch_and_link(&mut self, taken: bool, i: Instruction, likely: bool) {
        self.set_gpr64(RA, u64::from(self.next_pc));
        if likely {
            self.branch_likely(taken, i);
        } else {
            self.branch(taken, i);
        }
    }

    /// Target of `J`/`JAL`: the 256 MiB region of the delay slot.
    fn jump_target(&self, i: Instruction) -> u32 {
        (self.pc & 0xf000_0000) | (i.target() << 2)
    }
}
