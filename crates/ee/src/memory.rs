//! Virtual memory access: translation, scratchpad and alignment checks.

use crate::{Bus, Ee, Exception, cop0::reg};

/// Base virtual address of the scratchpad mapping.
pub(crate) const SCRATCHPAD_BASE: u32 = 0x7000_0000;
/// Base of the 32 KiB KSEG3 window the BIOS kernel maps for its own data.
const KERNEL_WINDOW_BASE: u32 = 0xffff_8000;
/// Main RAM backing [`KERNEL_WINDOW_BASE`] (TLB entry 1 as set by the BIOS).
const KERNEL_WINDOW_PHYS: u32 = 0x0007_8000;
/// Mask applied to KSEG0/KSEG1 and the fixed KUSEG mapping.
const PHYSICAL_MASK: u32 = 0x1fff_ffff;

/// Where a virtual address resolves to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Target {
    /// Offset into the EE scratchpad.
    Scratchpad(usize),
    /// Physical address on the system bus.
    Physical(u32),
}

/// An unsigned integer type the EE can load or store.
pub(crate) trait Access: Copy + Default {
    const SIZE: usize;

    fn read<B: Bus>(bus: &mut B, addr: u32) -> Self;
    fn write<B: Bus>(bus: &mut B, addr: u32, value: Self);
    fn from_le_slice(bytes: &[u8]) -> Self;
    fn write_le_slice(self, bytes: &mut [u8]);
}

macro_rules! impl_access {
    ($ty:ty, $read:ident, $write:ident) => {
        impl Access for $ty {
            const SIZE: usize = size_of::<$ty>();

            #[inline]
            fn read<B: Bus>(bus: &mut B, addr: u32) -> Self {
                bus.$read(addr)
            }

            #[inline]
            fn write<B: Bus>(bus: &mut B, addr: u32, value: Self) {
                bus.$write(addr, value);
            }

            #[inline]
            fn from_le_slice(bytes: &[u8]) -> Self {
                <$ty>::from_le_bytes(bytes.try_into().expect("slice length matches type size"))
            }

            #[inline]
            fn write_le_slice(self, bytes: &mut [u8]) {
                bytes.copy_from_slice(&self.to_le_bytes());
            }
        }
    };
}

impl_access!(u8, read8, write8);
impl_access!(u16, read16, write16);
impl_access!(u32, read32, write32);
impl_access!(u64, read64, write64);
impl_access!(u128, read128, write128);

impl Ee {
    /// Translates a virtual address.
    ///
    /// The TLB is not consulted yet. Instead, the mapping the BIOS kernel
    /// installs is approximated with fixed rules:
    /// - `0x7000_0000..0x8000_0000` maps the 16 KiB scratchpad (mirrored);
    /// - `0xffff_8000..` maps main RAM `0x7_8000..0x8_0000`, where the
    ///   kernel keeps its exception context;
    /// - every other address is masked to 29 bits, which covers KSEG0/KSEG1
    ///   and the cached/uncached/accelerated KUSEG mirrors of main RAM.
    pub(crate) fn translate(&self, vaddr: u32) -> Target {
        if vaddr & 0xf000_0000 == SCRATCHPAD_BASE {
            Target::Scratchpad((vaddr as usize) & (crate::SCRATCHPAD_SIZE - 1))
        } else if vaddr >= KERNEL_WINDOW_BASE {
            Target::Physical(vaddr - KERNEL_WINDOW_BASE + KERNEL_WINDOW_PHYS)
        } else {
            Target::Physical(vaddr & PHYSICAL_MASK)
        }
    }

    /// Loads a `T` from `vaddr`, raising an address error if misaligned.
    pub(crate) fn load<T: Access, B: Bus>(&mut self, bus: &mut B, vaddr: u32) -> Option<T> {
        if !self.check_alignment::<T>(vaddr, Exception::AddressLoad) {
            return None;
        }
        Some(match self.translate(vaddr) {
            Target::Scratchpad(offset) => T::from_le_slice(&self.scratchpad[offset..][..T::SIZE]),
            Target::Physical(paddr) => T::read(bus, paddr),
        })
    }

    /// Stores a `T` to `vaddr`, raising an address error if misaligned.
    pub(crate) fn store<T: Access, B: Bus>(&mut self, bus: &mut B, vaddr: u32, value: T) -> bool {
        if !self.check_alignment::<T>(vaddr, Exception::AddressStore) {
            return false;
        }
        match self.translate(vaddr) {
            Target::Scratchpad(offset) => {
                value.write_le_slice(&mut self.scratchpad[offset..][..T::SIZE]);
            }
            Target::Physical(paddr) => T::write(bus, paddr, value),
        }
        true
    }

    fn check_alignment<T: Access>(&mut self, vaddr: u32, exception: Exception) -> bool {
        if vaddr as usize % T::SIZE == 0 {
            return true;
        }
        self.cop0.set(reg::BAD_VADDR, vaddr);
        self.raise(exception);
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn translates_fixed_segments() {
        let ee = Ee::new();
        assert_eq!(ee.translate(0x8000_1000), Target::Physical(0x1000));
        assert_eq!(ee.translate(0xbfc0_0000), Target::Physical(0x1fc0_0000));
        assert_eq!(ee.translate(0x2010_0000), Target::Physical(0x0010_0000));
        assert_eq!(ee.translate(0x7000_3ff0), Target::Scratchpad(0x3ff0));
        assert_eq!(ee.translate(0x7000_4000), Target::Scratchpad(0));
        assert_eq!(ee.translate(0xffff_8000), Target::Physical(0x0007_8000));
        assert_eq!(ee.translate(0xffff_fff0), Target::Physical(0x0007_fff0));
        assert_eq!(ee.translate(0xffff_7ff0), Target::Physical(0x1fff_7ff0));
    }
}
