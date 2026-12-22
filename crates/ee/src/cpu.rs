//! EE register state, execution loop and exception entry.

use crate::{
    Bus, Cop0, EeError, Exception, Fpu, FpuMut, Instruction,
    cop0::{cause, reg, status},
};

/// Size of the EE scratchpad RAM in bytes.
pub const SCRATCHPAD_SIZE: usize = 16 * 1024;

/// Slots of [`Ee::state`] holding the GPRs: GPR `n` is the doubleword pair
/// (low, high) at slots `2n` and `2n + 1`.
pub(crate) const GPR_SLOTS: usize = 64;
/// Slots of [`Ee::state`] holding `LO` (low doubleword, then `LO1`).
pub(crate) const LO_SLOT: usize = GPR_SLOTS;
/// Slots of [`Ee::state`] holding `HI` (low doubleword, then `HI1`).
pub(crate) const HI_SLOT: usize = LO_SLOT + 2;
/// First slot of [`Ee::state`] holding the FPU (see [`crate::fpu::FPU_SLOTS`]).
pub(crate) const FPU_SLOT: usize = HI_SLOT + 2;
/// Slots of [`Ee::state`] holding architectural registers.
pub(crate) const ARCH_SLOTS: usize = FPU_SLOT + crate::fpu::FPU_SLOTS;
/// Slots of [`Ee::state`] in all: the registers, then what compiled code
/// keeps (see `recompiler`).
pub(crate) const STATE_SLOTS: usize = ARCH_SLOTS + crate::recompiler::EXTRA_SLOTS;

/// Reset vector (BIOS entry point).
const RESET_VECTOR: u32 = 0xbfc0_0000;
/// Exception vector base when `Status.BEV` is clear.
const VECTOR_BASE: u32 = 0x8000_0000;
/// Exception vector base when `Status.BEV` is set (bootstrap).
const BOOTSTRAP_VECTOR_BASE: u32 = 0xbfc0_0200;
const COMMON_VECTOR_OFFSET: u32 = 0x180;
const INTERRUPT_VECTOR_OFFSET: u32 = 0x200;

/// The Emotion Engine CPU core.
///
/// Execution model: `pc` is the address of the next instruction to execute
/// and `next_pc` the one after it. Branches only rewrite `next_pc`, which
/// naturally yields one delay slot.
#[derive(Clone)]
pub struct Ee {
    /// The GPRs (see [`GPR_SLOTS`]), `LO`, `HI` and the FPU, followed by
    /// state of compiled code, as 64-bit slots that compiled blocks address
    /// directly.
    pub(crate) state: [u64; STATE_SLOTS],
    /// Funnel shift amount in bytes (0..=15), used by `QFSRV`.
    pub(crate) sa: u32,
    pub(crate) pc: u32,
    pub(crate) next_pc: u32,
    /// Address of the instruction currently executing.
    pub(crate) current_pc: u32,
    /// Whether the current instruction sits in a branch delay slot.
    pub(crate) in_delay_slot: bool,
    /// Set by a taken branch; the next instruction is its delay slot.
    pub(crate) branch_pending: bool,
    pub(crate) cop0: Cop0,
    pub(crate) scratchpad: Box<[u8; SCRATCHPAD_SIZE]>,
    /// CPCOND0 input line, tested by `BC0T`/`BC0F` (driven by the DMAC).
    pub(crate) cpcond0: bool,
    /// A syscall number (`$v1`, either sign) whose `SYSCALL` stops with
    /// [`EeError::SyscallTrap`] instead of running.
    pub(crate) syscall_trap: Option<i32>,
}

// The syscall trap is the host's (fast boot), not the machine's.
ps2_state::fields!(Ee {
    state,
    sa,
    pc,
    next_pc,
    current_pc,
    in_delay_slot,
    branch_pending,
    cop0,
    scratchpad,
    cpcond0,
});

impl Default for Ee {
    fn default() -> Self {
        Self::new()
    }
}

