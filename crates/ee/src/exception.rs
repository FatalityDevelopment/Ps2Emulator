//! Guest-visible exceptions.

/// Level 1 exception codes, as stored in `Cause.ExcCode`.
///
/// Level 2 exceptions (reset, NMI, performance counter, debug) are not
/// modelled yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum Exception {
    /// External or timer interrupt.
    Interrupt = 0,
    /// TLB modification.
    TlbModified = 1,
    /// TLB miss on load or instruction fetch.
    TlbLoad = 2,
    /// TLB miss on store.
    TlbStore = 3,
    /// Address error on load or instruction fetch.
    AddressLoad = 4,
    /// Address error on store.
    AddressStore = 5,
    /// Bus error on instruction fetch.
    BusFetch = 6,
    /// Bus error on data access.
    BusData = 7,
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
    /// Trap instruction condition met.
    Trap = 13,
}

impl Exception {
    /// Value of the 5-bit `ExcCode` field.
    pub const fn code(self) -> u32 {
        self as u32
    }
}
