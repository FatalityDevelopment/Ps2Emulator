//! SPU2: the PS2 sound processor (two SPU cores, 2 MiB of sound RAM).
//!
//! The IOP sees 16-bit registers at `0x1f90_0000`: core 0 at offsets
//! `0x000..0x400`, core 1 at `0x400..0x760` (the same layout, `^ 0x400`),
//! and shared registers (volumes, SPDIF) at `0x760..0x800`.
//!
//! Modelled so far: the register file with hardware reset values, `ATTR`
//! side effects on `STATX`, transfers through the data port (`TSA` +
//! `0x1ac`), DMA blocks (IOP channel 4 feeds core 0, channel 7 core 1;
//! driven by `ps2-system`), auto-DMA (`ADMAS`) into the core's input
//! buffer, and the sound: 24 ADPCM voices a core with envelopes, volume
//! slides, noise and pitch modulation, the input buffers, reverb, and the
//! mix of both cores at 48 kHz ([`Spu2::run`], [`Spu2::take_output`]). The
//! SPU2 interrupt is raised when a transfer, a voice or the mixer passes
//! `IRQA`.
//!
//! Not modelled: the SPDIF output's own modes (AC-3 bitstreams, 24-bit CD
//! audio) and the PlayStation mode.

mod gauss;
mod mixer;
mod ramp;
mod reverb;
mod voice;

use mixer::Mixer;
use ps2_state::{Error, Reader, State, Writer};

/// Base physical address of the SPU2 registers (IOP side).
pub const SPU2_BASE: u32 = 0x1f90_0000;
/// End of the SPU2 register window.
pub const SPU2_END: u32 = 0x1f90_0800;

/// Sound RAM size in 16-bit words (2 MiB).
pub const SOUND_RAM_WORDS: usize = 1 << 20;
/// Output samples a second.
pub const SAMPLE_RATE: u32 = 48_000;
/// IOP cycles per output sample (36.864 MHz / 48 kHz).
pub const IOP_CYCLES_PER_SAMPLE: u64 = 768;
/// IOP cycles a plain DMA spends per 16-bit word (PCSX2's measured rate).
pub const DMA_CYCLES_PER_WORD: u64 = 24;

/// Sound RAM addresses are 20-bit word addresses.
const ADDRESS_MASK: u32 = SOUND_RAM_WORDS as u32 - 1;

/// Per-core register offsets (core 1 adds `CORE1`).
mod reg {
    /// Voices with their pitch bent by the voice before.
    pub(crate) const PMON: u16 = 0x180;
    /// Voices that play noise.
    pub(crate) const NON: u16 = 0x184;
    pub(crate) const VMIXL: u16 = 0x188;
    pub(crate) const VMIXEL: u16 = 0x18c;
    pub(crate) const VMIXR: u16 = 0x190;
    pub(crate) const VMIXER: u16 = 0x194;
    pub(crate) const MMIX: u16 = 0x198;
    pub(crate) const ATTR: u16 = 0x19a;
    pub(crate) const IRQA: u16 = 0x19c;
    pub(crate) const KON: u16 = 0x1a0;
    pub(crate) const KON_HIGH: u16 = 0x1a2;
    pub(crate) const KOFF: u16 = 0x1a4;
    pub(crate) const KOFF_HIGH: u16 = 0x1a6;
    pub(crate) const TSA: u16 = 0x1a8;
    pub(crate) const DATA: u16 = 0x1ac;
    pub(crate) const ADMAS: u16 = 0x1b0;
    /// Voice addresses, 12 bytes each: start, loop start, next.
    pub(crate) const SSA: u16 = 0x1c0;
    pub(crate) const SSA_END: u16 = 0x2e0;
    pub(crate) const ENDX: u16 = 0x340;
    pub(crate) const ENDX_HIGH: u16 = 0x342;
    pub(crate) const STATX: u16 = 0x344;
    pub(crate) const CORE1: u16 = 0x400;
    /// Start of the shared (non-core) registers.
    pub(crate) const SHARED: u16 = 0x760;
    /// From core 0's shared registers to core 1's.
    pub(crate) const SHARED_CORE1: u16 = 0x28;
    // Volumes: left, then right.
    pub(crate) const MASTER_VOLUME: u16 = 0x760;
    pub(crate) const EFFECT_VOLUME: u16 = 0x764;
    /// Core 0's output in core 1.
    pub(crate) const EXTERNAL_VOLUME: u16 = 0x768;
    pub(crate) const INPUT_VOLUME: u16 = 0x76c;
    /// The master volume a slide is at.
    pub(crate) const MASTER_NOW: u16 = 0x770;
    pub(crate) const MASTER_NOW_RIGHT: u16 = 0x772;
    /// SPDIF `IRQINFO`: bit `2 + core` is set while that core's IRQ is
    /// flagged.
    pub(crate) const IRQINFO: u16 = 0x7c2;
}

