//! Address spaces: every memory a debugger can read, named explicitly
//! instead of folded into the EE's virtual address space.
//!
//! An access names a space and an offset in it. Reads never have side
//! effects: device registers are not part of any space here, and
//! [`AddressSpace::EeVirtual`] only reaches memories (RAM, the boot ROM,
//! IOP RAM, the scratchpad).

use ps2_ee::Bus;
use ps2_system::{
    BIOS_SIZE, System,
    bus::{BIOS_BASE, IOP_RAM_BASE, IOP_RAM_SIZE, RAM_SIZE},
};

/// Bytes the EE's virtual-to-physical mapping keeps contiguous: it never
/// changes within an aligned block of this size.
const PAGE: u64 = 4096;
/// Size of a 32-bit virtual address space.
const FOUR_GIB: u64 = 1 << 32;
/// Size of GS local memory.
const GS_LOCAL_SIZE: u64 = 4 * 1024 * 1024;

/// A memory a debugger can read and (mostly) write.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AddressSpace {
    /// The EE's virtual addresses, translated as loads and stores do.
    /// Addresses that map to device registers are unmapped here.
    EeVirtual,
    /// Main RAM (32 MiB), by physical address.
    EeRam,
    /// The EE scratchpad (16 KiB).
    Scratchpad,
    /// The boot ROM (4 MiB), read-only.
    Bios,
    /// IOP RAM (2 MiB), by IOP physical address.
    IopRam,
    /// VU0 micro (program) memory.
    Vu0Code,
    /// VU0 data memory.
    Vu0Data,
    /// VU1 micro (program) memory.
    Vu1Code,
    /// VU1 data memory.
    Vu1Data,
    /// GS local memory (4 MiB), raw, read-only.
    GsLocal,
}

/// Why a memory access could not complete.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MemoryError {
    /// Nothing is mapped at `offset`. The bytes before it were transferred.
    Unmapped {
        /// First offset that could not be accessed.
        offset: u64,
    },
    /// The space cannot be written.
    ReadOnly,
}

impl std::fmt::Display for MemoryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unmapped { offset } => write!(f, "nothing mapped at offset {offset:#x}"),
            Self::ReadOnly => f.write_str("the space is read-only"),
        }
    }
}

impl std::error::Error for MemoryError {}

impl AddressSpace {
    /// Every space.
    pub const ALL: [Self; 10] = [
        Self::EeVirtual,
        Self::EeRam,
        Self::Scratchpad,
        Self::Bios,
        Self::IopRam,
        Self::Vu0Code,
        Self::Vu0Data,
        Self::Vu1Code,
        Self::Vu1Data,
        Self::GsLocal,
    ];

    /// The space's size in bytes on `system`.
    pub fn size(self, system: &System) -> u64 {
        let bus = &system.bus;
        match self {
            Self::EeVirtual => FOUR_GIB,
            Self::EeRam => RAM_SIZE as u64,
            Self::Scratchpad => system.ee.scratchpad().len() as u64,
            Self::Bios => BIOS_SIZE as u64,
            Self::IopRam => IOP_RAM_SIZE as u64,
            Self::Vu0Code => bus.vu[0].micro().len() as u64,
            Self::Vu0Data => bus.vu[0].data.len() as u64,
            Self::Vu1Code => bus.vu[1].micro().len() as u64,
            Self::Vu1Data => bus.vu[1].data.len() as u64,
            Self::GsLocal => GS_LOCAL_SIZE,
        }
    }
}

/// A place a run of EE virtual addresses maps to.
enum Backing {
    Scratchpad(usize),
    Ram(usize),
    Bios(usize),
    IopRam(usize),
}

