//! Host-side errors reported by the core.

use std::fmt;

/// Conditions the core cannot handle and must report to the host.
///
/// Guest-visible faults (overflow, address errors, syscalls...) are *not*
/// errors: they are delivered to the guest as [`crate::Exception`]s.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EeError {
    /// The instruction is valid on hardware but not yet emulated.
    Unimplemented {
        /// Address of the instruction.
        pc: u32,
        /// Raw instruction word.
        opcode: u32,
        /// Mnemonic or instruction group name.
        name: &'static str,
    },
}

impl fmt::Display for EeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unimplemented { pc, opcode, name } => {
                write!(f, "unimplemented EE instruction {name} ({opcode:#010x}) at {pc:#010x}")
            }
        }
    }
}

impl std::error::Error for EeError {}
