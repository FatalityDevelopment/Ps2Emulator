//! Observing the EE's bus accesses, for debugger watchpoints.
//!
//! [`System::step_observed`](crate::System::step_observed) runs one EE
//! instruction through [`Observed`], a [`Bus`] that forwards every access
//! to the [`SystemBus`] and reports it to an [`AccessObserver`]. It is a
//! separate path from [`System::step`](crate::System::step) and
//! [`System::run`](crate::System::run), which never see an observer.
//!
//! Only accesses the EE core makes on the bus are seen: the scratchpad is
//! inside the core, and DMA moves data without the core.

use ps2_ee::Bus;
use ps2_vu::{Vu, Vu1Request, VuMemory};

use crate::SystemBus;

/// Told about each EE bus access at a physical address. `size` is in
/// bytes (1, 2, 4, 8 or 16) and `value` is the data read or written,
/// zero-extended.
pub trait AccessObserver {
    /// A load read `value` from `addr`.
    fn read(&mut self, addr: u32, size: u8, value: u128);
    /// A store wrote `value` to `addr`.
    fn write(&mut self, addr: u32, size: u8, value: u128);
}

/// The system bus seen through an [`AccessObserver`].
pub(crate) struct Observed<'a, O> {
    pub(crate) bus: &'a mut SystemBus,
    pub(crate) observer: &'a mut O,
}

macro_rules! observed_access {
    ($read:ident, $write:ident, $ty:ty) => {
        fn $read(&mut self, addr: u32) -> $ty {
            let value = self.bus.$read(addr);
            self.observer.read(addr, size_of::<$ty>() as u8, u128::from(value));
            value
        }

        fn $write(&mut self, addr: u32, value: $ty) {
            self.bus.$write(addr, value);
            self.observer.write(addr, size_of::<$ty>() as u8, u128::from(value));
        }
    };
}

impl<O: AccessObserver> Bus for Observed<'_, O> {
    observed_access!(read8, write8, u8);
    observed_access!(read16, write16, u16);
    observed_access!(read32, write32, u32);
    observed_access!(read64, write64, u64);
    observed_access!(read128, write128, u128);

    fn vu0(&mut self) -> Option<(&mut Vu, &mut VuMemory)> {
        self.bus.vu0()
    }

    fn vu1_request(&mut self, request: Vu1Request) {
        self.bus.vu1_request(request);
    }

    // `ram` stays `None`: direct RAM access would bypass the observer.

    fn code_page(&self, addr: u32) -> Option<usize> {
        self.bus.code_page(addr)
    }

    fn watch_code_line(&mut self, line: usize) {
        self.bus.watch_code_line(line);
    }

    fn take_written_code_line(&mut self) -> Option<usize> {
        self.bus.take_written_code_line()
    }
}
