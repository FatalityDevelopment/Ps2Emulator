//! Guest-visible exceptions.

/// Exception codes, as stored in `Cause.ExcCode`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum Exception {
    /// External interrupt.
    Interrupt = 0,
    /// Address error on load or instruction fetch.
    AddressLoad = 4,
    /// Address error on store.
    AddressStore = 5,
    /// `SYSCALL` instruction.
    Syscall = 8,
    /// `BREAK` instruction.
    Breakpoint = 9,
    /// Reserved (undefined) instruction.
    ReservedInstruction = 10,
    /// Coprocessor unusable.
    CoprocessorUnusable = 11,
    /// Integer overflow.
    Overflow = 12,
}

impl Exception {
    /// Value of the 5-bit `ExcCode` field.
    pub const fn code(self) -> u32 {
        self as u32
    }
}