/// `ATTR` bits.
mod attr {
    /// DMA mode field (bits 4–5): 0 = none, 1 = manual, 2 = DMA write,
    /// 3 = DMA read.
    pub(crate) const DMA_MODE: u16 = 0b11 << 4;
    /// `IRQA` interrupt enable.
    pub(crate) const IRQ_ENABLE: u16 = 1 << 6;
    /// The reverb writes its buffer.
    pub(crate) const EFFECTS: u16 = 1 << 7;
}

/// `STATX` bits, as PCSX2 drives them: `DMA_READY` is set while a DMA
/// mode is selected and the core can take a transfer, `DMA_BUSY` while a
/// transfer runs.
mod statx {
    pub(crate) const DMA_READY: u16 = 1 << 7;
    pub(crate) const DMA_BUSY: u16 = 1 << 10;
}

/// Auto-DMA input buffer of core 0 (core 1 at `+ 0x400`): left channel
/// at `+0x000`, right at `+0x200`, each two halves of `0x100` words that
/// are filled alternately.
const ADMA_BUFFER: u32 = 0x2000;
/// Words per auto-DMA block: `0x100` left samples, then `0x100` right.
const ADMA_BLOCK: usize = 0x200;

/// The SPU2.
#[derive(Debug, Clone)]
pub struct Spu2 {
    regs: Box<[u16; 0x400]>,
    sound_ram: Box<[u16]>,
    /// Per core: a DMA transfer is in flight.
    dma_busy: [bool; 2],
    /// Per core: a DMA passed this core's `IRQA`; the IRQ fires when the
    /// transfer completes (PCSX2 found hardware fires DMA IRQs late).
    dma_irq: [bool; 2],
    /// Per core: which half of the input buffer the next auto-DMA block
    /// fills.
    adma_half: [u32; 2],
    /// The SPU2 interrupt line rose since the last `take_interrupt`.
    interrupt: bool,
    mixer: Box<Mixer>,
}

impl State for Spu2 {
    fn save(&self, w: &mut Writer) {
        self.regs.save(w);
        self.sound_ram.save(w);
        self.dma_busy.save(w);
        self.dma_irq.save(w);
        self.adma_half.save(w);
        self.interrupt.save(w);
        self.mixer.save(w);
    }

    /// States from before the SPU2 made sound end after `interrupt`.
    fn load(&mut self, r: &mut Reader<'_>) -> Result<(), Error> {
        self.regs.load(r)?;
        self.sound_ram.load(r)?;
        self.dma_busy.load(r)?;
        self.dma_irq.load(r)?;
        self.adma_half.load(r)?;
        self.interrupt.load(r)?;
        if r.remaining() == 0 {
            let listening = self.mixer.listening();
            *self.mixer = self.mixer_from_registers();
            self.listen(listening);
            return Ok(());
        }
        self.mixer.load(r)
    }
}

/// The addresses that raise the interrupt while a sample is made.
#[derive(Debug, Clone, Copy)]
struct Watch {
    /// Per core: its `IRQA`, or an address outside sound RAM.
    at: [u32; 2],
    hit: [bool; 2],
}

impl Watch {
    fn new(at: [Option<u32>; 2]) -> Self {
        Self { at: at.map(|address| address.unwrap_or(u32::MAX)), hit: [false; 2] }
    }

