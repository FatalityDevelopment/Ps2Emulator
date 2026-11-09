//! SPU2: the PS2 sound processor (two SPU cores, 2 MiB of sound RAM).
//!
//! The IOP sees 16-bit registers at `0x1f90_0000`: core 0 at offsets
//! `0x000..0x400`, core 1 at `0x400..0x760` (the same layout, `^ 0x400`),
//! and shared registers (volumes, SPDIF) at `0x760..0x800`.
//!
//! Modelled so far: the register file with hardware reset values, `ATTR`
//! side effects on `STATX`, and manual transfers through the data port
//! (`TSA` + `0x1ac`). Voice synthesis, reverb, sound DMA and the SPU2
//! interrupt are not implemented yet.

/// Base physical address of the SPU2 registers (IOP side).
pub const SPU2_BASE: u32 = 0x1f90_0000;
/// End of the SPU2 register window.
pub const SPU2_END: u32 = 0x1f90_0800;

/// Sound RAM size in 16-bit words (2 MiB).
pub const SOUND_RAM_WORDS: usize = 1 << 20;

/// Per-core register offsets (core 1 adds `CORE1`).
mod reg {
    pub(crate) const VMIXL: u16 = 0x188;
    pub(crate) const VMIXEL: u16 = 0x18c;
    pub(crate) const VMIXR: u16 = 0x190;
    pub(crate) const VMIXER: u16 = 0x194;
    pub(crate) const MMIX: u16 = 0x198;
    pub(crate) const ATTR: u16 = 0x19a;
    pub(crate) const IRQA: u16 = 0x19c;
    pub(crate) const TSA: u16 = 0x1a8;
    pub(crate) const DATA: u16 = 0x1ac;
    pub(crate) const STATX: u16 = 0x344;
    pub(crate) const CORE1: u16 = 0x400;
    /// Start of the shared (non-core) registers.
    pub(crate) const SHARED: u16 = 0x760;
}

/// `ATTR` DMA mode field (bits 4–5).
const ATTR_DMA_MODE: u16 = 0b11 << 4;
/// `STATX` bits.
const STATX_DMA_BUSY: u16 = 1 << 7;
const STATX_DMA_READY: u16 = 1 << 10;

/// The SPU2.
#[derive(Debug, Clone)]
pub struct Spu2 {
    regs: Box<[u16; 0x400]>,
    sound_ram: Box<[u16]>,
    /// Current transfer address per core (words), advanced by the data port.
    transfer_address: [u32; 2],
}

impl Default for Spu2 {
    fn default() -> Self {
        Self::new()
    }
}

impl Spu2 {
    /// A powered-on SPU2 with hardware reset values.
    pub fn new() -> Self {
        let mut spu2 = Self {
            regs: Box::new([0; 0x400]),
            sound_ram: vec![0; SOUND_RAM_WORDS].into_boxed_slice(),
            transfer_address: [0; 2],
        };
        for core in 0..2u16 {
            let base = core * reg::CORE1;
            for mix in [reg::VMIXL, reg::VMIXEL, reg::VMIXR, reg::VMIXER] {
                spu2.set(base + mix, 0x00ff);
                spu2.set(base + mix + 2, 0xffff);
            }
            spu2.set(base + reg::MMIX, if core == 0 { 0xff0 } else { 0xffc });
            spu2.set(base + reg::IRQA + 2, 0x800);
        }
        spu2
    }

    /// Reads the 16-bit register at `offset` from [`SPU2_BASE`].
    pub fn read(&mut self, offset: u16) -> u16 {
        let (core, local) = split(offset);
        if local == reg::DATA && offset < reg::SHARED {
            let address = self.next_transfer_address(core);
            return self.sound_ram[address];
        }
        self.get(offset)
    }

    /// Writes the 16-bit register at `offset` from [`SPU2_BASE`].
    pub fn write(&mut self, offset: u16, value: u16) {
        let (core, local) = split(offset);
        if offset < reg::SHARED {
            match local {
                reg::DATA => {
                    let address = self.next_transfer_address(core);
                    self.sound_ram[address] = value;
                    return;
                }
                reg::ATTR => self.write_attr(core, value),
                _ => {}
            }
        }
        self.set(offset, value);
        if offset < reg::SHARED && (local == reg::TSA || local == reg::TSA + 2) {
            let base = core_base(core);
            let tsa = (u32::from(self.get(base + reg::TSA)) << 16)
                | u32::from(self.get(base + reg::TSA + 2));
            self.transfer_address[core] = tsa & (SOUND_RAM_WORDS as u32 - 1);
        }
    }