/// Where EE virtual `vaddr` lives, if it is memory.
fn ee_backing(system: &System, vaddr: u32) -> Option<Backing> {
    let Some(paddr) = system.ee.physical_address(vaddr) else {
        let offset = vaddr as usize % system.ee.scratchpad().len();
        return Some(Backing::Scratchpad(offset));
    };
    let within = |base: u32, size: usize| {
        paddr.checked_sub(base).map(|o| o as usize).filter(|&offset| offset < size)
    };
    if let Some(offset) = within(0, RAM_SIZE) {
        Some(Backing::Ram(offset))
    } else if let Some(offset) = within(IOP_RAM_BASE, IOP_RAM_SIZE) {
        Some(Backing::IopRam(offset))
    } else {
        within(BIOS_BASE, BIOS_SIZE).map(Backing::Bios)
    }
}

/// Reads `buf.len()` bytes at `offset` in `space`. On error, the bytes
/// before the reported offset were read.
pub fn read(
    system: &mut System,
    space: AddressSpace,
    offset: u64,
    buf: &mut [u8],
) -> Result<(), MemoryError> {
    if space == AddressSpace::EeVirtual {
        return read_ee_virtual(system, offset, buf);
    }
    if space == AddressSpace::GsLocal {
        let words = system.bus.gs.memory().words();
        return copy_out(offset, buf, words.len() as u64 * 4, |at| {
            words[at / 4].to_le_bytes()[at % 4]
        });
    }
    let bus = &system.bus;
    let memory: &[u8] = match space {
        AddressSpace::EeRam => bus.ram.as_slice(),
        AddressSpace::Scratchpad => system.ee.scratchpad(),
        AddressSpace::Bios => bus.bios(),
        AddressSpace::IopRam => bus.iop_ram.as_slice(),
        AddressSpace::Vu0Code => bus.vu[0].micro(),
        AddressSpace::Vu0Data => &bus.vu[0].data,
        AddressSpace::Vu1Code => bus.vu[1].micro(),
        AddressSpace::Vu1Data => &bus.vu[1].data,
        AddressSpace::EeVirtual | AddressSpace::GsLocal => unreachable!("handled above"),
    };
    copy_out(offset, buf, memory.len() as u64, |at| memory[at])
}

/// Copies from a memory of `size` bytes, a byte at a time through `byte`
/// (the compiler turns the slice case into a copy).
fn copy_out(
    offset: u64,
    buf: &mut [u8],
    size: u64,
    byte: impl Fn(usize) -> u8,
) -> Result<(), MemoryError> {
    let available = size.saturating_sub(offset).min(buf.len() as u64) as usize;
    for (k, out) in buf[..available].iter_mut().enumerate() {
        *out = byte(offset as usize + k);
    }
    if available < buf.len() {
        return Err(MemoryError::Unmapped { offset: offset + available as u64 });
    }
    Ok(())
}

fn read_ee_virtual(system: &System, offset: u64, buf: &mut [u8]) -> Result<(), MemoryError> {
    let mut done = 0usize;
    while done < buf.len() {
        let at = offset + done as u64;
        if at >= FOUR_GIB {
            return Err(MemoryError::Unmapped { offset: at });
        }
        let run = ((PAGE - at % PAGE) as usize).min(buf.len() - done);
        let out = &mut buf[done..done + run];
        let source = match ee_backing(system, at as u32) {
            Some(Backing::Ram(o)) => system.bus.ram.as_slice().get(o..o + run),
            Some(Backing::Bios(o)) => system.bus.bios().get(o..o + run),
            Some(Backing::IopRam(o)) => system.bus.iop_ram.as_slice().get(o..o + run),
            Some(Backing::Scratchpad(o)) => system.ee.scratchpad().get(o..o + run),
            None => None,
        };
        let Some(source) = source else { return Err(MemoryError::Unmapped { offset: at }) };
        out.copy_from_slice(source);
        done += run;
    }
    Ok(())
}

