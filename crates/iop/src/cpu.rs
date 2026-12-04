//! IOP register state, execution loop, load delay and exception entry.

use crate::{
    Bus, Cop0, Exception,
    cop0::{cause, reg, status},
};

const RESET_VECTOR: u32 = 0xbfc0_0000;
const VECTOR: u32 = 0x8000_0080;
const BOOTSTRAP_VECTOR: u32 = 0xbfc0_0180;
/// Upper half of `addiu $zero, $zero, index`, the delay slot of an IRX
/// import stub.
const IMPORT_STUB_SLOT: u32 = 0x2400;
/// Start of KSEG2, which is not mirrored onto physical memory.
const KSEG2: u32 = 0xc000_0000;
/// End of IOP RAM (physical), which reads without side effects.
const RAM_END: u32 = 0x0020_0000;
/// `beq $zero, $zero, .`: a branch to itself.
const BRANCH_TO_SELF: u32 = 0x1000_ffff;

/// A load whose result becomes visible one instruction late.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct DelayedLoad {
    pub(crate) reg: usize,
    pub(crate) value: u32,
}

/// The IOP CPU core.
#[derive(Debug, Clone)]
pub struct Iop {
    pub(crate) gpr: [u32; 32],
    pub(crate) hi: u32,
    pub(crate) lo: u32,
    pub(crate) pc: u32,
    pub(crate) next_pc: u32,
    pub(crate) current_pc: u32,
    pub(crate) in_delay_slot: bool,
    pub(crate) branch_pending: bool,
    /// Load issued by the previous instruction, committed after this one.
    pub(crate) in_flight: DelayedLoad,
    /// Load issued by the current instruction.
    pub(crate) next_load: DelayedLoad,
    /// Register written directly by the current instruction (0 = none).
    pub(crate) written: usize,
    pub(crate) cop0: Cop0,
    cycles: u64,
}

ps2_state::fields!(DelayedLoad { reg, value });
ps2_state::fields!(Iop {
    gpr,
    hi,
    lo,
    pc,
    next_pc,
    current_pc,
    in_delay_slot,
    branch_pending,
    in_flight,
    next_load,
    written,
    cop0,
    cycles,
});

impl Default for Iop {
    fn default() -> Self {
        Self::new()
    }
}

impl Iop {
    /// Creates a core in its power-on state.
    pub fn new() -> Self {
        Self {
            gpr: [0; 32],
            hi: 0,
            lo: 0,
            pc: RESET_VECTOR,
            next_pc: RESET_VECTOR + 4,
            current_pc: RESET_VECTOR,
            in_delay_slot: false,
            branch_pending: false,
            in_flight: DelayedLoad::default(),
            next_load: DelayedLoad::default(),
            written: 0,
            cop0: Cop0::default(),
            cycles: 0,
        }
    }

    /// Executes a single instruction.
    pub fn step<B: Bus>(&mut self, bus: &mut B) {
        if self.cop0.interrupt_pending() {
            self.current_pc = self.pc;
            self.in_delay_slot = self.branch_pending;
            self.raise(Exception::Interrupt);
        }

        self.in_flight = std::mem::take(&mut self.next_load);
        self.written = 0;
        let pc = self.pc;
        self.current_pc = pc;
        self.in_delay_slot = std::mem::take(&mut self.branch_pending);
        self.pc = self.next_pc;
        self.next_pc = self.next_pc.wrapping_add(4);

        if let Some(word) = self.load::<u32, B>(bus, pc) {
            self.execute(bus, word);
        }

        let load = self.in_flight;
        if load.reg != 0 && load.reg != self.written {
            self.gpr[load.reg] = load.value;
        }
        self.cycles += 1;
    }

    /// Skips up to `cycles` cycles if the core is spinning in a jump to
    /// itself with a `nop` delay slot (`j .` or `b .` in RAM, the kernel's
    /// idle loop) and no interrupt can be taken: then two steps leave every
    /// register as it was, and only the cycle count moves. Returns the
    /// cycles skipped, an even number (0 when not idle); stepping the rest
    /// one at a time gives exactly the state stepping all of them would.
    ///
    /// The caller guarantees that nothing outside the core changes its
    /// interrupt line meanwhile (the loop itself touches no device).
    pub fn skip_idle<B: Bus>(&mut self, bus: &mut B, cycles: u64) -> u64 {
        // The loop's jump, whether it runs next or its slot does.
        let head = if self.branch_pending { self.next_pc } else { self.pc };
        let addr = Self::translate(head);
        let position = if self.branch_pending {
            self.pc == head.wrapping_add(4)
        } else {
            self.next_pc == head.wrapping_add(4)
        };
        let idle = position
            && self.next_load.reg == 0
            && !self.cop0.interrupt_pending()
            && head % 4 == 0
            && addr < RAM_END - 4
            && bus.read32(addr + 4) == 0
            && {
                let word = bus.read32(addr);
                let jump_to_self = word >> 26 == 0x02
                    && (head.wrapping_add(4) & 0xf000_0000) | ((word & 0x03ff_ffff) << 2) == head;
                jump_to_self || word == BRANCH_TO_SELF
            };
        if !idle {
            return 0;
        }
        let skipped = cycles & !1;
        self.cycles += skipped;
        skipped
    }

    /// Executes `count` instructions.
    pub fn run<B: Bus>(&mut self, bus: &mut B, count: u64) {
        for _ in 0..count {
            self.step(bus);
        }
    }

    /// Address of the next instruction to execute.
    pub fn pc(&self) -> u32 {
        self.pc
    }

    /// Jumps to `addr` immediately, discarding pending branches and loads.
    pub fn set_pc(&mut self, addr: u32) {
        self.pc = addr;
        self.next_pc = addr.wrapping_add(4);
        self.branch_pending = false;
    }