    /// The SPU2 reads or writes `address`.
    #[inline]
    fn touch(&mut self, address: u32) {
        for core in 0..2 {
            self.hit[core] |= self.at[core] == address;
        }
    }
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
            dma_busy: [false; 2],
            dma_irq: [false; 2],
            adma_half: [1; 2],
            interrupt: false,
            mixer: Box::default(),
        };
        for core in 0..2 {
            let base = core_base(core);
            for mix in [reg::VMIXL, reg::VMIXEL, reg::VMIXR, reg::VMIXER] {
                spu2.set(base + mix, 0x00ff);
                spu2.set(base + mix + 2, 0xffff);
            }
            spu2.set(base + reg::MMIX, if core == 0 { 0xff0 } else { 0xffc });
            spu2.set(base + reg::IRQA + 2, 0x800);
            let shared = if core == 0 { 0 } else { reg::SHARED_CORE1 };
            for side in [0, 2] {
                spu2.set(reg::EXTERNAL_VOLUME + shared + side, 0x7fff);
                spu2.set(reg::INPUT_VOLUME + shared + side, 0x7fff);
            }
        }
        spu2
    }

    /// The 16-bit register at `offset` as a read returns it; `None` for a
    /// core's `DATA` port, whose reads advance the transfer address.
    pub fn peek(&self, offset: u16) -> Option<u16> {
        let (_, local) = split(offset);
        (local != reg::DATA || offset >= reg::SHARED)
            .then(|| self.live(offset).unwrap_or_else(|| self.get(offset)))
    }

    /// Reads the 16-bit register at `offset` from [`SPU2_BASE`].
    pub fn read(&mut self, offset: u16) -> u16 {
        let (core, local) = split(offset);
        if local == reg::DATA && offset < reg::SHARED {
            let address = self.advance_tsa(core, 1);
            return self.sound_ram[address as usize];
        }
        self.live(offset).unwrap_or_else(|| self.get(offset))
    }

    /// Writes the 16-bit register at `offset` from [`SPU2_BASE`].
    pub fn write(&mut self, offset: u16, value: u16) {
        let (core, local) = split(offset);
        if offset < reg::SHARED {
            match local {
                reg::DATA => {
                    let address = self.advance_tsa(core, 1);
                    // Manual writes hit IRQA on the written address itself.
                    for irq_core in 0..2 {
                        if self.irqa(irq_core) == address {
                            self.raise_irq(irq_core);
                        }
                    }
                    self.sound_ram[address as usize] = value;
                    return;
                }
                reg::ATTR => self.write_attr(core, value),
                _ => {}
            }
        }
        self.control(offset, value);
        self.set(offset, value);
    }

    /// Takes the SPU2 interrupt request (IOP INTC source 9) raised since
    /// the last call.
    pub fn take_interrupt(&mut self) -> bool {
        std::mem::take(&mut self.interrupt)
    }

    /// Sound RAM contents (16-bit words).
    pub fn sound_ram(&self) -> &[u16] {
        &self.sound_ram
    }

    /// Whether a DMA transfer is in flight on `core`.
    pub fn dma_busy(&self, core: usize) -> bool {
        self.dma_busy[core]
    }

    /// Starts a DMA of `words` words from IOP RAM into `core`, pulling
    /// each from `next`. Returns the IOP cycles until the transfer
    /// completes (then call [`Spu2::dma_complete`]).
    ///
    /// Plain transfers write at `TSA`, which ends past the data; with the
    /// core's `ADMAS` bit set the data streams into the core's input
    /// buffer and the transfer lasts as long as the samples take to play.
    pub fn dma_write(&mut self, core: usize, words: usize, mut next: impl FnMut() -> u16) -> u64 {
        self.dma_busy[core] = true;
        if self.get(core_base(core) + reg::ADMAS) & (1 << core) != 0 {
            return self.adma_write(core, words, next);
        }
        self.begin_plain_dma(core);
        let start = self.advance_tsa(core, words as u32);
        for k in 0..words as u32 {
            self.sound_ram[((start + k) & ADDRESS_MASK) as usize] = next();
        }
        self.flag_dma_irqs(start, words);
        (words as u64).max(1) * DMA_CYCLES_PER_WORD
    }

    /// Starts a DMA of `words` words from `core`'s sound RAM at `TSA` to
    /// IOP RAM, handing each to `put`. Returns the IOP cycles until the
    /// transfer completes (then call [`Spu2::dma_complete`]).
    pub fn dma_read(&mut self, core: usize, words: usize, mut put: impl FnMut(u16)) -> u64 {
        self.dma_busy[core] = true;
        self.begin_plain_dma(core);
        let start = self.advance_tsa(core, words as u32);
        for k in 0..words as u32 {
            put(self.sound_ram[((start + k) & ADDRESS_MASK) as usize]);
        }
        self.flag_dma_irqs(start, words);
        (words as u64).max(1) * DMA_CYCLES_PER_WORD
    }

    /// Ends `core`'s DMA transfer: updates `STATX` and fires the IRQs the
    /// transfer passed.
    pub fn dma_complete(&mut self, core: usize) {
        self.dma_busy[core] = false;
        let base = core_base(core);
        let mut status = self.get(base + reg::STATX) & !statx::DMA_BUSY;
        if self.get(base + reg::ATTR) & attr::DMA_MODE != 0 {
            status |= statx::DMA_READY;
        }
        self.set(base + reg::STATX, status);
        for irq_core in 0..2 {
            if std::mem::take(&mut self.dma_irq[irq_core]) {
                self.raise_irq(irq_core);
            }
        }
    }

    fn begin_plain_dma(&mut self, core: usize) {
        let base = core_base(core);
        let status = self.get(base + reg::STATX);
        self.set(base + reg::STATX, (status & !statx::DMA_READY) | statx::DMA_BUSY);
    }

    /// Queues blocks for the input buffer, whose halves take one each as
    /// they are played. Returns the IOP cycles until the last one plays:
    /// the next transfer then has its time to arrive.
    fn adma_write(&mut self, core: usize, words: usize, mut next: impl FnMut() -> u16) -> u64 {
        let input = &mut self.mixer.cores[core].input;
        input.clear();
        input.extend((0..words).map(|_| next()));
        let mut halves = words.div_ceil(ADMA_BLOCK) as u64;
        if self.mixer.cores[core].input_wanted {
            self.fill_input(core);
            halves = halves.saturating_sub(1);
        }
        let samples = self.samples_left_in_half() + halves * (ADMA_BLOCK as u64 / 2);
        samples * IOP_CYCLES_PER_SAMPLE
    }

    /// Flags the IRQ of each core whose `IRQA` lies strictly inside the
    /// transfer `start..start + words` (as in PCSX2: a transfer starting
    /// at `IRQA` does not trigger it, Chaos Legion depends on this).
    fn flag_dma_irqs(&mut self, start: u32, words: usize) {
        for core in 0..2 {
            let offset = self.irqa(core).wrapping_sub(start) & ADDRESS_MASK;
            if offset != 0 && (offset as usize) < words {
                self.dma_irq[core] = true;
            }
        }
    }

    /// Latches `core`'s IRQ in `IRQINFO` and raises the interrupt, unless
    /// it is disabled or already flagged.
    fn raise_irq(&mut self, core: usize) {
        let flag = 4 << core;
        let enabled = self.get(core_base(core) + reg::ATTR) & attr::IRQ_ENABLE != 0;
        let info = self.get(reg::IRQINFO);
        if enabled && info & flag == 0 {
            self.set(reg::IRQINFO, info | flag);
            self.interrupt = true;
        }
    }

    /// `ATTR` writes keep `STATX` in step with the DMA mode; disabling
    /// the IRQ acknowledges a flagged one.
    fn write_attr(&mut self, core: usize, value: u16) {
        let base = core_base(core);
        let old = self.get(base + reg::ATTR);
        let new_mode = value & attr::DMA_MODE;
        let mut status = self.get(base + reg::STATX);
        if new_mode == 0 && status & statx::DMA_BUSY == 0 {
            status &= !statx::DMA_READY;
        } else if old & attr::DMA_MODE == 0 && new_mode != 0 {
            status |= statx::DMA_READY;
        }
        self.set(base + reg::STATX, status);
        if value & attr::IRQ_ENABLE == 0 {
            let info = self.get(reg::IRQINFO);
            self.set(reg::IRQINFO, info & !(4 << core));
        }
    }

    /// `core`'s interrupt address (20-bit word address).
    fn irqa(&self, core: usize) -> u32 {
        self.address_pair(core_base(core) + reg::IRQA)
    }

    /// Returns `core`'s transfer start address and advances it by `words`.
    fn advance_tsa(&mut self, core: usize, words: u32) -> u32 {
        let base = core_base(core);
        let address = self.address_pair(base + reg::TSA);
        let next = (address + words) & ADDRESS_MASK;
        self.set(base + reg::TSA, (next >> 16) as u16);
        self.set(base + reg::TSA + 2, next as u16);
        address
    }

    /// A sound RAM address held in a high/low register pair.
    fn address_pair(&self, offset: u16) -> u32 {
        pair(&self.regs, offset)
    }

    fn get(&self, offset: u16) -> u16 {
        register(&self.regs, offset)
    }

    fn set(&mut self, offset: u16, value: u16) {
        self.regs[usize::from(offset >> 1) & 0x3ff] = value;
    }
}

