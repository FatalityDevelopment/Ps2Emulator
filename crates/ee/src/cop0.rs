//! COP0: system control coprocessor.

/// COP0 register numbers.
pub mod reg {
    /// TLB index for `TLBWI`/`TLBR`, probe result of `TLBP`.
    pub const INDEX: usize = 0;
    /// Pseudo-random TLB index for `TLBWR`.
    pub const RANDOM: usize = 1;
    /// Even page mapping.
    pub const ENTRY_LO0: usize = 2;
    /// Odd page mapping.
    pub const ENTRY_LO1: usize = 3;
    /// Page table pointer and bad VPN2.
    pub const CONTEXT: usize = 4;
    /// Page size mask.
    pub const PAGE_MASK: usize = 5;
    /// Number of wired TLB entries.
    pub const WIRED: usize = 6;
    /// Faulting virtual address.
    pub const BAD_VADDR: usize = 8;
    /// Cycle counter.
    pub const COUNT: usize = 9;
    /// VPN2 and ASID.
    pub const ENTRY_HI: usize = 10;
    /// Timer compare value.
    pub const COMPARE: usize = 11;
    /// Processor status.
    pub const STATUS: usize = 12;
    /// Exception cause.
    pub const CAUSE: usize = 13;
    /// Exception return address.
    pub const EPC: usize = 14;
    /// Processor revision.
    pub const PRID: usize = 15;
    /// Cache and bus configuration.
    pub const CONFIG: usize = 16;
    /// Faulting physical address.
    pub const BAD_PADDR: usize = 23;
    /// Debug (breakpoint) control.
    pub const DEBUG: usize = 24;
    /// Performance counter control.
    pub const PERF: usize = 25;
    /// Cache tag low.
    pub const TAG_LO: usize = 28;
    /// Cache tag high.
    pub const TAG_HI: usize = 29;
    /// Level 2 exception return address.
    pub const ERROR_EPC: usize = 30;
}

/// `Status` register bits.
pub(crate) mod status {
    pub(crate) const IE: u32 = 1 << 0;
    pub(crate) const EXL: u32 = 1 << 1;
    pub(crate) const ERL: u32 = 1 << 2;
    pub(crate) const KSU: u32 = 0b11 << 3;
    pub(crate) const IM2: u32 = 1 << 10;
    pub(crate) const IM3: u32 = 1 << 11;
    pub(crate) const IM7: u32 = 1 << 15;
    pub(crate) const EIE: u32 = 1 << 16;
    pub(crate) const EDI: u32 = 1 << 17;
    pub(crate) const BEV: u32 = 1 << 22;
    pub(crate) const CU0: u32 = 1 << 28;
    pub(crate) const CU1: u32 = 1 << 29;
    pub(crate) const CU2: u32 = 1 << 30;
}

/// `Cause` register bits.
pub(crate) mod cause {
    pub(crate) const EXC_CODE: u32 = 0x1f << 2;
    /// INT0: interrupt controller (INTC).
    pub(crate) const IP2: u32 = 1 << 10;
    /// INT1: DMA controller (DMAC).
    pub(crate) const IP3: u32 = 1 << 11;
    /// COUNT == COMPARE timer interrupt.
    pub(crate) const IP7: u32 = 1 << 15;
    pub(crate) const CE_SHIFT: u32 = 28;
    pub(crate) const CE: u32 = 0b11 << CE_SHIFT;
    pub(crate) const BD: u32 = 1 << 31;
}

/// Number of entries in the joint TLB.
pub const TLB_ENTRIES: usize = 48;

const STATUS_RESET: u32 = status::CU0 | status::CU1 | status::CU2 | status::BEV | status::ERL;
const PRID_R5900: u32 = 0x2e20;
const CONFIG_RESET: u32 = 0x440;

/// One joint-TLB entry as written by `TLBWI`/`TLBWR`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TlbEntry {
    /// `PageMask` at write time.
    pub page_mask: u32,
    /// `EntryHi` at write time.
    pub entry_hi: u32,
    /// `EntryLo0` at write time.
    pub entry_lo0: u32,
    /// `EntryLo1` at write time.
    pub entry_lo1: u32,
}