impl Ee {
    /// Creates a core in its power-on state.
    pub fn new() -> Self {
        let mut state = [0; STATE_SLOTS];
        state[FPU_SLOT + crate::fpu::FCR31] = u64::from(crate::fpu::FCR31_RESET_VALUE);
        Self {
            state,
            sa: 0,
            pc: RESET_VECTOR,
            next_pc: RESET_VECTOR.wrapping_add(4),
            current_pc: RESET_VECTOR,
            in_delay_slot: false,
            branch_pending: false,
            cop0: Cop0::default(),
            scratchpad: Box::new([0; SCRATCHPAD_SIZE]),
            cpcond0: false,
            syscall_trap: None,
        }
    }

    /// Restores the power-on state.
    pub fn reset(&mut self) {
        *self = Self::new();
    }

    /// Executes a single instruction.
    ///
    /// On error the program counter is left pointing at the offending
    /// instruction so the host can inspect or report it.
    ///
    /// Always inlined: it is the body of every execution loop (the
    /// interpreter's and the recompiler's fallback), and each loop runs
    /// fastest with its own copy.
    #[inline(always)]
    pub fn step<B: Bus>(&mut self, bus: &mut B) -> Result<(), EeError> {
        if self.cop0.cycle >= self.cop0.next_event && self.cop0.service() {
            self.current_pc = self.pc;
            self.in_delay_slot = self.branch_pending;
            self.raise(Exception::Interrupt);
        }

        let pc = self.pc;
        self.current_pc = pc;
        self.in_delay_slot = std::mem::take(&mut self.branch_pending);
        self.pc = self.next_pc;
        self.next_pc = self.pc.wrapping_add(4);

        if let Some(word) = self.load::<u32, B>(bus, pc) {
            if let Err(error) = self.execute(bus, Instruction(word)) {
                // Unimplemented instructions fail before touching state, so
                // the pre-step state can be rebuilt from what step derived.
                self.next_pc = self.pc;
                self.pc = self.current_pc;
                self.branch_pending = self.in_delay_slot;
                return Err(error);
            }
        }

        self.cop0.cycle += 1;
        Ok(())
    }

    /// Executes up to `count` instructions, stopping at the first error.
    pub fn run<B: Bus>(&mut self, bus: &mut B, count: u64) -> Result<(), EeError> {
        (0..count).try_for_each(|_| self.step(bus))
    }

    /// Whether the next instruction is a branch delay slot (execution
    /// then continues at the branch target, not after [`Ee::pc`]).
    pub fn in_branch_delay(&self) -> bool {
        self.branch_pending
    }

    /// Address of the next instruction to execute.
    pub fn pc(&self) -> u32 {
        self.pc
    }

    /// Stops the next `SYSCALL` of `number` (`$v1`, either sign) before it
    /// runs, with [`EeError::SyscallTrap`]; `None` lets every syscall run.
    pub fn trap_syscall(&mut self, number: Option<i32>) {
        self.syscall_trap = number;
    }

    /// The syscall [`Ee::trap_syscall`] stops at, if any.
    pub fn syscall_trap(&self) -> Option<i32> {
        self.syscall_trap
    }

    /// Jumps to `addr` immediately, discarding any pending branch (e.g. to
    /// start an ELF at its entry point).
    pub fn set_pc(&mut self, addr: u32) {
        self.pc = addr;
        self.next_pc = addr.wrapping_add(4);
        self.branch_pending = false;
    }

    /// Full 128-bit value of GPR `index`.
    pub fn gpr(&self, index: usize) -> u128 {
        self.gpr128(index)
    }

    /// Sets GPR `index` (writes to `$zero` are ignored).
    pub fn set_gpr(&mut self, index: usize, value: u128) {
        self.set_gpr128(index, value);
    }

    /// The 128-bit `HI` register (`HI1` is the upper doubleword).
    pub fn hi(&self) -> u128 {
        self.pair(HI_SLOT)
    }

    /// The 128-bit `LO` register (`LO1` is the upper doubleword).
    pub fn lo(&self) -> u128 {
        self.pair(LO_SLOT)
    }

    /// Sets `HI` (and `HI1`).
    pub fn set_hi(&mut self, value: u128) {
        self.set_pair(HI_SLOT, value);
    }

    /// Sets `LO` (and `LO1`).
    pub fn set_lo(&mut self, value: u128) {
        self.set_pair(LO_SLOT, value);
    }