/// The register at `offset`.
#[inline]
fn register(regs: &[u16; 0x400], offset: u16) -> u16 {
    regs[usize::from(offset >> 1) & 0x3ff]
}

/// A sound RAM address held in a high/low register pair.
#[inline]
fn pair(regs: &[u16; 0x400], offset: u16) -> u32 {
    ((u32::from(register(regs, offset)) << 16) | u32::from(register(regs, offset + 2)))
        & ADDRESS_MASK
}

fn clamp16(value: i32) -> i32 {
    value.clamp(-0x8000, 0x7fff)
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
    fn attr_dma_mode_drives_statx_ready() {
        let mut spu2 = Spu2::new();
        spu2.write(reg::ATTR, 0x0020); // DMA write mode
        assert_eq!(spu2.read(reg::STATX) & statx::DMA_READY, statx::DMA_READY);
        spu2.write(reg::ATTR, 0x0000);
        assert_eq!(spu2.read(reg::STATX) & statx::DMA_READY, 0);
    }

    /// Points `core`'s `TSA` (or `IRQA` at `IRQA`) at `address`.
    fn set_pair(spu2: &mut Spu2, offset: u16, address: u32) {
        spu2.write(offset, (address >> 16) as u16);
        spu2.write(offset + 2, address as u16);
    }

    #[test]
    fn dma_write_fills_sound_ram_and_advances_tsa() {
        let mut spu2 = Spu2::new();
        spu2.write(reg::CORE1 + reg::ATTR, 0x0020);
        set_pair(&mut spu2, reg::CORE1 + reg::TSA, 0x5000);
        let mut data = [1u16, 2, 3, 4].into_iter();
        let cycles = spu2.dma_write(1, 4, || data.next().unwrap());
        assert_eq!(cycles, 4 * DMA_CYCLES_PER_WORD);
        assert_eq!(spu2.sound_ram()[0x5000..0x5004], [1, 2, 3, 4]);
        assert_eq!(spu2.read(reg::CORE1 + reg::TSA + 2), 0x5004);
        let status = spu2.read(reg::CORE1 + reg::STATX);
        assert_eq!(status & (statx::DMA_BUSY | statx::DMA_READY), statx::DMA_BUSY);
        assert!(spu2.dma_busy(1));

        spu2.dma_complete(1);
        let status = spu2.read(reg::CORE1 + reg::STATX);
        assert_eq!(status & (statx::DMA_BUSY | statx::DMA_READY), statx::DMA_READY);
        assert!(!spu2.dma_busy(1));
    }

    #[test]
    fn dma_write_wraps_at_the_end_of_sound_ram() {
        let mut spu2 = Spu2::new();
        set_pair(&mut spu2, reg::TSA, ADDRESS_MASK);
        spu2.dma_write(0, 2, || 0x7777);
        assert_eq!(
            (spu2.sound_ram()[ADDRESS_MASK as usize], spu2.sound_ram()[0]),
            (0x7777, 0x7777)
        );
        assert_eq!(spu2.read(reg::TSA + 2), 1);
    }

    #[test]
    fn dma_read_copies_from_tsa() {
        let mut spu2 = Spu2::new();
        set_pair(&mut spu2, reg::TSA, 0x100);
        for word in [0xaaaa, 0xbbbb] {
            spu2.write(reg::DATA, word);
        }
        set_pair(&mut spu2, reg::TSA, 0x100);
        let mut out = Vec::new();
        spu2.dma_read(0, 2, |word| out.push(word));
        assert_eq!(out, [0xaaaa, 0xbbbb]);
    }

    #[test]
    fn dma_passing_irqa_interrupts_on_completion() {
        let mut spu2 = Spu2::new();
        spu2.write(reg::CORE1 + reg::ATTR, attr::IRQ_ENABLE);
        set_pair(&mut spu2, reg::CORE1 + reg::IRQA, 0x1002);
        set_pair(&mut spu2, reg::TSA, 0x1000);
        spu2.dma_write(0, 4, || 0); // core 0's DMA hits core 1's IRQA
        assert!(!spu2.take_interrupt(), "fires at completion");
        spu2.dma_complete(0);
        assert!(spu2.take_interrupt());
        assert_eq!(spu2.read(reg::IRQINFO), 4 << 1);

        // Flagged IRQs do not fire again until acknowledged via ATTR.
        set_pair(&mut spu2, reg::TSA, 0x1000);
        spu2.dma_write(0, 4, || 0);
        spu2.dma_complete(0);
        assert!(!spu2.take_interrupt());
        spu2.write(reg::CORE1 + reg::ATTR, 0);
        assert_eq!(spu2.read(reg::IRQINFO), 0);
    }

    #[test]
    fn dma_starting_or_ending_at_irqa_does_not_interrupt() {
        let mut spu2 = Spu2::new();
        spu2.write(reg::ATTR, attr::IRQ_ENABLE);
        set_pair(&mut spu2, reg::IRQA, 0x1000);
        for start in [0x1000, 0x0ffc] {
            set_pair(&mut spu2, reg::TSA, start);
            spu2.dma_write(0, 4, || 0);
            spu2.dma_complete(0);
            assert!(!spu2.take_interrupt(), "start {start:#x}");
        }
    }

    #[test]
    fn data_port_write_at_irqa_interrupts_immediately() {
        let mut spu2 = Spu2::new();
        spu2.write(reg::ATTR, attr::IRQ_ENABLE);
        set_pair(&mut spu2, reg::IRQA, 0x2001);
        set_pair(&mut spu2, reg::TSA, 0x2000);
        spu2.write(reg::DATA, 0);
        assert!(!spu2.take_interrupt());
        spu2.write(reg::DATA, 0);
        assert!(spu2.take_interrupt());
        assert_eq!(spu2.read(reg::IRQINFO), 4);
    }

    #[test]
    fn disabled_irq_never_fires() {
        let mut spu2 = Spu2::new();
        set_pair(&mut spu2, reg::IRQA, 0x10);
        set_pair(&mut spu2, reg::TSA, 0);
        spu2.dma_write(0, 0x20, || 0);
        spu2.dma_complete(0);
        assert!(!spu2.take_interrupt());
        assert_eq!(spu2.read(reg::IRQINFO), 0);
    }

    #[test]
    fn auto_dma_fills_input_buffer_halves() {
        let mut spu2 = Spu2::new();
        spu2.write(reg::CORE1 + reg::ADMAS, 0b10);
        set_pair(&mut spu2, reg::CORE1 + reg::TSA, 0x9000);
        let mut word = 0u16;
        let cycles = spu2.dma_write(1, 2 * ADMA_BLOCK, || {
            word += 1;
            word
        });
        assert_eq!(cycles, ADMA_BLOCK as u64 * IOP_CYCLES_PER_SAMPLE);
        // The first half plays: block 1 fills the second one, left then
        // right, and block 2 the first once it is free.
        let ram = spu2.sound_ram();
        assert_eq!((ram[0x2500], ram[0x25ff]), (1, 0x100));
        assert_eq!((ram[0x2700], ram[0x27ff]), (0x101, 0x200));
        assert_eq!((ram[0x2400], ram[0x2600]), (0, 0));
        spu2.run(256 * IOP_CYCLES_PER_SAMPLE);
        let ram = spu2.sound_ram();
        assert_eq!((ram[0x2400], ram[0x2600]), (0x201, 0x301));
        assert_eq!(ram[0x9000], 0, "TSA untouched");
        assert_eq!(spu2.read(reg::CORE1 + reg::TSA + 2), 0x9000);
    }
}