    /// GPR `index`.
    pub fn gpr(&self, index: usize) -> u32 {
        self.gpr[index]
    }

    /// Sets GPR `index` (writes to `$zero` are ignored).
    pub fn set_gpr(&mut self, index: usize, value: u32) {
        if index != 0 {
            self.gpr[index] = value;
        }
    }

    /// `HI`.
    pub fn hi(&self) -> u32 {
        self.hi
    }

    /// `LO`.
    pub fn lo(&self) -> u32 {
        self.lo
    }

    /// System control coprocessor.
    pub fn cop0(&self) -> &Cop0 {
        &self.cop0
    }

    /// Mutable COP0, for the host and debuggers.
    pub fn cop0_mut(&mut self) -> &mut Cop0 {
        &mut self.cop0
    }

    /// Instructions executed since reset.
    pub fn cycles(&self) -> u64 {
        self.cycles
    }

    /// Drives the hardware interrupt line from the IOP INTC (`Cause.IP2`).
    pub fn set_interrupt(&mut self, active: bool) {
        let cause = self.cop0.cause();
        self.cop0.set_cause(if active { cause | cause::IP2 } else { cause & !cause::IP2 });
    }

    // ---- Helpers for the interpreter ----

    /// Writes a GPR immediately (cancelling an in-flight load to it).
    #[inline]
    pub(crate) fn set_reg(&mut self, index: usize, value: u32) {
        if index != 0 {
            self.gpr[index] = value;
            self.written = index;
        }
    }

    /// Schedules a register write after the next instruction.
    #[inline]
    pub(crate) fn delay_load(&mut self, index: usize, value: u32) {
        self.next_load = DelayedLoad { reg: index, value };
    }

    /// `rt` including a load still in flight, as `LWL`/`LWR` see it.
    pub(crate) fn reg_with_in_flight(&self, index: usize) -> u32 {
        if self.in_flight.reg == index && index != 0 {
            self.in_flight.value
        } else {
            self.gpr[index]
        }
    }

    /// `J`. A jump whose delay slot is `addiu $zero, $zero, index` is a
    /// call through an IRX import stub and is reported to
    /// [`Bus::import_call`] first (the check PCSX2 also uses).
    pub(crate) fn op_j<B: Bus>(&mut self, bus: &mut B, target: u32) {
        let delay_slot = bus.read32(Self::translate(self.pc));
        if delay_slot >> 16 == IMPORT_STUB_SLOT {
            // The callee also sees a load still in flight from before the J.
            let mut gpr = self.gpr;
            gpr[self.in_flight.reg] = self.in_flight.value;
            gpr[0] = 0;
            bus.import_call(Self::translate(self.current_pc), delay_slot as u16, &gpr);
        }
        self.jump(target);
    }

    #[inline]
    pub(crate) fn jump(&mut self, target: u32) {
        self.next_pc = target;
        self.branch_pending = true;
    }

    pub(crate) fn raise(&mut self, exception: Exception) {
        let mut cause =
            (self.cop0.cause() & !(cause::EXC_CODE | cause::BD)) | (exception.code() << 2);
        let epc = if self.in_delay_slot {
            cause |= cause::BD;
            self.current_pc.wrapping_sub(4)
        } else {
            self.current_pc
        };
        self.cop0.set(reg::EPC, epc);
        self.cop0.set_cause(cause);
        self.cop0.enter_exception();
        let vector = if self.cop0.status() & status::BEV != 0 { BOOTSTRAP_VECTOR } else { VECTOR };
        self.set_pc(vector);
    }

    pub(crate) fn raise_coprocessor_unusable(&mut self, n: u32) {
        let cause = (self.cop0.cause() & !cause::CE) | (n << cause::CE_SHIFT);
        self.cop0.set_cause(cause);
        self.raise(Exception::CoprocessorUnusable);
    }

    // ---- Memory ----

    #[inline]
    pub(crate) fn translate(vaddr: u32) -> u32 {
        if vaddr < KSEG2 { vaddr & 0x1fff_ffff } else { vaddr }
    }

    pub(crate) fn load<T: Access, B: Bus>(&mut self, bus: &mut B, vaddr: u32) -> Option<T> {
        if vaddr % T::SIZE != 0 {
            self.address_error(vaddr, Exception::AddressLoad);
            return None;
        }
        Some(T::read(bus, Self::translate(vaddr)))
    }

    pub(crate) fn store<T: Access, B: Bus>(&mut self, bus: &mut B, vaddr: u32, value: T) {
        if vaddr % T::SIZE != 0 {
            self.address_error(vaddr, Exception::AddressStore);
        } else if !self.cop0.cache_isolated() {
            T::write(bus, Self::translate(vaddr), value);
        }
    }

    fn address_error(&mut self, vaddr: u32, exception: Exception) {
        self.cop0.set(reg::BAD_VADDR, vaddr);
        self.raise(exception);
    }
}

/// An unsigned type the IOP can load or store.
pub(crate) trait Access: Copy {
    const SIZE: u32;
    fn read<B: Bus>(bus: &mut B, addr: u32) -> Self;
    fn write<B: Bus>(bus: &mut B, addr: u32, value: Self);
}

macro_rules! impl_access {
    ($ty:ty, $read:ident, $write:ident) => {
        impl Access for $ty {
            const SIZE: u32 = size_of::<$ty>() as u32;

            #[inline]
            fn read<B: Bus>(bus: &mut B, addr: u32) -> Self {
                bus.$read(addr)
            }

            #[inline]
            fn write<B: Bus>(bus: &mut B, addr: u32, value: Self) {
                bus.$write(addr, value);
            }
        }
    };
}

impl_access!(u8, read8, write8);
impl_access!(u16, read16, write16);
impl_access!(u32, read32, write32);
