//! Address spaces: every memory a debugger can read, named explicitly
//! instead of folded into the EE's virtual address space.
//!
//! An access names a space and an offset in it. Reads never have side
//! effects. [`read`] reaches memories only: [`AddressSpace::EeVirtual`]
//! maps RAM, the boot ROM, IOP RAM and the scratchpad, and
//! [`AddressSpace::IopBus`] IOP RAM, the boot ROM and the IOP scratchpad.
//! [`peek`] also reads the device registers in those two spaces, as they
//! are, without a read's side effects (FIFOs and registers a read changes
//! stay unreadable).

use ps2_ee::Bus;
use ps2_system::{
    BIOS_SIZE, EE_CYCLES_PER_IOP_CYCLE, System,
    bus::{BIOS_BASE, IOP_RAM_BASE, IOP_RAM_SIZE, IOP_SCRATCHPAD_SIZE, RAM_SIZE},
};

/// Bytes the EE's virtual-to-physical mapping keeps contiguous: it never
/// changes within an aligned block of this size.
const PAGE: u64 = 4096;
/// Size of a 32-bit virtual address space.
const FOUR_GIB: u64 = 1 << 32;
/// Size of GS local memory.
const GS_LOCAL_SIZE: u64 = 4 * 1024 * 1024;
/// VU1 micro and data memory size (`VuMemory::vu1`), each.
const VU1_MEMORY_SIZE: u64 = 16 * 1024;
/// IOP RAM is mirrored across the IOP's first 8 MiB.
const IOP_RAM_WINDOW: u64 = 0x0080_0000;
/// Where the IOP sees its scratchpad.
const IOP_SCRATCHPAD_BASE: u64 = 0x1f80_0000;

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
    /// The IOP's physical addresses: IOP RAM (mirrored over the first
    /// 8 MiB), the boot ROM and the IOP scratchpad. Only RAM is writable.
    IopBus,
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
    pub const ALL: [Self; 11] = [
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
        Self::IopBus,
    ];

    /// The space's name in the Console Debug Protocol.
    pub fn id(self) -> &'static str {
        match self {
            Self::EeVirtual => "ee",
            Self::EeRam => "ee-ram",
            Self::Scratchpad => "scratchpad",
            Self::Bios => "bios",
            Self::IopRam => "iop-ram",
            Self::Vu0Code => "vu0-code",
            Self::Vu0Data => "vu0-data",
            Self::Vu1Code => "vu1-code",
            Self::Vu1Data => "vu1-data",
            Self::GsLocal => "gs-vram",
            Self::IopBus => "iop",
        }
    }

    /// The space [`AddressSpace::id`] names.
    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|space| space.id() == id)
    }

    /// The space's size in bytes on `system`.
    pub fn size(self, system: &System) -> u64 {
        match self {
            Self::EeVirtual => FOUR_GIB,
            Self::EeRam => RAM_SIZE as u64,
            Self::Scratchpad => system.ee.scratchpad().len() as u64,
            Self::Bios => BIOS_SIZE as u64,
            Self::IopRam => IOP_RAM_SIZE as u64,
            Self::Vu0Code => system.bus.vu0_memory.micro().len() as u64,
            Self::Vu0Data => system.bus.vu0_memory.data.len() as u64,
            Self::Vu1Code | Self::Vu1Data => VU1_MEMORY_SIZE,
            Self::GsLocal => GS_LOCAL_SIZE,
            Self::IopBus => FOUR_GIB,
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
    if space == AddressSpace::IopBus {
        return read_iop_bus(system, offset, buf);
    }
    if space == AddressSpace::GsLocal {
        let words = system.bus.gs().memory().words();
        return copy_out(offset, buf, words.len() as u64 * 4, |at| {
            words[at / 4].to_le_bytes()[at % 4]
        });
    }
    let bus = &mut system.bus;
    let memory: &[u8] = match space {
        AddressSpace::EeRam => bus.ram.as_slice(),
        AddressSpace::Scratchpad => system.ee.scratchpad(),
        AddressSpace::Bios => bus.bios(),
        AddressSpace::IopRam => bus.iop_ram.as_slice(),
        AddressSpace::Vu0Code => bus.vu0_memory.micro(),
        AddressSpace::Vu0Data => &bus.vu0_memory.data,
        AddressSpace::Vu1Code => bus.vu_memory(1).micro(),
        AddressSpace::Vu1Data => &bus.vu_memory(1).data,
        AddressSpace::EeVirtual | AddressSpace::GsLocal | AddressSpace::IopBus => {
            unreachable!("handled above")
        }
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

/// Reads like [`read`], and also device registers through
/// [`AddressSpace::EeVirtual`] (see [`ps2_system::bus::SystemBus::peek_io`]).
/// Bytes that cannot be read are zeroed and returned as `(offset, length)`
/// spans relative to `offset`; the rest is read.
pub fn peek(
    system: &mut System,
    space: AddressSpace,
    offset: u64,
    buf: &mut [u8],
) -> Vec<(u64, u64)> {
    let mut unreadable = Vec::new();
    let mut done = 0usize;
    while done < buf.len() {
        let at = offset + done as u64;
        let rest = &mut buf[done..];
        let read = match read(system, space, at, rest) {
            Ok(()) => rest.len(),
            Err(MemoryError::Unmapped { offset: stop }) => (stop - at) as usize,
            Err(MemoryError::ReadOnly) => unreachable!("reads are never refused as read-only"),
        };
        done += read;
        if done == buf.len() {
            break;
        }
        // Not memory: device registers to the end of the page, a byte at a time.
        let at = offset + done as u64;
        let page_end = ((at / PAGE + 1) * PAGE).min(offset + buf.len() as u64);
        let iop_now = system.iop.cycles() * EE_CYCLES_PER_IOP_CYCLE;
        let mut device = |b: u64| match space {
            AddressSpace::EeVirtual => {
                system.ee.physical_address(b as u32).and_then(|p| system.bus.peek_io_byte(p))
            }
            AddressSpace::IopBus => system.bus.peek_iop_io_byte(b as u32, iop_now),
            _ => None,
        };
        for b in at..page_end {
            let byte = if b < FOUR_GIB { device(b) } else { None };
            let i = b - offset;
            buf[i as usize] = byte.unwrap_or(0);
            if byte.is_none() {
                match unreadable.last_mut() {
                    Some((start, len)) if *start + *len == i => *len += 1,
                    _ => unreadable.push((i, 1)),
                }
            }
        }
        done = (page_end - offset) as usize;
    }
    unreadable
}

/// The memory behind IOP physical `at`, and how many bytes of it follow.
fn iop_backing(system: &System, at: u64) -> Option<&[u8]> {
    let bus = &system.bus;
    let within = |base: u64, size: usize| at.checked_sub(base).filter(|&o| o < size as u64);
    if at < IOP_RAM_WINDOW {
        Some(&bus.iop_ram.as_slice()[(at % IOP_RAM_SIZE as u64) as usize..])
    } else if let Some(o) = within(u64::from(BIOS_BASE), BIOS_SIZE) {
        Some(&bus.bios()[o as usize..])
    } else {
        within(IOP_SCRATCHPAD_BASE, IOP_SCRATCHPAD_SIZE)
            .map(|o| &bus.iop_scratchpad.as_slice()[o as usize..])
    }
}

fn read_iop_bus(system: &System, offset: u64, buf: &mut [u8]) -> Result<(), MemoryError> {
    let mut done = 0usize;
    while done < buf.len() {
        let at = offset + done as u64;
        let Some(source) = iop_backing(system, at) else {
            return Err(MemoryError::Unmapped { offset: at });
        };
        let run = source.len().min(buf.len() - done);
        buf[done..done + run].copy_from_slice(&source[..run]);
        done += run;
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
        AddressSpace::IopBus => {
            // RAM only, through its mirrors.
            let ram = system.bus.iop_ram.as_mut_slice();
            return copy_in(offset, data, IOP_RAM_WINDOW, |at, byte| ram[at % IOP_RAM_SIZE] = byte);
        }
        AddressSpace::EeRam => {
            return copy_in(offset, data, RAM_SIZE as u64, |at, byte| {
                system.bus.write8(at as u32, byte);
            });
        }
        AddressSpace::Vu0Code | AddressSpace::Vu1Code => {
            let micro =
                system.bus.vu_memory(usize::from(space == AddressSpace::Vu1Code)).micro_mut();
            let size = micro.len() as u64;
            return copy_in(offset, data, size, |at, byte| micro[at] = byte);
        }
        _ => {}
    }
    let bus = &mut system.bus;
    let memory: &mut [u8] = match space {
        AddressSpace::Scratchpad => system.ee.scratchpad_mut(),
        AddressSpace::IopRam => bus.iop_ram.as_mut_slice(),
        AddressSpace::Vu0Data => &mut bus.vu0_memory.data,
        AddressSpace::Vu1Data => &mut bus.vu_memory(1).data,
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

    #[test]
    fn peeks_device_registers_and_reports_gaps() {
        let mut image = vec![0; BIOS_SIZE];
        image[0] = 1;
        let mut system = System::new(ps2_system::Bios::new(image).unwrap());
        system.bus.write32(0x1000_e000, 1); // D_CTRL.DMAE
        let mut buf = [0xaa; 8];
        let gaps = peek(&mut system, AddressSpace::EeVirtual, 0xb000_e000, &mut buf);
        assert_eq!(buf[..4], [1, 0, 0, 0], "D_CTRL through KSEG1");
        assert_eq!(gaps, [(4, 4)], "nothing between D_CTRL and D_STAT");

        let mut ram = [0xaa; 4];
        let gaps = peek(&mut system, AddressSpace::EeRam, 0x1ff_fffe, &mut ram);
        assert_eq!((ram, gaps), ([0, 0, 0, 0], vec![(2, 2)]), "past the end of RAM");

        let mut fifo = [0xaa; 0x2000];
        let gaps = peek(&mut system, AddressSpace::EeVirtual, 0x1000_6000, &mut fifo);
        assert_eq!(gaps, [(0, 0x2000)], "FIFOs are not peeked");
        assert!(fifo.iter().all(|&b| b == 0));

        // The IOP side: RAM through a mirror, and I_MASK beside I_STAT.
        system.bus.iop_ram.as_mut_slice()[0x10] = 0x5a;
        let mut ram = [0; 1];
        assert!(peek(&mut system, AddressSpace::IopBus, 0x20_0010, &mut ram).is_empty());
        assert_eq!(ram, [0x5a], "IOP RAM mirrors every 2 MiB");
        let mut intc = [0xaa; 12];
        let gaps = peek(&mut system, AddressSpace::IopBus, 0x1f80_1070, &mut intc);
        assert!(gaps.is_empty(), "I_STAT, I_MASK and I_CTRL all peek: {gaps:?}");
        let mut cdvd = [0xaa; 2];
        let gaps = peek(&mut system, AddressSpace::IopBus, 0x1f40_2009, &mut cdvd);
        assert_eq!(gaps, [(0, 1)], "nothing at 0x1f402009, CDVD_STATUS at 0x1f40200a");
    }
}
