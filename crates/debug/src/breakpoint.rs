//! Execution breakpoints: where, under which condition, and what to do
//! when one is reached.

use ps2_system::System;

use crate::{AddressSpace, ClientId, space};

/// Identifies a breakpoint or watchpoint for as long as it exists.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PointId(pub u32);

/// The processor a breakpoint or watchpoint is for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Processor {
    /// The Emotion Engine.
    #[default]
    Ee,
    /// The I/O processor (see [`ps2_system::iop_debug`]).
    Iop,
}

/// What happens when a breakpoint or watchpoint is hit.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Action {
    /// Pause execution.
    #[default]
    Break,
    /// Record an event and keep running.
    Log,
}

/// A value a [`Condition`] compares.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Operand {
    /// A constant.
    Const(u64),
    /// The low 64 bits of an EE general-purpose register.
    Gpr(u8),
    /// The EE program counter.
    Pc,
    /// `size` bytes (1, 2, 4 or 8, little-endian) of memory.
    Memory {
        /// The address space read.
        space: AddressSpace,
        /// Offset in it.
        offset: u64,
        /// Width in bytes.
        size: u8,
    },
}

/// How a [`Condition`] compares its operands (unsigned).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Compare {
    /// `==`
    Equal,
    /// `!=`
    NotEqual,
    /// `<`
    Less,
    /// `<=`
    LessOrEqual,
    /// `>`
    Greater,
    /// `>=`
    GreaterOrEqual,
}

/// `left compare right`, evaluated when the breakpoint is reached. An
/// operand that cannot be read (unmapped memory) makes it false.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Condition {
    /// Left operand.
    pub left: Operand,
    /// Comparison.
    pub compare: Compare,
    /// Right operand.
    pub right: Operand,
}

impl Condition {
    /// Whether the condition holds on `system` now.
    pub fn holds(&self, system: &mut System) -> bool {
        let (Some(left), Some(right)) = (value(system, self.left), value(system, self.right))
        else {
            return false;
        };
        match self.compare {
            Compare::Equal => left == right,
            Compare::NotEqual => left != right,
            Compare::Less => left < right,
            Compare::LessOrEqual => left <= right,
            Compare::Greater => left > right,
            Compare::GreaterOrEqual => left >= right,
        }
    }
}

fn value(system: &mut System, operand: Operand) -> Option<u64> {
    match operand {
        Operand::Const(value) => Some(value),
        Operand::Gpr(i) => (i < 32).then(|| system.ee.gpr(usize::from(i)) as u64),
        Operand::Pc => Some(u64::from(system.ee.pc())),
        Operand::Memory { space, offset, size } => {
            let mut bytes = [0u8; 8];
            let size = usize::from(size);
            if !matches!(size, 1 | 2 | 4 | 8) {
                return None;
            }
            space::read(system, space, offset, &mut bytes[..size]).ok()?;
            Some(u64::from_le_bytes(bytes))
        }
    }
}

/// How a breakpoint is set.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BreakpointSpec {
    /// Address of the instruction: EE virtual for the EE, IOP for the IOP.
    /// Aliases (KSEG0, KSEG1, KUSEG, RAM mirrors) of the same physical
    /// instruction all hit.
    pub address: u32,
    /// The processor whose instruction it is.
    pub cpu: Processor,
    /// Only hit while this holds (EE breakpoints only).
    pub condition: Option<Condition>,
    /// Hit only from the `n`th time the condition holds (0 and 1: every
    /// time).
    pub hit_count: u32,
    /// What to do when hit.
    pub action: Action,
}

impl BreakpointSpec {
    /// An unconditional breakpoint that pauses at `address`.
    pub fn at(address: u32) -> Self {
        Self { address, cpu: Processor::Ee, condition: None, hit_count: 0, action: Action::Break }
    }

    /// An unconditional breakpoint that pauses at IOP `address`.
    pub fn iop_at(address: u32) -> Self {
        Self { cpu: Processor::Iop, ..Self::at(address) }
    }
}

/// A breakpoint and its state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Breakpoint {
    /// Its id.
    pub id: PointId,
    /// The client that set it.
    pub owner: ClientId,
    /// How it was set.
    pub spec: BreakpointSpec,
    /// Times reached with its condition holding.
    pub hits: u32,
    /// Disabled breakpoints are kept but never hit.
    pub enabled: bool,
}

impl Breakpoint {
    /// Whether a visit (its address was reached) counts, its [`crate::Rule`]
    /// aside.
    pub(crate) fn applies(&self, system: &mut System) -> bool {
        self.enabled && self.spec.condition.is_none_or(|c| c.holds(system))
    }

    /// Counts a visit and tells whether it fires.
    pub(crate) fn count(&mut self) -> bool {
        self.hits = self.hits.saturating_add(1);
        self.hits >= self.spec.hit_count
    }
}

/// Whether `word` is a call: `JAL`, `JALR` or a linking `REGIMM` branch.
pub(crate) fn is_call(word: u32) -> bool {
    let opcode = word >> 26;
    let regimm_link = opcode == 0x01 && matches!((word >> 16) & 0x1f, 0x10..=0x13);
    opcode == 0x03 || (opcode == 0 && word & 0x3f == 0x09) || regimm_link
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn calls_are_recognised() {
        assert!(is_call(0x0c00_0040), "jal");
        assert!(is_call(0x0060_f809), "jalr ra, v1");
        assert!(is_call(0x0411_0004), "bgezal");
        assert!(!is_call(0x0800_0040), "j");
        assert!(!is_call(0x03e0_0008), "jr ra");
        assert!(!is_call(0x0401_0004), "bgez");
    }
}