impl TlbEntry {
    const GLOBAL: u32 = 1;
    const ASID_MASK: u32 = 0xff;

    /// Whether this entry maps `entry_hi`'s VPN2 for its ASID.
    fn matches(&self, entry_hi: u32) -> bool {
        let vpn2_mask = !(self.page_mask | 0x1fff);
        let global = self.entry_lo0 & self.entry_lo1 & Self::GLOBAL != 0;
        let same_vpn2 = (self.entry_hi ^ entry_hi) & vpn2_mask == 0;
        let same_asid = (self.entry_hi ^ entry_hi) & Self::ASID_MASK == 0;
        same_vpn2 && (global || same_asid)
    }
}

/// COP0 register file, TLB and the EE cycle counter.
///
/// The TLB contents are stored and can be read back/probed, but address
/// translation currently uses a fixed mapping (see `Ee::translate`).
///
/// `Count` is not ticked per instruction: it is derived from the cycle
/// counter, and the cycle at which it next equals `Compare` is precomputed.
/// `Ee::step` therefore only compares `cycle` with `next_event`; any write
/// that may change interrupt state resets `next_event` so the next step
/// re-evaluates interrupts ([`Cop0::service`]).
#[derive(Debug, Clone)]
pub struct Cop0 {
    regs: [u32; 32],
    tlb: [TlbEntry; TLB_ENTRIES],
    /// EE cycles (instructions) executed since reset.
    pub(crate) cycle: u64,
    /// `Count` = low 32 bits of `cycle` + `count_offset`.
    count_offset: u32,
    /// Cycle at which `Count` next equals `Compare`.
    compare_cycle: u64,
    /// Cycle at which `Ee::step` must call [`Cop0::service`].
    pub(crate) next_event: u64,
}

ps2_state::fields!(TlbEntry { page_mask, entry_hi, entry_lo0, entry_lo1 });
ps2_state::fields!(Cop0 { regs, tlb, cycle, count_offset, compare_cycle, next_event });

impl Default for Cop0 {
    fn default() -> Self {
        let mut cop0 = Self {
            regs: [0; 32],
            tlb: [TlbEntry::default(); TLB_ENTRIES],
            cycle: 0,
            count_offset: 0,
            compare_cycle: 0,
            next_event: 0,
        };
        cop0.reset();
        cop0
    }
}

impl Cop0 {
    /// Restores the power-on state.
    pub fn reset(&mut self) {
        self.regs = [0; 32];
        self.tlb = [TlbEntry::default(); TLB_ENTRIES];
        self.regs[reg::STATUS] = STATUS_RESET;
        self.regs[reg::PRID] = PRID_R5900;
        self.regs[reg::CONFIG] = CONFIG_RESET;
        self.regs[reg::RANDOM] = (TLB_ENTRIES - 1) as u32;
        (self.cycle, self.count_offset) = (0, 0);
        self.reschedule_compare();
        self.next_event = 0;
    }

    /// Reads a register as seen by `MFC0`.
    pub fn read(&self, index: usize) -> u32 {
        match index {
            reg::COUNT => self.count(),
            _ => self.regs[index],
        }
    }

    /// Writes a register as `MTC0` does, honouring side effects.
    pub fn write(&mut self, index: usize, value: u32) {
        match index {
            reg::RANDOM | reg::PRID | reg::BAD_VADDR => {}
            reg::COUNT => {
                self.count_offset = value.wrapping_sub(self.cycle as u32);
                self.reschedule_compare();
            }
            reg::COMPARE => {
                self.regs[reg::CAUSE] &= !cause::IP7;
                self.regs[index] = value;
                self.reschedule_compare();
            }
            reg::WIRED => {
                self.regs[index] = value % TLB_ENTRIES as u32;
                self.regs[reg::RANDOM] = (TLB_ENTRIES - 1) as u32;
            }
            _ => self.regs[index] = value,
        }
        self.next_event = 0;
    }

