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
    /// A `SYSCALL` the host asked to see first ([`crate::Ee::trap_syscall`]):
    /// it has not run, and the PC is still on it. The host then changes
    /// what happens (fast boot replaces the BIOS's `ExecPS2` of OSDSYS) or
    /// lets it run by clearing the trap.
    SyscallTrap {
        /// Address of the `SYSCALL`.
        pc: u32,
        /// The syscall number (`$v1`).
        number: i32,
    },
}

impl fmt::Display for EeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unimplemented { pc, opcode, name } => {
                write!(f, "unimplemented EE instruction {name} ({opcode:#010x}) at {pc:#010x}")
            }
            Self::SyscallTrap { pc, number } => {
                write!(f, "syscall {number:#x} at {pc:#010x} stopped for the host")
            }
        }
    }
}

impl std::error::Error for EeError {}