    /// Sound RAM contents (16-bit words).
    pub fn sound_ram(&self) -> &[u16] {
        &self.sound_ram
    }

    /// `ATTR` writes keep `STATX.DMA_BUSY` in step with the DMA mode.
    fn write_attr(&mut self, core: usize, value: u16) {
        let base = core_base(core);
        let old_mode = self.get(base + reg::ATTR) & ATTR_DMA_MODE;
        let new_mode = value & ATTR_DMA_MODE;
        let mut statx = self.get(base + reg::STATX);
        if new_mode == 0 && statx & STATX_DMA_READY == 0 {
            statx &= !STATX_DMA_BUSY;
        } else if old_mode == 0 && new_mode != 0 {
            statx |= STATX_DMA_BUSY;
        }
        self.set(base + reg::STATX, statx);
    }

    fn next_transfer_address(&mut self, core: usize) -> usize {
        let address = self.transfer_address[core];
        self.transfer_address[core] = (address + 1) & (SOUND_RAM_WORDS as u32 - 1);
        address as usize
    }

    fn get(&self, offset: u16) -> u16 {
        self.regs[usize::from(offset >> 1) & 0x3ff]
    }

    fn set(&mut self, offset: u16, value: u16) {
        self.regs[usize::from(offset >> 1) & 0x3ff] = value;
    }
}

/// Splits an offset into (core, core-local offset).
fn split(offset: u16) -> (usize, u16) {
    (usize::from(offset & reg::CORE1 != 0), offset & !reg::CORE1)
}

fn core_base(core: usize) -> u16 {
    if core == 0 { 0 } else { reg::CORE1 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reset_values_match_hardware() {
        let mut spu2 = Spu2::new();
        assert_eq!(spu2.read(reg::MMIX), 0xff0);
        assert_eq!(spu2.read(reg::CORE1 + reg::MMIX), 0xffc);
        assert_eq!(spu2.read(reg::VMIXL), 0x00ff);
        assert_eq!(spu2.read(reg::VMIXL + 2), 0xffff);
        assert_eq!(spu2.read(reg::IRQA + 2), 0x800);
        assert_eq!(spu2.read(reg::STATX), 0);
    }

    #[test]
    fn registers_store_values_per_core() {
        let mut spu2 = Spu2::new();
        spu2.write(0x0760, 0x3fff); // master volume left (shared)
        spu2.write(reg::CORE1 + 0x1a0, 0x1234); // core 1 KON
        assert_eq!(spu2.read(0x0760), 0x3fff);
        assert_eq!(spu2.read(reg::CORE1 + 0x1a0), 0x1234);
        assert_eq!(spu2.read(0x1a0), 0);
    }

    #[test]
    fn data_port_streams_through_sound_ram() {
        let mut spu2 = Spu2::new();
        spu2.write(reg::CORE1 + reg::TSA, 0x0001);
        spu2.write(reg::CORE1 + reg::TSA + 2, 0x0000);
        for word in [0xaaaa, 0xbbbb] {
            spu2.write(reg::CORE1 + reg::DATA, word);
        }
        assert_eq!(spu2.sound_ram()[0x1_0000..0x1_0002], [0xaaaa, 0xbbbb]);
        spu2.write(reg::CORE1 + reg::TSA + 2, 0x0001);
        assert_eq!(spu2.read(reg::CORE1 + reg::DATA), 0xbbbb);
    }

    #[test]
    fn attr_dma_mode_drives_statx_busy() {
        let mut spu2 = Spu2::new();
        spu2.write(reg::ATTR, 0x0020); // DMA write mode
        assert_eq!(spu2.read(reg::STATX) & STATX_DMA_BUSY, STATX_DMA_BUSY);
        spu2.write(reg::ATTR, 0x0000);
        assert_eq!(spu2.read(reg::STATX) & STATX_DMA_BUSY, 0);
    }
}