    /// Writes a register bypassing `MTC0` restrictions (for the core itself).
    pub(crate) fn set(&mut self, index: usize, value: u32) {
        self.regs[index] = value;
        self.next_event = 0;
    }

    /// Current `Count`.
    #[inline]
    fn count(&self) -> u32 {
        (self.cycle as u32).wrapping_add(self.count_offset)
    }

    /// Recomputes when `Count` next reaches `Compare` (a full 2^32 cycles
    /// away when they are equal now, since the match fires on increment).
    fn reschedule_compare(&mut self) {
        let delta = self.regs[reg::COMPARE].wrapping_sub(self.count());
        let delta = if delta == 0 { 1 << 32 } else { u64::from(delta) };
        self.compare_cycle = self.cycle + delta;
    }

    /// Applies a due `Count == Compare` match and schedules the next check.
    /// Returns whether an interrupt should be taken now.
    #[cold]
    #[inline(never)]
    pub(crate) fn service(&mut self) -> bool {
        if self.cycle >= self.compare_cycle {
            self.regs[reg::CAUSE] |= cause::IP7;
            self.compare_cycle += 1 << 32;
        }
        self.next_event = self.compare_cycle;
        self.interrupt_pending()
    }

    /// Current `Status` value.
    pub fn status(&self) -> u32 {
        self.regs[reg::STATUS]
    }

    /// Current `Cause` value.
    pub fn cause(&self) -> u32 {
        self.regs[reg::CAUSE]
    }

    pub(crate) fn set_status(&mut self, value: u32) {
        self.regs[reg::STATUS] = value;
        self.next_event = 0;
    }

    pub(crate) fn set_cause(&mut self, value: u32) {
        self.regs[reg::CAUSE] = value;
        self.next_event = 0;
    }

    /// Sets or clears an interrupt-pending bit in `Cause`. A line that
    /// stays as it is leaves the next check alone: the host drives the
    /// lines every few hundred cycles, nearly always unchanged.
    pub(crate) fn set_pending(&mut self, bit: u32, active: bool) {
        let cause = self.cause();
        let updated = if active { cause | bit } else { cause & !bit };
        if updated != cause {
            self.set_cause(updated);
        }
    }

    /// Runs a check that is due ([`Cop0::service`]) without taking an
    /// interrupt. Returns whether one is to be taken: the next `Ee::step`
    /// then checks again and takes it.
    #[inline]
    pub(crate) fn settle(&mut self) -> bool {
        if self.cycle < self.next_event {
            return false;
        }
        let take = self.service();
        if take {
            self.next_event = 0;
        }
        take
    }

    /// Whether the CPU is in kernel mode (KSU = 0, or EXL/ERL set).
    pub fn is_kernel_mode(&self) -> bool {
        let status = self.status();
        status & (status::EXL | status::ERL) != 0 || status & status::KSU == 0
    }

    /// Whether coprocessor `n` may be used in the current mode.
    pub(crate) fn coprocessor_usable(&self, n: u32) -> bool {
        let enabled = self.status() & (status::CU0 << n) != 0;
        enabled || (n == 0 && self.is_kernel_mode())
    }

    /// Whether a pending, unmasked interrupt should be taken now.
    pub(crate) fn interrupt_pending(&self) -> bool {
        let status = self.status();
        let enabled = status & (status::IE | status::EIE) == (status::IE | status::EIE)
            && status & (status::EXL | status::ERL) == 0;
        let lines = status::IM2 | status::IM3 | status::IM7;
        enabled && (status & self.cause() & lines) != 0
    }

    /// `TLBR`: loads the entry selected by `Index` into the COP0 registers.
    pub(crate) fn tlb_read(&mut self) {
        let entry = self.tlb[self.index()];
        self.regs[reg::PAGE_MASK] = entry.page_mask;
        self.regs[reg::ENTRY_HI] = entry.entry_hi;
        self.regs[reg::ENTRY_LO0] = entry.entry_lo0;
        self.regs[reg::ENTRY_LO1] = entry.entry_lo1;
    }

