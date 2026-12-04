//! IOP DMA controller registers.
//!
//! Channels 0–6 live at `0x1f80_1080` and 7–13 at `0x1f80_1500`, each with
//! `MADR` (+0), `BCR` (+4), `CHCR` (+8) and `TADR` (+0xc). Completion flags
//! and the IOP DMA interrupt follow `DICR` (channels 0–6) and `DICR2`
//! (7–13). Transfers are performed by the channel's device; only the SIF
//! channels (9 and 10) are emulated so far (see [`crate::sif_dma`]).

use crate::iop_intc::{IopIntc, IopInterrupt};

/// Number of IOP DMA channels.
pub const CHANNELS: usize = 14;
/// IOP SIF0 channel (IOP → EE).
pub const SIF0: usize = 9;
/// IOP SIF1 channel (EE → IOP).
pub const SIF1: usize = 10;

/// Channel names, for diagnostics.
pub const CHANNEL_NAMES: [&str; CHANNELS] = [
    "MDEC_IN", "MDEC_OUT", "SIF2", "CDVD", "SPU2_0", "PIO", "OTC", "SPU2_1", "DEV9", "SIF0",
    "SIF1", "SIO2_IN", "SIO2_OUT", "13",
];

/// Channels whose transfers are emulated: CDVD, SPU2, SIF0/SIF1 and SIO2.
pub const CHANNEL_EMULATED: [bool; CHANNELS] =
    [false, false, false, true, true, false, false, true, false, true, true, true, true, false];

const BANK0: u32 = 0x1f80_1080;
const BANK0_END: u32 = 0x1f80_10f0;
const BANK1: u32 = 0x1f80_1500;
const BANK1_END: u32 = 0x1f80_1570;
const DPCR: u32 = 0x1f80_10f0;
const DICR: u32 = 0x1f80_10f4;
const DPCR2: u32 = 0x1f80_1570;
const DICR2: u32 = 0x1f80_1574;
const DMACEN: u32 = 0x1f80_1578;
const DMACINTEN: u32 = 0x1f80_157c;

/// `CHCR` start/busy bit.
pub const CHCR_START: u32 = 1 << 24;

/// `DICR`/`DICR2` bits.
mod dicr {
    pub(super) const FORCE: u32 = 1 << 15;
    pub(super) const ENABLE_SHIFT: u32 = 16;
    pub(super) const MASTER_ENABLE: u32 = 1 << 23;
    pub(super) const FLAG_SHIFT: u32 = 24;
    pub(super) const FLAGS: u32 = 0x7f << FLAG_SHIFT;
    pub(super) const MASTER: u32 = 1 << 31;
}

/// One channel's registers.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct IopChannel {
    /// Memory address.
    pub madr: u32,
    /// Block control (size/count).
    pub bcr: u32,
    /// Channel control.
    pub chcr: u32,
    /// Tag address (chain mode).
    pub tadr: u32,
}

ps2_state::fields!(IopChannel { madr, bcr, chcr, tadr });
ps2_state::fields!(IopDma { channels, dpcr, dicr, dpcr2, dicr2, dmacen, dmacinten, starts });

impl IopChannel {
    /// Whether a transfer is in progress.
    pub fn busy(&self) -> bool {
        self.chcr & CHCR_START != 0
    }
}

/// IOP DMA state.
#[derive(Debug, Clone, Default)]
pub struct IopDma {
    /// Channel registers.
    pub channels: [IopChannel; CHANNELS],
    dpcr: u32,
    dicr: u32,
    dpcr2: u32,
    dicr2: u32,
    dmacen: u32,
    dmacinten: u32,
    /// Number of times each channel was started.
    pub starts: [u64; CHANNELS],
}

impl IopDma {
    /// Whether channel `n` is enabled in `DPCR`/`DPCR2`.
    pub fn enabled(&self, n: usize) -> bool {
        let (pcr, slot) = if n < 7 { (self.dpcr, n) } else { (self.dpcr2, n - 7) };
        pcr & (1 << (slot * 4 + 3)) != 0
    }

    /// Whether channel `n` is started and enabled.
    pub fn active(&self, n: usize) -> bool {
        self.channels[n].busy() && self.enabled(n)
    }

    /// Ends a transfer on channel `n`, flagging it and interrupting the IOP.
    pub fn complete(&mut self, n: usize, intc: &mut IopIntc) {
        self.channels[n].chcr &= !CHCR_START;
        let (dicr, slot, always) = if n < 7 {
            (&mut self.dicr, n as u32, false)
        } else {
            // SIF0/SIF1 tag interrupts cannot be masked on hardware.
            (&mut self.dicr2, (n - 7) as u32, n == SIF0 || n == SIF1)
        };
        if always || *dicr & (1 << (dicr::ENABLE_SHIFT + slot)) != 0 {
            *dicr |= 1 << (dicr::FLAG_SHIFT + slot);
            if *dicr & dicr::MASTER_ENABLE != 0 {
                *dicr |= dicr::MASTER;
            }
            intc.raise(IopInterrupt::Dma);
        }
    }