/// Writes `data` at `offset` in `space`. Main RAM is written through the
/// bus, so code patched this way is recompiled. On error, the bytes before
/// the reported offset were written.
pub fn write(
    system: &mut System,
    space: AddressSpace,
    offset: u64,
    data: &[u8],
) -> Result<(), MemoryError> {
    match space {
        AddressSpace::Bios | AddressSpace::GsLocal => return Err(MemoryError::ReadOnly),
        AddressSpace::EeVirtual => return write_ee_virtual(system, offset, data),
        AddressSpace::EeRam => {
            return copy_in(offset, data, RAM_SIZE as u64, |at, byte| {
                system.bus.write8(at as u32, byte);
            });
        }
        AddressSpace::Vu0Code | AddressSpace::Vu1Code => {
            let micro = system.bus.vu[usize::from(space == AddressSpace::Vu1Code)].micro_mut();
            let size = micro.len() as u64;
            return copy_in(offset, data, size, |at, byte| micro[at] = byte);
        }
        _ => {}
    }
    let bus = &mut system.bus;
    let memory: &mut [u8] = match space {
        AddressSpace::Scratchpad => system.ee.scratchpad_mut(),
        AddressSpace::IopRam => bus.iop_ram.as_mut_slice(),
        AddressSpace::Vu0Data => &mut bus.vu[0].data,
        AddressSpace::Vu1Data => &mut bus.vu[1].data,
        _ => unreachable!("handled above"),
    };
    let size = memory.len() as u64;
    copy_in(offset, data, size, |at, byte| memory[at] = byte)
}

fn copy_in(
    offset: u64,
    data: &[u8],
    size: u64,
    mut put: impl FnMut(usize, u8),
) -> Result<(), MemoryError> {
    let available = size.saturating_sub(offset).min(data.len() as u64) as usize;
    for (k, &byte) in data[..available].iter().enumerate() {
        put(offset as usize + k, byte);
    }
    if available < data.len() {
        return Err(MemoryError::Unmapped { offset: offset + available as u64 });
    }
    Ok(())
}

fn write_ee_virtual(system: &mut System, offset: u64, data: &[u8]) -> Result<(), MemoryError> {
    for (k, &byte) in data.iter().enumerate() {
        let at = offset + k as u64;
        if at >= FOUR_GIB {
            return Err(MemoryError::Unmapped { offset: at });
        }
        match ee_backing(system, at as u32) {
            Some(Backing::Ram(o)) => system.bus.write8(o as u32, byte),
            Some(Backing::IopRam(o)) => system.bus.iop_ram.as_mut_slice()[o] = byte,
            Some(Backing::Scratchpad(o)) => system.ee.scratchpad_mut()[o] = byte,
            Some(Backing::Bios(_)) => return Err(MemoryError::ReadOnly),
            None => return Err(MemoryError::Unmapped { offset: at }),
        }
    }
    Ok(())
}

/// The physical EE bus range `len` bytes at `offset` in `space` occupy, for
/// watching EE accesses; `None` if the range is not one contiguous run of
/// bus memory (the scratchpad and VU and GS memories are not watchable).
pub fn bus_range(
    system: &System,
    space: AddressSpace,
    offset: u64,
    len: u64,
) -> Option<std::ops::Range<u32>> {
    let end = offset.checked_add(len)?;
    let (base, size) = match space {
        AddressSpace::EeRam => (0, RAM_SIZE as u64),
        AddressSpace::Bios => (u64::from(BIOS_BASE), BIOS_SIZE as u64),
        AddressSpace::EeVirtual => {
            if len == 0 || end > FOUR_GIB {
                return None;
            }
            let first = system.ee.physical_address(offset as u32)?;
            let last = system.ee.physical_address((end - 1) as u32)?;
            if u64::from(last) - u64::from(first) != len - 1 {
                return None;
            }
            return Some(first..last + 1);
        }
        _ => return None,
    };
    (len > 0 && end <= size).then(|| (base + offset) as u32..(base + end) as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unmapped_offsets_are_reported() {
        let mut buf = [0xaa; 8];
        let err = copy_out(6, &mut buf, 10, |_| 1).unwrap_err();
        assert_eq!(err, MemoryError::Unmapped { offset: 10 });
        assert_eq!(buf, [1, 1, 1, 1, 0xaa, 0xaa, 0xaa, 0xaa], "readable bytes were read");
    }
}