    /// `TLBWI`: writes the COP0 registers to the entry selected by `Index`.
    pub(crate) fn tlb_write_indexed(&mut self) {
        self.tlb_write(self.index());
    }

    /// `TLBWR`: writes the COP0 registers to the entry selected by `Random`.
    pub(crate) fn tlb_write_random(&mut self) {
        let slot = self.regs[reg::RANDOM] as usize;
        self.tlb_write(slot);
        let wired = self.regs[reg::WIRED];
        self.regs[reg::RANDOM] = if self.regs[reg::RANDOM] <= wired {
            (TLB_ENTRIES - 1) as u32
        } else {
            self.regs[reg::RANDOM] - 1
        };
    }

    /// `TLBP`: searches the TLB for `EntryHi`, setting `Index` (bit 31 = miss).
    pub(crate) fn tlb_probe(&mut self) {
        let entry_hi = self.regs[reg::ENTRY_HI];
        self.regs[reg::INDEX] = self
            .tlb
            .iter()
            .position(|entry| entry.matches(entry_hi))
            .map_or(1 << 31, |slot| slot as u32);
    }

    /// TLB contents, for debuggers and save states.
    pub fn tlb(&self) -> &[TlbEntry; TLB_ENTRIES] {
        &self.tlb
    }

    fn index(&self) -> usize {
        (self.regs[reg::INDEX] & 0x3f) as usize % TLB_ENTRIES
    }

    fn tlb_write(&mut self, slot: usize) {
        self.tlb[slot] = TlbEntry {
            page_mask: self.regs[reg::PAGE_MASK],
            entry_hi: self.regs[reg::ENTRY_HI],
            entry_lo0: self.regs[reg::ENTRY_LO0],
            entry_lo1: self.regs[reg::ENTRY_LO1],
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reset_state_matches_hardware() {
        let cop0 = Cop0::default();
        assert_eq!(cop0.status(), 0x7040_0004);
        assert_eq!(cop0.read(reg::PRID), 0x2e20);
        assert!(cop0.is_kernel_mode());
    }

    #[test]
    fn timer_interrupt_fires_when_count_reaches_compare() {
        let mut cop0 = Cop0::default();
        cop0.write(reg::COMPARE, 10);
        cop0.cycle = 9;
        cop0.service();
        assert_eq!(cop0.read(reg::COUNT), 9);
        assert_eq!(cop0.cause() & cause::IP7, 0);
        assert_eq!(cop0.next_event, 10);
        cop0.cycle = 10;
        cop0.service();
        assert_ne!(cop0.cause() & cause::IP7, 0);
        cop0.write(reg::COMPARE, 20);
        assert_eq!(cop0.cause() & cause::IP7, 0);
    }

    #[test]
    fn count_writes_rebase_the_derived_counter() {
        let mut cop0 = Cop0 { cycle: 1000, ..Cop0::default() };
        cop0.write(reg::COUNT, 5);
        cop0.write(reg::COMPARE, 8);
        cop0.cycle = 1002;
        assert_eq!(cop0.read(reg::COUNT), 7);
        cop0.service();
        assert_eq!(cop0.next_event, 1003, "COUNT reaches 8 at cycle 1003");
    }

    #[test]
    fn tlb_probe_finds_written_entry() {
        let mut cop0 = Cop0::default();
        cop0.write(reg::INDEX, 5);
        cop0.write(reg::ENTRY_HI, 0x7000_0000);
        cop0.write(reg::ENTRY_LO0, 1);
        cop0.write(reg::ENTRY_LO1, 1);
        cop0.tlb_write_indexed();
        cop0.write(reg::INDEX, 0);
        cop0.tlb_probe();
        assert_eq!(cop0.read(reg::INDEX), 5);

        cop0.write(reg::ENTRY_HI, 0x1000_0000);
        cop0.tlb_probe();
        assert_eq!(cop0.read(reg::INDEX), 1 << 31);
    }
}