    pub(crate) fn read(&self, addr: u32) -> Option<u32> {
        Some(match addr {
            DPCR => self.dpcr,
            DICR => self.dicr,
            DPCR2 => self.dpcr2,
            DICR2 => self.dicr2,
            DMACEN => self.dmacen,
            DMACINTEN => self.dmacinten,
            _ => {
                let (n, register) = channel_register(addr)?;
                let channel = &self.channels[n];
                match register {
                    0x0 => channel.madr,
                    0x4 => channel.bcr,
                    0x8 => channel.chcr,
                    _ => channel.tadr,
                }
            }
        })
    }

    pub(crate) fn write(&mut self, addr: u32, value: u32, intc: &mut IopIntc) -> bool {
        match addr {
            DPCR => self.dpcr = value,
            DICR => self.dicr = write_dicr(self.dicr, value, intc),
            DPCR2 => self.dpcr2 = value,
            DICR2 => self.dicr2 = write_dicr(self.dicr2, value, intc),
            DMACEN => self.dmacen = value,
            DMACINTEN => self.dmacinten = value,
            _ => {
                let Some((n, register)) = channel_register(addr) else { return false };
                let channel = &mut self.channels[n];
                match register {
                    0x0 => channel.madr = value & 0x00ff_ffff,
                    0x4 => channel.bcr = value,
                    0x8 => {
                        if value & CHCR_START != 0 && !channel.busy() {
                            self.starts[n] += 1;
                        }
                        channel.chcr = value;
                    }
                    _ => channel.tadr = value & 0x00ff_ffff,
                }
            }
        }
        true
    }
}

/// `DICR` writes: low 24 bits are written, written-1 flags are cleared,
/// and the master flag is recomputed.
fn write_dicr(old: u32, value: u32, intc: &mut IopIntc) -> u32 {
    let mut dicr = (old & 0xff00_0000) | (value & 0x00ff_ffff);
    dicr &= !(value & dicr::FLAGS);
    let flags = (dicr & dicr::FLAGS) >> 8;
    let enables = dicr & (0x7f << dicr::ENABLE_SHIFT);
    let master =
        dicr & dicr::FORCE != 0 || (dicr & dicr::MASTER_ENABLE != 0 && flags & enables != 0);
    if master {
        dicr |= dicr::MASTER;
        intc.raise(IopInterrupt::Dma);
    } else {
        dicr &= !dicr::MASTER;
    }
    dicr
}

/// Whether a narrow write to the register at `addr` leaves its other bytes
/// alone: the channel address and count registers (`MADR`, `BCR`,
/// `TADR`). `CHCR` and the control registers are written whole, since
/// their bits start transfers or acknowledge flags.
pub(crate) fn keeps_unwritten_bytes(addr: u32) -> bool {
    channel_register(addr & !3).is_some_and(|(_, register)| register != 0x8)
}

/// Maps a channel register address to (channel, register offset).
fn channel_register(addr: u32) -> Option<(usize, u32)> {
    let (base, first) = match addr {
        BANK0..BANK0_END => (BANK0, 0),
        BANK1..BANK1_END => (BANK1, 7),
        _ => return None,
    };
    Some((first + ((addr - base) >> 4) as usize, addr & 0xc))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SIF1_CHCR: u32 = BANK1 + 0x30 + 0x8;

    #[test]
    fn decodes_both_banks() {
        assert_eq!(channel_register(0x1f80_10a8), Some((2, 8)));
        assert_eq!(channel_register(0x1f80_1534), Some((10, 4)));
        assert_eq!(channel_register(0x1f80_10f0), None);
    }

    #[test]
    fn channel_needs_start_and_dpcr_enable() {
        let (mut dma, mut intc) = (IopDma::default(), IopIntc::default());
        dma.write(SIF1_CHCR, CHCR_START, &mut intc);
        assert!(!dma.active(SIF1));
        dma.write(DPCR2, 1 << ((SIF1 - 7) * 4 + 3), &mut intc);
        assert!(dma.active(SIF1));
        assert_eq!(dma.starts[SIF1], 1);
    }

    #[test]
    fn sif_completion_always_interrupts_and_flags_clear_on_write() {
        let (mut dma, mut intc) = (IopDma::default(), IopIntc::default());
        dma.write(DICR2, dicr::MASTER_ENABLE, &mut intc);
        dma.complete(SIF1, &mut intc);
        assert_eq!(intc.stat(), 1 << IopInterrupt::Dma as u32);
        let dicr2 = dma.read(DICR2).unwrap();
        assert_ne!(dicr2 & dicr::MASTER, 0);
        assert_ne!(dicr2 & (1 << (dicr::FLAG_SHIFT + 3)), 0);

        dma.write(DICR2, dicr::MASTER_ENABLE | (1 << (dicr::FLAG_SHIFT + 3)), &mut intc);
        assert_eq!(dma.read(DICR2).unwrap() & (dicr::FLAGS | dicr::MASTER), 0);
    }

    #[test]
    fn masked_channel_does_not_flag() {
        let (mut dma, mut intc) = (IopDma::default(), IopIntc::default());
        dma.complete(3, &mut intc);
        assert_eq!(dma.read(DICR), Some(0));
        assert_eq!(intc.stat(), 0);
    }
}