    /// The 128-bit value in slots `slot` (low) and `slot + 1` (high).
    #[inline]
    fn pair(&self, slot: usize) -> u128 {
        (u128::from(self.state[slot + 1]) << 64) | u128::from(self.state[slot])
    }

    #[inline]
    fn set_pair(&mut self, slot: usize, value: u128) {
        self.state[slot] = value as u64;
        self.state[slot + 1] = (value >> 64) as u64;
    }

    /// The `SA` shift amount register, in bytes.
    pub fn sa(&self) -> u32 {
        self.sa
    }

    /// System control coprocessor.
    pub fn cop0(&self) -> &Cop0 {
        &self.cop0
    }

    /// Mutable access to COP0, for the host and debuggers.
    pub fn cop0_mut(&mut self) -> &mut Cop0 {
        &mut self.cop0
    }

    /// Floating point unit.
    #[inline]
    pub fn fpu(&self) -> Fpu<'_> {
        let slots = &self.state[FPU_SLOT..ARCH_SLOTS];
        Fpu::new(slots.try_into().expect("the FPU's slots"))
    }

    /// Mutable access to the FPU, for the host and debuggers.
    #[inline]
    pub fn fpu_mut(&mut self) -> FpuMut<'_> {
        let slots = &mut self.state[FPU_SLOT..ARCH_SLOTS];
        FpuMut::new(slots.try_into().expect("the FPU's slots"))
    }

    /// Scratchpad RAM contents.
    pub fn scratchpad(&self) -> &[u8; SCRATCHPAD_SIZE] {
        &self.scratchpad
    }

    /// Mutable scratchpad RAM, e.g. for DMA transfers.
    pub fn scratchpad_mut(&mut self) -> &mut [u8; SCRATCHPAD_SIZE] {
        &mut self.scratchpad
    }

    /// EE cycles since reset: one per instruction executed, plus the
    /// cycles idle loops skipped ([`Ee::skip_to`]).
    pub fn cycles(&self) -> u64 {
        self.cop0.cycle
    }

    /// Moves the clock forward to `cycle` without executing anything, as
    /// if the current idle loop had run until then. Stops early at the
    /// next COP0 event (a `Count`/`Compare` match or a pending interrupt),
    /// which is then taken at the right time.
    pub fn skip_to(&mut self, cycle: u64) {
        self.cop0.cycle = self.cop0.cycle.max(cycle.min(self.cop0.next_event));
    }

    /// The cycle of the next COP0 event: a `Count`/`Compare` match, or now
    /// if interrupts are to be looked at.
    pub fn next_event(&self) -> u64 {
        self.cop0.next_event
    }

    /// The GPRs, `LO`, `HI` and the FPU's registers, to compare two
    /// moments.
    pub fn registers(&self) -> &[u64] {
        &self.state[..ARCH_SLOTS]
    }

    /// Drives the INT0 line (interrupt controller, `Cause.IP2`).
    pub fn set_int0(&mut self, active: bool) {
        self.cop0.set_pending(cause::IP2, active);
    }

    /// Drives the INT1 line (DMA controller, `Cause.IP3`).
    pub fn set_int1(&mut self, active: bool) {
        self.cop0.set_pending(cause::IP3, active);
    }

    /// Drives the CPCOND0 line tested by `BC0T`/`BC0F`.
    pub fn set_cpcond0(&mut self, active: bool) {
        self.cpcond0 = active;
    }

    // ---- Register helpers used by the interpreter ----

    /// Full 128-bit value of a GPR.
    #[inline]
    pub(crate) fn gpr128(&self, index: usize) -> u128 {
        u128::from(self.state[2 * index]) | (u128::from(self.state[2 * index + 1]) << 64)
    }

    #[inline]
    pub(crate) fn gpr64(&self, index: usize) -> u64 {
        self.state[2 * index]
    }

    #[inline]
    pub(crate) fn gpr32(&self, index: usize) -> u32 {
        self.state[2 * index] as u32
    }

    /// Writes the low doubleword of a GPR, preserving the upper one.
    #[inline]
    pub(crate) fn set_gpr64(&mut self, index: usize, value: u64) {
        if index != 0 {
            self.state[2 * index] = value;
        }
    }

    /// Writes a sign-extended word into the low doubleword of a GPR.
    #[inline]
    pub(crate) fn set_gpr32(&mut self, index: usize, value: u32) {
        self.set_gpr64(index, sign_extend32(value));
    }

    #[inline]
    pub(crate) fn set_gpr128(&mut self, index: usize, value: u128) {
        if index != 0 {
            self.state[2 * index] = value as u64;
            self.state[2 * index + 1] = (value >> 64) as u64;
        }
    }

    // ---- Control flow ----

    /// Schedules a jump to `target` after the delay slot.
    #[inline]
    pub(crate) fn jump(&mut self, target: u32) {
        self.next_pc = target;
        self.branch_pending = true;
    }

    /// Conditional PC-relative branch with a delay slot.
    #[inline]
    pub(crate) fn branch(&mut self, taken: bool, instruction: Instruction) {
        if taken {
            self.jump(self.pc.wrapping_add(instruction.branch_offset()));
        }
    }

    /// "Likely" branch: the delay slot is nullified when not taken.
    #[inline]
    pub(crate) fn branch_likely(&mut self, taken: bool, instruction: Instruction) {
        if taken {
            self.branch(true, instruction);
        } else {
            self.pc = self.next_pc;
            self.next_pc = self.next_pc.wrapping_add(4);
        }
    }

    // ---- Exceptions ----

    /// Enters a level 1 exception handler.
    pub(crate) fn raise(&mut self, exception: Exception) {
        let status = self.cop0.status();
        let mut cause = (self.cop0.cause() & !cause::EXC_CODE) | (exception.code() << 2);

        if status & status::EXL == 0 {
            let epc = if self.in_delay_slot {
                cause |= cause::BD;
                self.current_pc.wrapping_sub(4)
            } else {
                cause &= !cause::BD;
                self.current_pc
            };
            self.cop0.set(reg::EPC, epc);
        }

        self.cop0.set_cause(cause);
        self.cop0.set_status(status | status::EXL);

        let base = if status & status::BEV != 0 { BOOTSTRAP_VECTOR_BASE } else { VECTOR_BASE };
        let offset = match exception {
            Exception::Interrupt => INTERRUPT_VECTOR_OFFSET,
            _ => COMMON_VECTOR_OFFSET,
        };
        self.set_pc(base.wrapping_add(offset));
    }

    /// Raises a coprocessor-unusable exception for coprocessor `n`.
    pub(crate) fn raise_coprocessor_unusable(&mut self, n: u32) {
        let cause = (self.cop0.cause() & !cause::CE) | (n << cause::CE_SHIFT);
        self.cop0.set_cause(cause);
        self.raise(Exception::CoprocessorUnusable);
    }

    /// Returns `true` if coprocessor `n` is usable, raising otherwise.
    pub(crate) fn require_coprocessor(&mut self, n: u32) -> bool {
        let usable = self.cop0.coprocessor_usable(n);
        if !usable {
            self.raise_coprocessor_unusable(n);
        }
        usable
    }

    /// Builds the error returned for instructions not emulated yet.
    pub(crate) fn unimplemented(&self, instruction: Instruction, name: &'static str) -> EeError {
        EeError::Unimplemented { pc: self.current_pc, opcode: instruction.0, name }
    }
}

impl std::fmt::Debug for Ee {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Ee")
            .field("pc", &format_args!("{:#010x}", self.pc))
            .field("next_pc", &format_args!("{:#010x}", self.next_pc))
            .field("gpr", &std::array::from_fn::<u128, 32, _>(|n| self.gpr128(n)))
            .field("hi", &self.hi())
            .field("lo", &self.lo())
            .field("sa", &self.sa)
            .field("cop0", &self.cop0)
            .field("fpu", &self.fpu())
            .field("cycles", &self.cop0.cycle)
            .finish_non_exhaustive()
    }
}

/// Sign-extends a word to a doubleword.
#[inline]
pub(crate) const fn sign_extend32(value: u32) -> u64 {
    value as i32 as i64 as u64
}
